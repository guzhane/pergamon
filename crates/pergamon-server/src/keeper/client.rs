//! OpenAI-compatible sidecar HTTP client and health/capability auto-detection (PGM-501).

use std::net::Ipv6Addr;
use std::time::{Duration, Instant};

use pergamon_core::config::{Config, KeeperConfig, KeeperTier};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{RwLock, mpsc};
use tokio::time::timeout;

/// Duration for which a sidecar health/model probe result is cached.
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(15);

/// Connect and read timeout used for sidecar health and model discovery probes.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum buffered HTTP response body size (4 MiB).
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum error snippet size read from non-2xx streaming responses.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Maximum number of HTTP response header lines accepted.
const MAX_HEADER_LINES: usize = 128;

/// Maximum single line length accepted for HTTP status, headers, chunk sizes, and SSE events.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Bounded capacity for streamed SSE token deltas.
const STREAM_CHANNEL_CAPACITY: usize = 64;

/// A single chat message sent to an OpenAI-compatible `/v1/chat/completions` endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// Request body for `POST /v1/chat/completions`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub stream: bool,
}

/// Parsed response from a non-streaming `POST /v1/chat/completions` call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCompletion {
    pub content: String,
    pub model: String,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
}

/// Live configuration and availability snapshot for the optional Keeper AI sidecar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperStatus {
    pub configured: bool,
    pub online: bool,
    pub tier: KeeperTier,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub available_models: Vec<String>,
}

type CachedHealth = Option<(Instant, bool, Vec<String>)>;

/// Lightweight async HTTP/1.1 client for local OpenAI-compatible sidecars (`llama-server`, `ollama`).
#[derive(Debug)]
pub struct KeeperClient {
    config: KeeperConfig,
    tier: KeeperTier,
    health_cache: RwLock<CachedHealth>,
}

impl KeeperClient {
    /// Builds a [`KeeperClient`] from the top-level Pergamon [`Config`].
    #[must_use]
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            config: cfg.keeper.clone(),
            tier: cfg.effective_keeper_tier(),
            health_cache: RwLock::new(None),
        }
    }

    /// Returns `true` when Keeper is enabled, the effective tier is above `Tier0`,
    /// and a non-empty sidecar endpoint is configured.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.config.enabled
            && self.tier != KeeperTier::Tier0
            && self
                .config
                .endpoint
                .as_deref()
                .is_some_and(|e| !e.trim().is_empty())
    }

    /// Returns the effective Keeper capability tier resolved from configuration.
    #[must_use]
    pub const fn tier(&self) -> KeeperTier {
        self.tier
    }

    /// Returns current Keeper configuration, sidecar health, and discovered model IDs.
    ///
    /// Performs zero network I/O when [`Self::is_configured`] is `false`. Otherwise
    /// serves from a 15-second health cache before probing `/health` (falling back to
    /// `/v1/models` for Ollama) with a 2-second timeout.
    pub async fn status(&self) -> KeeperStatus {
        if !self.is_configured() {
            return KeeperStatus {
                configured: false,
                online: false,
                tier: self.tier,
                endpoint: self.config.endpoint.clone(),
                model: self.config.model.clone(),
                available_models: Vec::new(),
            };
        }

        if let Some((checked_at, online, models)) = self.health_cache.read().await.as_ref()
            && checked_at.elapsed() < HEALTH_CACHE_TTL
        {
            return self.build_status(*online, models.clone());
        }

        let (online, available_models) = self.probe_sidecar().await;

        {
            let mut cache = self.health_cache.write().await;
            *cache = Some((Instant::now(), online, available_models.clone()));
        }

        self.build_status(online, available_models)
    }

    /// Fast availability check returning `false` immediately when unconfigured or offline.
    pub async fn is_available(&self) -> bool {
        if !self.is_configured() {
            return false;
        }
        self.status().await.online
    }

    /// Calls `POST /v1/chat/completions` (`stream: false`) and parses the assistant reply.
    pub async fn chat_completion(
        &self,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
        temperature: f32,
    ) -> std::result::Result<ChatCompletion, String> {
        let endpoint = self.configured_endpoint()?;
        let model = self.resolve_model().await;
        let payload = ChatRequest {
            model: model.clone(),
            messages,
            max_tokens,
            temperature,
            stream: false,
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|err| format!("failed to serialize chat request: {err}"))?;

        let path = endpoint.request_path("/v1/chat/completions");
        let resp = http_request(
            &endpoint,
            "POST",
            &path,
            "application/json",
            Some(&body),
            self.request_timeout(),
            MAX_RESPONSE_BYTES,
        )
        .await?;

        if !(200..300).contains(&resp.status) {
            return Err(format_http_error(
                "chat completion",
                resp.status,
                &resp.body,
            ));
        }

        let parsed: ChatCompletionResponse = serde_json::from_slice(&resp.body)
            .map_err(|err| format!("invalid chat completion JSON response: {err}"))?;

        let first = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| "sidecar returned no chat completion choices".to_owned())?;

        let (prompt_tokens, completion_tokens) = match parsed.usage {
            Some(usage) => (usage.prompt_tokens, usage.completion_tokens),
            None => (None, None),
        };

        Ok(ChatCompletion {
            content: first.message.content.unwrap_or_default(),
            model: parsed.model.unwrap_or(model),
            prompt_tokens,
            completion_tokens,
        })
    }

    /// Calls `POST /v1/chat/completions` (`stream: true`) and forwards SSE text deltas
    /// onto a bounded channel (`capacity = 64`) until `data: [DONE]` or EOF.
    pub async fn chat_completion_stream(
        &self,
        messages: Vec<ChatMessage>,
        max_tokens: u32,
        temperature: f32,
    ) -> std::result::Result<mpsc::Receiver<std::result::Result<String, String>>, String> {
        let endpoint = self.configured_endpoint()?;
        let model = self.resolve_model().await;
        let payload = ChatRequest {
            model,
            messages,
            max_tokens,
            temperature,
            stream: true,
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|err| format!("failed to serialize streaming chat request: {err}"))?;

        let path = endpoint.request_path("/v1/chat/completions");
        let req_timeout = self.request_timeout();
        let (mut reader, head) = timeout(
            req_timeout,
            open_http_response(&endpoint, "POST", &path, "text/event-stream", Some(&body)),
        )
        .await
        .map_err(|_| {
            format!(
                "streaming chat request timed out after {}s",
                req_timeout.as_secs()
            )
        })??;

        if !(200..300).contains(&head.status) {
            let err_body = timeout(
                HEALTH_PROBE_TIMEOUT,
                read_http_body(&mut reader, &head, MAX_ERROR_BODY_BYTES),
            )
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .unwrap_or_default();
            return Err(format_http_error(
                "streaming chat completion",
                head.status,
                &err_body,
            ));
        }

        let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let mut line_reader = StreamLineReader::new(reader, head.is_chunked);

        tokio::spawn(async move {
            loop {
                let next_line =
                    match timeout(req_timeout, line_reader.read_line(MAX_LINE_BYTES)).await {
                        Ok(Ok(line)) => line,
                        Ok(Err(err)) => {
                            let _ = tx.send(Err(err)).await;
                            break;
                        }
                        Err(_) => {
                            let _ = tx
                                .send(Err(format!(
                                    "SSE stream timed out after {}s waiting for next chunk",
                                    req_timeout.as_secs()
                                )))
                                .await;
                            break;
                        }
                    };

                let Some(line) = next_line else {
                    break;
                };

                if line.is_empty() || line.starts_with(':') {
                    continue;
                }

                let Some(raw_data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = raw_data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    break;
                }

                let chunk: StreamChunkResponse = match serde_json::from_str(data) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        let _ = tx.send(Err(format!("invalid SSE chunk JSON: {err}"))).await;
                        break;
                    }
                };

                if let Some(delta) = chunk
                    .choices
                    .into_iter()
                    .next()
                    .and_then(|choice| choice.delta.content)
                    && !delta.is_empty()
                    && tx.send(Ok(delta)).await.is_err()
                {
                    break;
                }
            }
        });

        Ok(rx)
    }

    /// Calls `POST /v1/embeddings` and returns one embedding vector per input string.
    pub async fn embed(&self, inputs: &[String]) -> std::result::Result<Vec<Vec<f32>>, String> {
        let endpoint = self.configured_endpoint()?;
        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        let model = self.resolve_model().await;
        let payload = EmbeddingRequest {
            model: &model,
            input: inputs,
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|err| format!("failed to serialize embeddings request: {err}"))?;

        let path = endpoint.request_path("/v1/embeddings");
        let resp = http_request(
            &endpoint,
            "POST",
            &path,
            "application/json",
            Some(&body),
            self.request_timeout(),
            MAX_RESPONSE_BYTES,
        )
        .await?;

        if !(200..300).contains(&resp.status) {
            return Err(format_http_error("embeddings", resp.status, &resp.body));
        }

        let parsed: EmbeddingResponse = serde_json::from_slice(&resp.body)
            .map_err(|err| format!("invalid embeddings JSON response: {err}"))?;

        if parsed.data.len() != inputs.len() {
            return Err(format!(
                "embeddings response count mismatch: expected {}, got {}",
                inputs.len(),
                parsed.data.len()
            ));
        }

        let mut indexed: Vec<(usize, Vec<f32>)> = parsed
            .data
            .into_iter()
            .enumerate()
            .map(|(pos, item)| (item.index.unwrap_or(pos), item.embedding))
            .collect();
        indexed.sort_by_key(|(idx, _)| *idx);

        Ok(indexed.into_iter().map(|(_, vec)| vec).collect())
    }

    fn build_status(&self, online: bool, available_models: Vec<String>) -> KeeperStatus {
        let model = self
            .config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
            .or_else(|| available_models.first().cloned());

        KeeperStatus {
            configured: true,
            online,
            tier: self.tier,
            endpoint: self.config.endpoint.clone(),
            model,
            available_models,
        }
    }

    fn configured_endpoint(&self) -> std::result::Result<ParsedEndpoint, String> {
        if !self.is_configured() {
            return Err("keeper is not configured".to_owned());
        }
        let raw = self
            .config
            .endpoint
            .as_deref()
            .ok_or_else(|| "keeper endpoint is missing".to_owned())?;
        ParsedEndpoint::parse(raw)
    }

    fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.max(1))
    }

    async fn resolve_model(&self) -> String {
        if let Some(model) = self
            .config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            return model.to_owned();
        }
        self.status()
            .await
            .model
            .unwrap_or_else(|| "default".to_owned())
    }

    async fn probe_sidecar(&self) -> (bool, Vec<String>) {
        let Some(raw_endpoint) = self.config.endpoint.as_deref() else {
            return (false, Vec::new());
        };
        let Ok(endpoint) = ParsedEndpoint::parse(raw_endpoint) else {
            return (false, Vec::new());
        };

        let health_path = endpoint.request_path("/health");
        match http_request(
            &endpoint,
            "GET",
            &health_path,
            "application/json",
            None,
            HEALTH_PROBE_TIMEOUT,
            MAX_RESPONSE_BYTES,
        )
        .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => {
                let models = fetch_models(&endpoint, HEALTH_PROBE_TIMEOUT)
                    .await
                    .unwrap_or_default();
                (true, models)
            }
            // Ollama returns 404 on `/health` while serving OpenAI-compatible `/v1/models`.
            Ok(resp) if matches!(resp.status, 404 | 405 | 501) => {
                match fetch_models(&endpoint, HEALTH_PROBE_TIMEOUT).await {
                    Ok(models) => (true, models),
                    Err(_) => (false, Vec::new()),
                }
            }
            Ok(_) | Err(_) => (false, Vec::new()),
        }
    }
}

async fn fetch_models(
    endpoint: &ParsedEndpoint,
    req_timeout: Duration,
) -> std::result::Result<Vec<String>, String> {
    let path = endpoint.request_path("/v1/models");
    let resp = http_request(
        endpoint,
        "GET",
        &path,
        "application/json",
        None,
        req_timeout,
        MAX_RESPONSE_BYTES,
    )
    .await?;

    if !(200..300).contains(&resp.status) {
        return Err(format!("GET {path} returned HTTP {}", resp.status));
    }

    let parsed: ModelsResponse = serde_json::from_slice(&resp.body)
        .map_err(|err| format!("invalid /v1/models JSON response: {err}"))?;

    let mut models = Vec::with_capacity(parsed.data.len());
    for entry in parsed.data {
        let id = entry.id.trim();
        if !id.is_empty() {
            models.push(id.to_owned());
        }
    }
    Ok(models)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedEndpoint {
    host: String,
    port: u16,
    base_path: String,
    is_ipv6: bool,
}

impl ParsedEndpoint {
    fn parse(raw: &str) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("invalid endpoint URL: empty string".to_owned());
        }
        if trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(
                "invalid endpoint URL: must not contain whitespace or control characters"
                    .to_owned(),
            );
        }

        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return Err(format!(
                "invalid endpoint URL '{trimmed}': must start with http://"
            ));
        };
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(format!(
                "unsupported endpoint scheme '{scheme}://': only plain http:// is supported"
            ));
        }

        if rest.contains('?') || rest.contains('#') {
            return Err(
                "invalid endpoint URL: query strings and fragments are not supported".to_owned(),
            );
        }

        let (authority, raw_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };

        if authority.is_empty() {
            return Err("invalid endpoint URL: missing host".to_owned());
        }
        if authority.contains('@') {
            return Err("invalid endpoint URL: userinfo is not supported".to_owned());
        }

        let (host, port, is_ipv6) = if let Some(after_open) = authority.strip_prefix('[') {
            let Some(close_idx) = after_open.find(']') else {
                return Err("invalid IPv6 endpoint URL: missing closing ']'".to_owned());
            };
            let ipv6_str = &after_open[..close_idx];
            if ipv6_str.parse::<Ipv6Addr>().is_err() {
                return Err(format!("invalid IPv6 address '[{ipv6_str}]'"));
            }
            let port_part = &after_open[close_idx + 1..];
            let port = if port_part.is_empty() {
                80
            } else if let Some(raw_port) = port_part.strip_prefix(':') {
                parse_port(raw_port)?
            } else {
                return Err(format!(
                    "invalid characters after IPv6 address: '{port_part}'"
                ));
            };
            (ipv6_str.to_owned(), port, true)
        } else {
            let colon_count = authority.bytes().filter(|&b| b == b':').count();
            if colon_count > 1 {
                return Err(
                    "invalid endpoint URL: IPv6 addresses must be enclosed in brackets (e.g. http://[::1]:8080)"
                        .to_owned(),
                );
            }
            match authority.split_once(':') {
                Some((host_part, raw_port)) => {
                    if host_part.is_empty() {
                        return Err("invalid endpoint URL: missing host before ':'".to_owned());
                    }
                    (host_part.to_owned(), parse_port(raw_port)?, false)
                }
                None => (authority.to_owned(), 80, false),
            }
        };

        let base_path = raw_path.trim_end_matches('/').to_owned();

        Ok(Self {
            host,
            port,
            base_path,
            is_ipv6,
        })
    }

    fn host_header(&self) -> String {
        match (self.is_ipv6, self.port) {
            (true, 80) => format!("[{}]", self.host),
            (true, port) => format!("[{}]:{port}", self.host),
            (false, 80) => self.host.clone(),
            (false, port) => format!("{}:{port}", self.host),
        }
    }

    fn request_path(&self, suffix: &str) -> String {
        format!("{}{}", self.base_path, suffix)
    }
}

fn parse_port(raw: &str) -> std::result::Result<u16, String> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| format!("invalid endpoint port '{raw}'"))?;
    if port == 0 {
        return Err("invalid endpoint port '0': must be between 1 and 65535".to_owned());
    }
    Ok(port)
}

#[derive(Debug)]
struct HttpResponseHead {
    status: u16,
    content_length: Option<usize>,
    is_chunked: bool,
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

async fn http_request(
    endpoint: &ParsedEndpoint,
    method: &str,
    path: &str,
    accept: &str,
    body: Option<&[u8]>,
    req_timeout: Duration,
    max_body_bytes: usize,
) -> std::result::Result<HttpResponse, String> {
    timeout(req_timeout, async {
        let (mut reader, head) = open_http_response(endpoint, method, path, accept, body).await?;
        let resp_body = read_http_body(&mut reader, &head, max_body_bytes).await?;
        Ok(HttpResponse {
            status: head.status,
            body: resp_body,
        })
    })
    .await
    .map_err(|_| {
        format!(
            "HTTP {method} {path} timed out after {}s",
            req_timeout.as_secs()
        )
    })?
}

async fn open_http_response(
    endpoint: &ParsedEndpoint,
    method: &str,
    path: &str,
    accept: &str,
    body: Option<&[u8]>,
) -> std::result::Result<(BufReader<TcpStream>, HttpResponseHead), String> {
    let mut stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|err| {
            format!(
                "failed to connect to sidecar at {}: {err}",
                endpoint.host_header()
            )
        })?;

    let mut request = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {}\r\n\
         User-Agent: pergamon-keeper/0.1\r\n\
         Accept: {accept}\r\n\
         Connection: close\r\n",
        endpoint.host_header()
    );
    if let Some(payload) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|err| format!("failed to write HTTP request headers: {err}"))?;
    if let Some(payload) = body {
        stream
            .write_all(payload)
            .await
            .map_err(|err| format!("failed to write HTTP request body: {err}"))?;
    }
    stream
        .flush()
        .await
        .map_err(|err| format!("failed to flush HTTP request: {err}"))?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader).await?;
    Ok((reader, head))
}

async fn read_response_head<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::result::Result<HttpResponseHead, String> {
    let status_line = read_line_bounded(reader, MAX_LINE_BYTES)
        .await?
        .ok_or_else(|| "unexpected EOF while reading HTTP status line".to_owned())?;

    let mut parts = status_line.split_ascii_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| format!("malformed HTTP status line: '{status_line}'"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(format!("unsupported HTTP response version: '{version}'"));
    }
    let status_str = parts
        .next()
        .ok_or_else(|| format!("missing HTTP status code in '{status_line}'"))?;
    let status = status_str
        .parse::<u16>()
        .map_err(|_| format!("invalid HTTP status code '{status_str}'"))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for _ in 0..MAX_HEADER_LINES {
        let Some(line) = read_line_bounded(reader, MAX_LINE_BYTES).await? else {
            return Err("unexpected EOF before end of HTTP response headers".to_owned());
        };
        if line.is_empty() {
            return Ok(HttpResponseHead {
                status,
                content_length,
                is_chunked,
            });
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("malformed HTTP header line: '{line}'"));
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            let parsed_len = value
                .parse::<usize>()
                .map_err(|_| format!("invalid Content-Length header '{value}'"))?;
            if let Some(prev) = content_length
                && prev != parsed_len
            {
                return Err("conflicting Content-Length headers in HTTP response".to_owned());
            }
            content_length = Some(parsed_len);
        }
    }

    Err(format!(
        "HTTP response exceeded maximum header count ({MAX_HEADER_LINES})"
    ))
}

async fn read_http_body<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    head: &HttpResponseHead,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, String> {
    if matches!(head.status, 100..=199 | 204 | 304) {
        return Ok(Vec::new());
    }

    if head.is_chunked {
        return read_chunked_body(reader, max_bytes).await;
    }

    if let Some(len) = head.content_length {
        if len > max_bytes {
            return Err(format!(
                "HTTP response body ({len} bytes) exceeds maximum allowed size ({max_bytes} bytes)"
            ));
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|err| format!("failed to read HTTP response body: {err}"))?;
        return Ok(buf);
    }

    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|err| format!("failed to read HTTP response body: {err}"))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(format!(
                "HTTP response body exceeds maximum allowed size ({max_bytes} bytes)"
            ));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

async fn read_chunked_body<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();

    loop {
        let size_line = read_line_bounded(reader, MAX_LINE_BYTES)
            .await?
            .ok_or_else(|| "unexpected EOF while reading HTTP chunk size".to_owned())?;
        let chunk_size = parse_chunk_size(&size_line)?;

        if chunk_size == 0 {
            consume_chunk_trailers(reader).await?;
            return Ok(out);
        }

        if out.len().saturating_add(chunk_size) > max_bytes {
            return Err(format!(
                "chunked HTTP response exceeds maximum allowed size ({max_bytes} bytes)"
            ));
        }

        let start = out.len();
        out.resize(start + chunk_size, 0);
        reader
            .read_exact(&mut out[start..])
            .await
            .map_err(|err| format!("unexpected EOF inside HTTP chunk: {err}"))?;

        let terminator = read_line_bounded(reader, MAX_LINE_BYTES)
            .await?
            .ok_or_else(|| "unexpected EOF after HTTP chunk data".to_owned())?;
        if !terminator.is_empty() {
            return Err(format!("malformed HTTP chunk terminator: '{terminator}'"));
        }
    }
}

fn parse_chunk_size(line: &str) -> std::result::Result<usize, String> {
    let hex = line.split(';').next().unwrap_or("").trim();
    if hex.is_empty() {
        return Err("empty HTTP chunk size line".to_owned());
    }
    usize::from_str_radix(hex, 16).map_err(|_| format!("invalid HTTP chunk size '{hex}'"))
}

async fn consume_chunk_trailers<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::result::Result<(), String> {
    for _ in 0..MAX_HEADER_LINES {
        match read_line_bounded(reader, MAX_LINE_BYTES).await? {
            None => return Ok(()),
            Some(line) if line.is_empty() => return Ok(()),
            Some(_) => {}
        }
    }
    Err("HTTP chunked trailers exceeded maximum header count".to_owned())
}

/// Reads lines from a bounded `AsyncBufRead`, stripping trailing `\r\n` or `\n`.
async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::result::Result<Option<String>, String> {
    let mut buf = Vec::new();
    loop {
        let avail = reader
            .fill_buf()
            .await
            .map_err(|err| format!("failed to read HTTP stream: {err}"))?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = avail.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                return Err(format!(
                    "HTTP line exceeded maximum allowed length ({max_bytes} bytes)"
                ));
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        }
        let take = avail.len();
        if buf.len().saturating_add(take) > max_bytes {
            return Err(format!(
                "HTTP line exceeded maximum allowed length ({max_bytes} bytes)"
            ));
        }
        buf.extend_from_slice(avail);
        reader.consume(take);
    }

    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|err| format!("HTTP stream contained invalid UTF-8 line: {err}"))
}

/// Line reader that transparently decodes `Transfer-Encoding: chunked` framing for SSE streams.
struct StreamLineReader<R> {
    reader: R,
    chunked: bool,
    chunk_remaining: usize,
    need_chunk_crlf: bool,
    eof: bool,
    pending: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> StreamLineReader<R> {
    const fn new(reader: R, chunked: bool) -> Self {
        Self {
            reader,
            chunked,
            chunk_remaining: 0,
            need_chunk_crlf: false,
            eof: false,
            pending: Vec::new(),
        }
    }

    async fn read_line(&mut self, max_bytes: usize) -> std::result::Result<Option<String>, String> {
        if !self.chunked {
            return read_line_bounded(&mut self.reader, max_bytes).await;
        }

        while !self.eof {
            if self.chunk_remaining == 0 {
                if self.need_chunk_crlf {
                    let terminator = read_line_bounded(&mut self.reader, MAX_LINE_BYTES)
                        .await?
                        .ok_or_else(|| "unexpected EOF after HTTP chunk data".to_owned())?;
                    if !terminator.is_empty() {
                        return Err(format!("malformed HTTP chunk terminator: '{terminator}'"));
                    }
                    self.need_chunk_crlf = false;
                }

                let Some(size_line) = read_line_bounded(&mut self.reader, MAX_LINE_BYTES).await?
                else {
                    self.eof = true;
                    break;
                };
                let size = parse_chunk_size(&size_line)?;
                if size == 0 {
                    consume_chunk_trailers(&mut self.reader).await?;
                    self.eof = true;
                    break;
                }
                self.chunk_remaining = size;
                self.need_chunk_crlf = true;
            }

            let avail = self
                .reader
                .fill_buf()
                .await
                .map_err(|err| format!("failed to read chunked stream: {err}"))?;
            if avail.is_empty() {
                return Err("unexpected EOF inside HTTP chunk".to_owned());
            }

            let window = &avail[..avail.len().min(self.chunk_remaining)];
            if let Some(nl_pos) = window.iter().position(|&b| b == b'\n') {
                let take = nl_pos + 1;
                if self.pending.len().saturating_add(take) > max_bytes {
                    return Err(format!(
                        "SSE line exceeded maximum allowed length ({max_bytes} bytes)"
                    ));
                }
                self.pending.extend_from_slice(&window[..take]);
                self.reader.consume(take);
                self.chunk_remaining -= take;

                let mut line_bytes = std::mem::take(&mut self.pending);
                if line_bytes.ends_with(b"\n") {
                    line_bytes.pop();
                    if line_bytes.ends_with(b"\r") {
                        line_bytes.pop();
                    }
                }
                return String::from_utf8(line_bytes)
                    .map(Some)
                    .map_err(|err| format!("SSE stream contained invalid UTF-8: {err}"));
            }

            let take = window.len();
            if self.pending.len().saturating_add(take) > max_bytes {
                return Err(format!(
                    "SSE line exceeded maximum allowed length ({max_bytes} bytes)"
                ));
            }
            self.pending.extend_from_slice(window);
            self.reader.consume(take);
            self.chunk_remaining -= take;
        }

        if self.pending.is_empty() {
            return Ok(None);
        }
        let mut tail = std::mem::take(&mut self.pending);
        if tail.ends_with(b"\r") {
            tail.pop();
        }
        String::from_utf8(tail)
            .map(Some)
            .map_err(|err| format!("SSE stream contained invalid UTF-8: {err}"))
    }
}

fn format_http_error(op: &str, status: u16, body: &[u8]) -> String {
    let snippet = String::from_utf8_lossy(body);
    let trimmed = snippet.trim();
    if trimmed.is_empty() {
        format!("sidecar {op} failed with HTTP {status}")
    } else {
        let preview: String = trimmed.chars().take(512).collect();
        format!("sidecar {op} failed with HTTP {status}: {preview}")
    }
}

#[derive(Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    model: Option<String>,
    #[serde(default)]
    choices: Vec<ChatChoice>,
    usage: Option<ChatUsage>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
}

#[derive(Deserialize)]
struct ChatChoiceMessage {
    content: Option<String>,
}

#[derive(Deserialize)]
struct ChatUsage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct StreamChunkResponse {
    #[serde(default)]
    choices: Vec<StreamChoice>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
}

#[derive(Default, Deserialize)]
struct StreamDelta {
    content: Option<String>,
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    #[serde(default)]
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    index: Option<usize>,
    embedding: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use pergamon_core::config::HardwareProfile;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    fn test_config(endpoint: Option<&str>, tier: Option<KeeperTier>, enabled: bool) -> Config {
        let mut cfg = Config {
            profile: HardwareProfile::Pi4,
            ..Config::default()
        };
        cfg.keeper.enabled = enabled;
        cfg.keeper.tier = tier;
        cfg.keeper.endpoint = endpoint.map(str::to_owned);
        cfg.keeper.model = Some("qwen2.5:1.5b".to_owned());
        cfg.keeper.timeout_secs = 5;
        cfg
    }

    #[test]
    fn url_parsing_ipv4_ipv6_base_path_and_rejections() {
        let v4 = ParsedEndpoint::parse("http://127.0.0.1:8080").expect("IPv4 with port");
        assert_eq!(v4.host, "127.0.0.1");
        assert_eq!(v4.port, 8080);
        assert_eq!(v4.base_path, "");
        assert!(!v4.is_ipv6);
        assert_eq!(v4.host_header(), "127.0.0.1:8080");
        assert_eq!(v4.request_path("/v1/models"), "/v1/models");

        let default_port = ParsedEndpoint::parse("http://localhost").expect("default port 80");
        assert_eq!(default_port.host, "localhost");
        assert_eq!(default_port.port, 80);
        assert_eq!(default_port.host_header(), "localhost");

        let with_base =
            ParsedEndpoint::parse("http://127.0.0.1:11434/ollama/v1/").expect("base path");
        assert_eq!(with_base.base_path, "/ollama/v1");
        assert_eq!(
            with_base.request_path("/v1/chat/completions"),
            "/ollama/v1/v1/chat/completions"
        );

        let v6 = ParsedEndpoint::parse("http://[::1]:8080").expect("IPv6 with port");
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 8080);
        assert!(v6.is_ipv6);
        assert_eq!(v6.host_header(), "[::1]:8080");

        let v6_base = ParsedEndpoint::parse("http://[::1]:11434/sidecar/").expect("IPv6 with base");
        assert_eq!(v6_base.host, "::1");
        assert_eq!(v6_base.port, 11434);
        assert_eq!(v6_base.base_path, "/sidecar");
        assert_eq!(v6_base.request_path("/health"), "/sidecar/health");

        let v6_default_port = ParsedEndpoint::parse("http://[::1]").expect("IPv6 default port");
        assert_eq!(v6_default_port.port, 80);
        assert_eq!(v6_default_port.host_header(), "[::1]");

        for bad in [
            "",
            "   ",
            "https://127.0.0.1:8080",
            "ftp://127.0.0.1:8080",
            "127.0.0.1:8080",
            "http://",
            "http://:8080",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://::1:8080",
            "http://[::1",
            "http://[not-ipv6]:8080",
            "http://[::1]extra",
            "http://user:pass@127.0.0.1:8080",
            "http://127.0.0.1:8080?foo=bar",
            "http://127.0.0.1:8080/bad\r\nHost: evil",
        ] {
            let err = ParsedEndpoint::parse(bad).expect_err(&format!("should reject '{bad}'"));
            assert!(!err.is_empty());
        }

        let https_err = ParsedEndpoint::parse("https://localhost:8443").unwrap_err();
        assert!(https_err.contains("https://"));
        assert!(https_err.contains("http://"));
    }

    #[tokio::test]
    async fn chunked_body_decoding_and_limits() {
        let raw =
            b"5\r\nHello\r\n2\r\n, \r\n6;ext=1\r\nworld!\r\n0;done=true\r\nX-Trailer: ok\r\n\r\n";
        let mut reader = BufReader::new(&raw[..]);
        let decoded = read_chunked_body(&mut reader, 1024)
            .await
            .expect("valid chunked body");
        assert_eq!(decoded, b"Hello, world!");

        let mut reader_too_small = BufReader::new(&raw[..]);
        let err = read_chunked_body(&mut reader_too_small, 10)
            .await
            .expect_err("should enforce max_bytes");
        assert!(err.contains("exceeds maximum allowed size"));

        let malformed = b"ZZZ\r\nhello\r\n0\r\n\r\n";
        let mut bad_reader = BufReader::new(&malformed[..]);
        assert!(read_chunked_body(&mut bad_reader, 1024).await.is_err());

        let truncated = b"10\r\nshort";
        let mut trunc_reader = BufReader::new(&truncated[..]);
        assert!(read_chunked_body(&mut trunc_reader, 1024).await.is_err());
    }

    #[tokio::test]
    async fn chunked_stream_line_reader_handles_split_sse_lines() {
        // Split a single `data: {"x":1}\n\n` event across two HTTP chunks, plus another event.
        let part1 = "data: {\"x\":";
        let part2 = "1}\n\ndata: [DONE]\n";
        let wire = format!(
            "{:x}\r\n{part1}\r\n{:x}\r\n{part2}\r\n0\r\n\r\n",
            part1.len(),
            part2.len()
        );

        let mut line_reader = StreamLineReader::new(BufReader::new(wire.as_bytes()), true);
        let mut lines = Vec::new();
        while let Some(line) = line_reader
            .read_line(MAX_LINE_BYTES)
            .await
            .expect("chunked SSE read")
        {
            lines.push(line);
        }
        assert_eq!(lines, vec!["data: {\"x\":1}", "", "data: [DONE]"]);
    }

    #[tokio::test]
    async fn unconfigured_and_tier0_do_zero_network_io() {
        // Default Pi3 config (disabled + Tier0).
        let default_client = KeeperClient::from_config(&Config::default());
        assert!(!default_client.is_configured());
        assert_eq!(default_client.tier(), KeeperTier::Tier0);
        assert!(!default_client.is_available().await);
        let status = default_client.status().await;
        assert!(!status.configured);
        assert!(!status.online);
        assert!(status.available_models.is_empty());

        // Enabled with a real listener, but Tier0 must still perform zero network calls.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_clone = Arc::clone(&accepted);
        let server_task = tokio::spawn(async move {
            if let Ok((_stream, _)) = listener.accept().await {
                accepted_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        let endpoint = format!("http://{addr}");
        let tier0_cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier0), true);
        let tier0_client = KeeperClient::from_config(&tier0_cfg);
        assert!(!tier0_client.is_configured());
        assert!(!tier0_client.is_available().await);
        assert!(!tier0_client.status().await.online);
        assert_eq!(accepted.load(Ordering::SeqCst), 0);

        server_task.abort();
    }

    #[tokio::test]
    async fn offline_unreachable_loopback_port_returns_false_cleanly() {
        // Bind and immediately drop a loopback listener to obtain a closed port.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
        drop(listener);

        let endpoint = format!("http://127.0.0.1:{port}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);
        assert!(client.is_configured());

        let started = Instant::now();
        let status = client.status().await;
        assert!(status.configured);
        assert!(!status.online);
        assert!(status.available_models.is_empty());
        assert!(!client.is_available().await);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "offline check should return promptly"
        );
    }

    #[derive(Clone, Default)]
    struct MockCounters {
        health_hits: Arc<AtomicUsize>,
        models_hits: Arc<AtomicUsize>,
    }

    #[tokio::test]
    async fn mock_llama_server_full_round_trip() {
        let counters = MockCounters::default();

        async fn health(State(c): State<MockCounters>) -> impl IntoResponse {
            c.health_hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, Json(json!({ "status": "ok" })))
        }

        async fn models(State(c): State<MockCounters>) -> impl IntoResponse {
            c.models_hits.fetch_add(1, Ordering::SeqCst);
            Json(json!({
                "object": "list",
                "data": [
                    { "id": "qwen2.5:1.5b", "object": "model" },
                    { "id": "nomic-embed-text", "object": "model" }
                ]
            }))
        }

        async fn chat(Json(req): Json<Value>) -> Response {
            let is_stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let model = req
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("qwen2.5:1.5b");

            if is_stream {
                let sse_payload = concat!(
                    ": keepalive\n\n",
                    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Boil water \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"for 1 minute.\"}}]}\n\n",
                    "data: [DONE]\n\n"
                );
                return (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    sse_payload,
                )
                    .into_response();
            }

            Json(json!({
                "id": "chatcmpl-1",
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Boil water for at least 1 minute."
                    }
                }],
                "usage": {
                    "prompt_tokens": 14,
                    "completion_tokens": 9
                }
            }))
            .into_response()
        }

        async fn embeddings(Json(req): Json<Value>) -> impl IntoResponse {
            let count = req
                .get("input")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            assert_eq!(count, 2);
            // Return index 1 before index 0 to verify client re-orders by `index`.
            Json(json!({
                "object": "list",
                "data": [
                    { "index": 1, "embedding": [0.5, 0.25] },
                    { "index": 0, "embedding": [1.0, 0.0] }
                ]
            }))
        }

        let app = Router::new()
            .route("/health", get(health))
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(chat))
            .route("/v1/embeddings", post(embeddings))
            .with_state(counters.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier3), true);
        let client = KeeperClient::from_config(&cfg);

        // Status probe + health cache verification.
        let status = client.status().await;
        assert!(status.configured);
        assert!(status.online);
        assert_eq!(status.tier, KeeperTier::Tier3);
        assert_eq!(status.model.as_deref(), Some("qwen2.5:1.5b"));
        assert_eq!(
            status.available_models,
            vec!["qwen2.5:1.5b".to_owned(), "nomic-embed-text".to_owned()]
        );
        assert!(client.is_available().await);
        assert_eq!(
            counters.health_hits.load(Ordering::SeqCst),
            1,
            "second check should use cached health"
        );
        assert_eq!(counters.models_hits.load(Ordering::SeqCst), 1);

        // Non-streaming chat completion.
        let messages = vec![ChatMessage {
            role: "user".to_owned(),
            content: "How do I purify water?".to_owned(),
        }];
        let completion = client
            .chat_completion(messages.clone(), 128, 0.2)
            .await
            .expect("chat completion");
        assert_eq!(completion.content, "Boil water for at least 1 minute.");
        assert_eq!(completion.model, "qwen2.5:1.5b");
        assert_eq!(completion.prompt_tokens, Some(14));
        assert_eq!(completion.completion_tokens, Some(9));

        // Streaming SSE chat completion.
        let mut rx = client
            .chat_completion_stream(messages, 128, 0.2)
            .await
            .expect("chat completion stream");
        let mut chunks = Vec::new();
        while let Some(item) = rx.recv().await {
            chunks.push(item.expect("stream delta"));
        }
        assert_eq!(chunks, vec!["Boil water ", "for 1 minute."]);

        // Embeddings.
        let inputs = vec!["water".to_owned(), "shelter".to_owned()];
        let vecs = client.embed(&inputs).await.expect("embeddings");
        assert_eq!(vecs, vec![vec![1.0_f32, 0.0], vec![0.5_f32, 0.25]]);

        // Empty embed input does zero work.
        assert!(client.embed(&[]).await.expect("empty embed").is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn mock_ollama_health_404_fallback_and_base_path() {
        async fn health_404() -> StatusCode {
            StatusCode::NOT_FOUND
        }

        async fn models() -> impl IntoResponse {
            Json(json!({
                "object": "list",
                "data": [{ "id": "llama3.2:1b" }]
            }))
        }

        let app = Router::new()
            .route("/ollama/health", get(health_404))
            .route("/ollama/v1/models", get(models));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}/ollama/");
        let mut cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        cfg.keeper.model = None; // Auto-detect from `/v1/models`
        let client = KeeperClient::from_config(&cfg);

        let status = client.status().await;
        assert!(status.configured);
        assert!(status.online);
        assert_eq!(status.model.as_deref(), Some("llama3.2:1b"));
        assert_eq!(status.available_models, vec!["llama3.2:1b".to_owned()]);

        server.abort();
    }

    #[tokio::test]
    async fn raw_chunked_tcp_server_for_json_and_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut req_buf = [0u8; 4096];
                let _ = sock.read(&mut req_buf).await;

                if idx == 0 {
                    // Chunked JSON response split across two chunks.
                    let c1 = r#"{"model":"local-gguf","choices":[{"message":{"role":"assistant","#;
                    let c2 = r#""content":"chunked ok"}}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/json\r\n\
                         Transfer-Encoding: chunked\r\n\
                         Connection: close\r\n\r\n\
                         {:x}\r\n{c1}\r\n\
                         {:x}\r\n{c2}\r\n\
                         0\r\n\r\n",
                        c1.len(),
                        c2.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    // Chunked SSE response with a line split mid-JSON across two chunks.
                    let s1 = "data: {\"choices\":[{\"delta\":{\"con";
                    let s2 = "tent\":\"hello \"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"chunked\"}}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: text/event-stream\r\n\
                         Transfer-Encoding: chunked\r\n\
                         Connection: close\r\n\r\n\
                         {:x}\r\n{s1}\r\n\
                         {:x}\r\n{s2}\r\n\
                         0\r\n\r\n",
                        s1.len(),
                        s2.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);
        let msgs = vec![ChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
        }];

        let reply = client
            .chat_completion(msgs.clone(), 32, 0.0)
            .await
            .expect("chunked JSON completion");
        assert_eq!(reply.content, "chunked ok");
        assert_eq!(reply.model, "local-gguf");

        let mut rx = client
            .chat_completion_stream(msgs, 32, 0.0)
            .await
            .expect("chunked SSE completion");
        let mut streamed = String::new();
        while let Some(part) = rx.recv().await {
            streamed.push_str(&part.expect("SSE delta"));
        }
        assert_eq!(streamed, "hello chunked");

        server.await.expect("raw server task");
    }

    #[tokio::test]
    async fn http_error_and_oversized_response_are_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            // 1. 500 error for chat_completion
            let (mut s1, _) = listener.accept().await.expect("accept 1");
            let mut buf = [0u8; 4096];
            let _ = s1.read(&mut buf).await;
            let _ = s1
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 10\r\nConnection: close\r\n\r\nmodel busy",
                )
                .await;

            // 2. Oversized Content-Length (> 4 MiB)
            let (mut s2, _) = listener.accept().await.expect("accept 2");
            let _ = s2.read(&mut buf).await;
            let oversized = MAX_RESPONSE_BYTES + 1;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {oversized}\r\nConnection: close\r\n\r\n"
            );
            let _ = s2.write_all(resp.as_bytes()).await;
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);
        let msgs = vec![ChatMessage {
            role: "user".to_owned(),
            content: "test".to_owned(),
        }];

        let err1 = client
            .chat_completion(msgs.clone(), 16, 0.0)
            .await
            .expect_err("500 should fail");
        assert!(err1.contains("500"));
        assert!(err1.contains("model busy"));

        let err2 = client
            .chat_completion(msgs, 16, 0.0)
            .await
            .expect_err("oversized body should fail");
        assert!(err2.contains("exceeds maximum allowed size"));

        server.await.expect("error server task");
    }

    #[tokio::test]
    async fn cold_client_auto_detects_model_for_chat_completion() {
        async fn health() -> StatusCode {
            StatusCode::NO_CONTENT
        }

        async fn models() -> impl IntoResponse {
            Json(json!({
                "object": "list",
                "data": [{ "id": "auto-detected-qwen" }]
            }))
        }

        async fn chat(Json(req): Json<Value>) -> impl IntoResponse {
            let requested_model = req
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            assert_eq!(requested_model, "auto-detected-qwen");
            Json(json!({
                "model": requested_model,
                "choices": [{
                    "message": { "role": "assistant", "content": "ok" }
                }]
            }))
        }

        let app = Router::new()
            .route("/health", get(health))
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(chat));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        let mut cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        cfg.keeper.model = None;
        let client = KeeperClient::from_config(&cfg);

        // Call `chat_completion` directly on a cold client without calling `status()` first.
        let reply = client
            .chat_completion(
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: "hello".to_owned(),
                }],
                32,
                0.0,
            )
            .await
            .expect("cold auto-detect chat completion");
        assert_eq!(reply.model, "auto-detected-qwen");
        assert_eq!(reply.content, "ok");

        server.abort();
    }

    #[tokio::test]
    async fn bodyless_204_health_does_not_block_on_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // 1. `/health` returns 204 No Content without Content-Length and keeps socket open.
            let (mut s1, _) = listener.accept().await.expect("accept health");
            let mut buf = [0u8; 4096];
            let _ = s1.read(&mut buf).await;
            let _ = s1.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;

            // 2. `/v1/models` returns empty list normally.
            let (mut s2, _) = listener.accept().await.expect("accept models");
            let _ = s2.read(&mut buf).await;
            let body = r#"{"data":[{"id":"kept-open-test"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s2.write_all(resp.as_bytes()).await;

            // Keep `s1` alive until the client finishes, proving it never waited for EOF.
            let _ = done_rx.await;
            drop(s1);
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);

        let started = Instant::now();
        let status = client.status().await;
        assert!(status.online);
        assert_eq!(status.available_models, vec!["kept-open-test".to_owned()]);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "204 response should short-circuit immediately without waiting for EOF"
        );

        let _ = done_tx.send(());
        server.await.expect("204 server task");
    }
}
