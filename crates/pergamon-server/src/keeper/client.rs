//! OpenAI-compatible sidecar HTTP client and health/capability auto-detection (PGM-501).

use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pergamon_core::config::{Config, KeeperConfig, KeeperTier};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::time::timeout;

/// Duration for which a sidecar health/model probe result is cached.
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(15);

/// Connect and read timeout used for sidecar health and model discovery probes.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Minimum timeout (seconds) for non-streaming (E-Ink) chat completions.
const MIN_NON_STREAMING_TIMEOUT_SECS: u64 = 180;

/// Maximum total wall-clock duration allowed for a single SSE completion stream.
const MAX_STREAM_DURATION: Duration = Duration::from_secs(300);

/// Maximum cumulative UTF-8 output bytes accepted from a single SSE completion stream (64 KiB).
const MAX_STREAM_OUTPUT_BYTES: usize = 64 * 1024;

/// Maximum number of `1xx` interim HTTP responses skipped before a final response head.
const MAX_INTERIM_RESPONSES: usize = 8;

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

/// Default sampling repetition penalties sent to OpenAI-compatible sidecars
/// (Ollama / llama-server) to prevent small quantized models from entering
/// verbatim repetition loops at low temperature.
const DEFAULT_FREQUENCY_PENALTY: f32 = 0.45;
const DEFAULT_PRESENCE_PENALTY: f32 = 0.2;

/// Request body for `POST /v1/chat/completions`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: u32,
    pub temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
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

#[derive(Debug)]
struct HealthState {
    cache: RwLock<CachedHealth>,
    probe_lock: Arc<Mutex<()>>,
    endpoint: Option<String>,
}

/// Lightweight async HTTP/1.1 client for local OpenAI-compatible sidecars (`llama-server`, `ollama`).
#[derive(Debug)]
pub struct KeeperClient {
    config: KeeperConfig,
    tier: KeeperTier,
    health: Arc<HealthState>,
}

impl KeeperClient {
    /// Builds a [`KeeperClient`] from the top-level Pergamon [`Config`].
    #[must_use]
    pub fn from_config(cfg: &Config) -> Self {
        let endpoint = cfg.keeper.endpoint.clone();
        Self {
            config: cfg.keeper.clone(),
            tier: cfg.effective_keeper_tier(),
            health: Arc::new(HealthState {
                cache: RwLock::new(None),
                probe_lock: Arc::new(Mutex::new(())),
                endpoint,
            }),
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

    /// Returns the configured embedding model name, if any.
    #[must_use]
    pub fn embedding_model(&self) -> Option<&str> {
        self.config
            .embedding_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
    }

    /// Returns current Keeper configuration, sidecar health, and discovered model IDs.
    ///
    /// Performs zero network I/O when [`Self::is_configured`] is `false`. Otherwise
    /// serves from a 15-second health cache and coalesces concurrent refreshes behind
    /// a singleflight mutex before probing `/health` (falling back to `/v1/models`
    /// for Ollama) with a 2-second timeout.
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

        if let Some((checked_at, online, models)) = self.health.cache.read().await.as_ref()
            && checked_at.elapsed() < HEALTH_CACHE_TTL
        {
            return self.build_status(*online, models.clone());
        }

        let _probe_guard = self.health.probe_lock.lock().await;

        // Double-check after acquiring the singleflight lock in case another task just refreshed.
        if let Some((checked_at, online, models)) = self.health.cache.read().await.as_ref()
            && checked_at.elapsed() < HEALTH_CACHE_TTL
        {
            return self.build_status(*online, models.clone());
        }

        let (online, available_models) =
            probe_sidecar_endpoint(self.health.endpoint.as_deref()).await;

        {
            let mut cache = self.health.cache.write().await;
            *cache = Some((Instant::now(), online, available_models.clone()));
        }

        self.build_status(online, available_models)
    }

    /// Fast availability check returning `false` immediately when unconfigured or offline.
    ///
    /// Uses stale-while-revalidate when a previous health probe has expired: returns the
    /// last known availability non-blockingly and triggers at most one background refresh
    /// behind the singleflight probe lock so concurrent `/search` traffic never stampedes.
    pub async fn is_available(&self) -> bool {
        if !self.is_configured() {
            return false;
        }

        let cached_state = {
            let guard = self.health.cache.read().await;
            guard
                .as_ref()
                .map(|(checked_at, online, _)| (checked_at.elapsed() < HEALTH_CACHE_TTL, *online))
        };

        match cached_state {
            Some((true, online)) => online,
            Some((false, stale_online)) => {
                self.spawn_background_health_refresh();
                stale_online
            }
            None => self.status().await.online,
        }
    }

    fn spawn_background_health_refresh(&self) {
        if let Ok(guard) = Arc::clone(&self.health.probe_lock).try_lock_owned() {
            let health = Arc::clone(&self.health);
            tokio::spawn(async move {
                let _guard = guard;
                let still_stale = match health.cache.read().await.as_ref() {
                    Some((checked_at, _, _)) => checked_at.elapsed() >= HEALTH_CACHE_TTL,
                    None => true,
                };
                if !still_stale {
                    return;
                }
                let (online, models) = probe_sidecar_endpoint(health.endpoint.as_deref()).await;
                let mut cache = health.cache.write().await;
                *cache = Some((Instant::now(), online, models));
            });
        }
    }

    /// Calls `POST /v1/chat/completions` (`stream: false`) and parses the assistant reply.
    ///
    /// Uses at least `180` seconds (`timeout_secs.max(180)`) so slow E-Ink / Raspberry Pi
    /// non-streaming completions can finish without prematurely timing out.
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
            frequency_penalty: Some(DEFAULT_FREQUENCY_PENALTY),
            presence_penalty: Some(DEFAULT_PRESENCE_PENALTY),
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
            self.non_streaming_completion_timeout(),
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

        if let Some(err_val) = parsed.error {
            return Err(format!(
                "sidecar chat completion error: {}",
                extract_json_error(&err_val)
            ));
        }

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
    /// onto a bounded channel (`capacity = 64`) until `data: [DONE]`, `Content-Length`, or EOF.
    ///
    /// Drops the upstream TCP stream immediately if the receiver closes, caps total wall-clock
    /// duration to 300 s and cumulative output to 64 KiB, joins multi-line `data:` SSE frames,
    /// and surfaces in-stream `data: {"error": ...}` payloads as stream errors.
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
            frequency_penalty: Some(DEFAULT_FREQUENCY_PENALTY),
            presence_penalty: Some(DEFAULT_PRESENCE_PENALTY),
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
        let line_reader = StreamLineReader::new(reader, head.is_chunked, head.content_length);

        tokio::spawn(async move {
            drive_sse_stream(
                line_reader,
                tx,
                req_timeout,
                MAX_STREAM_DURATION,
                MAX_STREAM_OUTPUT_BYTES,
            )
            .await;
        });

        Ok(rx)
    }

    /// Calls `POST /v1/embeddings` using `keeper.embedding_endpoint` (falling back to
    /// `keeper.endpoint`) and `keeper.embedding_model`, returning `(model_used, embeddings)`.
    ///
    /// Refuses to send the chat model when `embedding_model` is unset so callers fall back
    /// cleanly to FTS5 rather than producing mismatched vector dimensions.
    pub async fn embed(
        &self,
        inputs: &[String],
    ) -> std::result::Result<(String, Vec<Vec<f32>>), String> {
        let endpoint = self.configured_embedding_endpoint()?;
        let model = self.configured_embedding_model()?;
        if inputs.is_empty() {
            return Ok((model, Vec::new()));
        }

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

        if let Some(err_val) = parsed.error {
            return Err(format!(
                "sidecar embeddings error: {}",
                extract_json_error(&err_val)
            ));
        }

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

        let model_used = parsed
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map_or(model, str::to_owned);

        Ok((
            model_used,
            indexed.into_iter().map(|(_, vec)| vec).collect(),
        ))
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

    fn configured_embedding_endpoint(&self) -> std::result::Result<ParsedEndpoint, String> {
        if !self.is_configured() {
            return Err("keeper is not configured".to_owned());
        }
        let raw = self
            .config
            .embedding_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .or_else(|| {
                self.config
                    .endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
            })
            .ok_or_else(|| "keeper embedding endpoint is missing".to_owned())?;
        ParsedEndpoint::parse(raw)
    }

    fn configured_embedding_model(&self) -> std::result::Result<String, String> {
        self.embedding_model().map(str::to_owned).ok_or_else(|| {
            "keeper.embedding_model is not configured; refusing to send chat model to /v1/embeddings"
                .to_owned()
        })
    }

    fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.max(1))
    }

    fn non_streaming_completion_timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.max(MIN_NON_STREAMING_TIMEOUT_SECS))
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
}

async fn probe_sidecar_endpoint(raw_endpoint: Option<&str>) -> (bool, Vec<String>) {
    let Some(raw_endpoint) = raw_endpoint else {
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

enum SseEventOutcome {
    Continue,
    Stop,
}

async fn drive_sse_stream<R: AsyncBufRead + Unpin>(
    mut line_reader: StreamLineReader<R>,
    tx: mpsc::Sender<std::result::Result<String, String>>,
    chunk_timeout: Duration,
    max_duration: Duration,
    max_output_bytes: usize,
) {
    let deadline = tokio::time::Instant::now() + max_duration;
    let mut total_output_bytes = 0usize;
    let mut event_data_lines: Vec<String> = Vec::new();
    let mut event_data_bytes = 0usize;

    loop {
        let now = tokio::time::Instant::now();
        let Some(remaining_total) = deadline.checked_duration_since(now) else {
            let _ = send_or_closed(
                &tx,
                Err(format!(
                    "SSE stream exceeded maximum duration ({}s)",
                    max_duration.as_secs()
                )),
            )
            .await;
            break;
        };
        if remaining_total.is_zero() {
            let _ = send_or_closed(
                &tx,
                Err(format!(
                    "SSE stream exceeded maximum duration ({}s)",
                    max_duration.as_secs()
                )),
            )
            .await;
            break;
        }

        let wait = chunk_timeout.min(remaining_total);
        let read_res = tokio::select! {
            biased;
            () = tx.closed() => break,
            res = timeout(wait, line_reader.read_line(MAX_LINE_BYTES)) => res,
        };

        let next_line = match read_res {
            Ok(Ok(line)) => line,
            Ok(Err(err)) => {
                let _ = send_or_closed(&tx, Err(err)).await;
                break;
            }
            Err(_) => {
                let msg = if tokio::time::Instant::now() >= deadline {
                    format!(
                        "SSE stream exceeded maximum duration ({}s)",
                        max_duration.as_secs()
                    )
                } else {
                    format!(
                        "SSE stream timed out after {}s waiting for next chunk",
                        chunk_timeout.as_secs()
                    )
                };
                let _ = send_or_closed(&tx, Err(msg)).await;
                break;
            }
        };

        let Some(line) = next_line else {
            // Flush any trailing SSE event buffered before EOF.
            if !event_data_lines.is_empty() {
                let _ = dispatch_sse_event(
                    &mut event_data_lines,
                    &mut event_data_bytes,
                    &mut total_output_bytes,
                    max_output_bytes,
                    &tx,
                )
                .await;
            }
            break;
        };

        if line.is_empty() {
            if !event_data_lines.is_empty()
                && matches!(
                    dispatch_sse_event(
                        &mut event_data_lines,
                        &mut event_data_bytes,
                        &mut total_output_bytes,
                        max_output_bytes,
                        &tx,
                    )
                    .await,
                    SseEventOutcome::Stop
                )
            {
                break;
            }
            continue;
        }

        if line.starts_with(':') {
            continue;
        }

        if let Some(raw_data) = line.strip_prefix("data:") {
            // Per W3C SSE spec, strip at most one leading U+0020 space after `data:`.
            let piece = raw_data.strip_prefix(' ').unwrap_or(raw_data);
            let added = piece
                .len()
                .saturating_add(usize::from(!event_data_lines.is_empty()));
            if event_data_bytes.saturating_add(added) > MAX_LINE_BYTES {
                let _ = send_or_closed(
                    &tx,
                    Err(format!(
                        "SSE event exceeded maximum allowed length ({MAX_LINE_BYTES} bytes)"
                    )),
                )
                .await;
                break;
            }
            event_data_bytes += added;
            event_data_lines.push(piece.to_owned());
        }
    }
}

async fn dispatch_sse_event(
    event_data_lines: &mut Vec<String>,
    event_data_bytes: &mut usize,
    total_output_bytes: &mut usize,
    max_output_bytes: usize,
    tx: &mpsc::Sender<std::result::Result<String, String>>,
) -> SseEventOutcome {
    let joined = event_data_lines.join("\n");
    event_data_lines.clear();
    *event_data_bytes = 0;

    let data = joined.trim();
    if data.is_empty() {
        return SseEventOutcome::Continue;
    }
    if data == "[DONE]" {
        return SseEventOutcome::Stop;
    }

    let chunk: StreamChunkResponse = match serde_json::from_str(data) {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = send_or_closed(tx, Err(format!("invalid SSE chunk JSON: {err}"))).await;
            return SseEventOutcome::Stop;
        }
    };

    if let Some(err_val) = chunk.error {
        let msg = extract_json_error(&err_val);
        let _ = send_or_closed(tx, Err(format!("sidecar stream error: {msg}"))).await;
        return SseEventOutcome::Stop;
    }

    if let Some(delta) = chunk
        .choices
        .into_iter()
        .next()
        .and_then(|choice| choice.delta.content)
        && !delta.is_empty()
    {
        if total_output_bytes.saturating_add(delta.len()) > max_output_bytes {
            let _ = send_or_closed(
                tx,
                Err(format!(
                    "SSE stream exceeded maximum output size ({max_output_bytes} bytes)"
                )),
            )
            .await;
            return SseEventOutcome::Stop;
        }
        *total_output_bytes += delta.len();
        if !send_or_closed(tx, Ok(delta)).await {
            return SseEventOutcome::Stop;
        }
    }

    SseEventOutcome::Continue
}

async fn send_or_closed(
    tx: &mpsc::Sender<std::result::Result<String, String>>,
    item: std::result::Result<String, String>,
) -> bool {
    tokio::select! {
        biased;
        () = tx.closed() => false,
        res = tx.send(item) => res.is_ok(),
    }
}

fn extract_json_error(err_val: &serde_json::Value) -> String {
    if let Some(s) = err_val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Some(obj) = err_val.as_object()
        && let Some(msg) = obj.get("message").and_then(serde_json::Value::as_str)
    {
        let trimmed = msg.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    err_val.to_string()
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
    for _ in 0..=MAX_INTERIM_RESPONSES {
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
        let mut finished_headers = false;

        for _ in 0..MAX_HEADER_LINES {
            let Some(line) = read_line_bounded(reader, MAX_LINE_BYTES).await? else {
                return Err("unexpected EOF before end of HTTP response headers".to_owned());
            };
            if line.is_empty() {
                finished_headers = true;
                break;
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

        if !finished_headers {
            return Err(format!(
                "HTTP response exceeded maximum header count ({MAX_HEADER_LINES})"
            ));
        }

        // Skip RFC 9110 `1xx` interim responses (e.g. `100 Continue`, `103 Early Hints`)
        // except `101 Switching Protocols`.
        if (100..=199).contains(&status) && status != 101 {
            continue;
        }

        return Ok(HttpResponseHead {
            status,
            content_length,
            is_chunked,
        });
    }

    Err(format!(
        "HTTP response exceeded maximum 1xx interim responses ({MAX_INTERIM_RESPONSES})"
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

/// Line reader that transparently decodes `Transfer-Encoding: chunked` framing and
/// honors `Content-Length` framing for SSE streams so keep-alive responses terminate
/// cleanly without waiting for TCP EOF.
struct StreamLineReader<R> {
    reader: R,
    chunked: bool,
    content_length_remaining: Option<usize>,
    chunk_remaining: usize,
    need_chunk_crlf: bool,
    eof: bool,
    pending: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> StreamLineReader<R> {
    const fn new(reader: R, chunked: bool, content_length: Option<usize>) -> Self {
        Self {
            reader,
            chunked,
            content_length_remaining: if chunked { None } else { content_length },
            chunk_remaining: 0,
            need_chunk_crlf: false,
            eof: false,
            pending: Vec::new(),
        }
    }

    async fn read_line(&mut self, max_bytes: usize) -> std::result::Result<Option<String>, String> {
        if !self.chunked {
            if let Some(remaining) = self.content_length_remaining {
                return self.read_line_content_length(remaining, max_bytes).await;
            }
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

    async fn read_line_content_length(
        &mut self,
        mut remaining: usize,
        max_bytes: usize,
    ) -> std::result::Result<Option<String>, String> {
        while remaining > 0 {
            let avail = self
                .reader
                .fill_buf()
                .await
                .map_err(|err| format!("failed to read HTTP stream: {err}"))?;
            if avail.is_empty() {
                self.content_length_remaining = Some(0);
                self.pending.clear();
                return Err("unexpected EOF before Content-Length bytes were received".to_owned());
            }
            let window = &avail[..avail.len().min(remaining)];
            if let Some(nl_pos) = window.iter().position(|&b| b == b'\n') {
                let take = nl_pos + 1;
                if self.pending.len().saturating_add(take) > max_bytes {
                    self.content_length_remaining = Some(remaining);
                    return Err(format!(
                        "SSE line exceeded maximum allowed length ({max_bytes} bytes)"
                    ));
                }
                self.pending.extend_from_slice(&window[..take]);
                self.reader.consume(take);
                remaining -= take;
                self.content_length_remaining = Some(remaining);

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
                self.content_length_remaining = Some(remaining);
                return Err(format!(
                    "SSE line exceeded maximum allowed length ({max_bytes} bytes)"
                ));
            }
            self.pending.extend_from_slice(window);
            self.reader.consume(take);
            remaining -= take;
        }

        self.content_length_remaining = Some(0);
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
    #[serde(default)]
    error: Option<serde_json::Value>,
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
    #[serde(default)]
    error: Option<serde_json::Value>,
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
    model: Option<String>,
    #[serde(default)]
    data: Vec<EmbeddingItem>,
    #[serde(default)]
    error: Option<serde_json::Value>,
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

        let mut line_reader = StreamLineReader::new(BufReader::new(wire.as_bytes()), true, None);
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
        let mut cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier3), true);
        cfg.keeper.embedding_model = Some("nomic-embed-text".to_owned());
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
        let (embed_model, vecs) = client.embed(&inputs).await.expect("embeddings");
        assert_eq!(embed_model, "nomic-embed-text");
        assert_eq!(vecs, vec![vec![1.0_f32, 0.0], vec![0.5_f32, 0.25]]);

        // Empty embed input does zero work.
        let (empty_model, empty_vecs) = client.embed(&[]).await.expect("empty embed");
        assert_eq!(empty_model, "nomic-embed-text");
        assert!(empty_vecs.is_empty());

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

    #[tokio::test]
    async fn embed_uses_dedicated_embedding_endpoint_and_refuses_unset_embedding_model() {
        let chat_embed_hits = Arc::new(AtomicUsize::new(0));
        let dedicated_embed_hits = Arc::new(AtomicUsize::new(0));

        // Chat server should NEVER receive `/v1/embeddings` when `embedding_model` is unset
        // OR when `embedding_endpoint` points elsewhere.
        let chat_hits_clone = Arc::clone(&chat_embed_hits);
        let chat_app = Router::new().route(
            "/v1/embeddings",
            post(move || {
                let hits = Arc::clone(&chat_hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        );
        let chat_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind chat");
        let chat_addr = chat_listener.local_addr().expect("chat addr");
        let chat_server = tokio::spawn(async move {
            let _ = axum::serve(chat_listener, chat_app).await;
        });

        // Dedicated embedding server verifies exact `embedding_model` is sent.
        let ded_hits_clone = Arc::clone(&dedicated_embed_hits);
        let embed_app = Router::new().route(
            "/v1/embeddings",
            post(move |Json(req): Json<Value>| {
                let hits = Arc::clone(&ded_hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        req.get("model").and_then(Value::as_str),
                        Some("bge-small-en-v1.5")
                    );
                    Json(json!({
                        "model": "bge-small-en-v1.5",
                        "data": [{ "index": 0, "embedding": [0.25, 0.75] }]
                    }))
                }
            }),
        );
        let embed_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind embed");
        let embed_addr = embed_listener.local_addr().expect("embed addr");
        let embed_server = tokio::spawn(async move {
            let _ = axum::serve(embed_listener, embed_app).await;
        });

        // 1. Unset `embedding_model` must fail locally without sending chat model over HTTP.
        let chat_ep = format!("http://{chat_addr}");
        let cfg_unset = test_config(Some(&chat_ep), Some(KeeperTier::Tier3), true);
        let client_unset = KeeperClient::from_config(&cfg_unset);
        let err = client_unset
            .embed(&["water".to_owned()])
            .await
            .expect_err("unset embedding_model must error");
        assert!(err.contains("embedding_model"));
        assert_eq!(chat_embed_hits.load(Ordering::SeqCst), 0);

        // 2. Configured `embedding_endpoint` + `embedding_model` hits the dedicated server.
        let mut cfg_ded = test_config(Some(&chat_ep), Some(KeeperTier::Tier3), true);
        cfg_ded.keeper.embedding_endpoint = Some(format!("http://{embed_addr}"));
        cfg_ded.keeper.embedding_model = Some("bge-small-en-v1.5".to_owned());
        let client_ded = KeeperClient::from_config(&cfg_ded);

        let (model_used, vecs) = client_ded
            .embed(&["water".to_owned()])
            .await
            .expect("dedicated embedding server");
        assert_eq!(model_used, "bge-small-en-v1.5");
        assert_eq!(vecs, vec![vec![0.25_f32, 0.75]]);
        assert_eq!(dedicated_embed_hits.load(Ordering::SeqCst), 1);
        assert_eq!(chat_embed_hits.load(Ordering::SeqCst), 0);

        chat_server.abort();
        embed_server.abort();
    }

    #[tokio::test]
    async fn sse_surfaces_in_stream_error_payload_as_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Partial \"}}]}\n\n",
                "data: {\"error\":{\"message\":\"context window exceeded\"}}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);
        let mut rx = client
            .chat_completion_stream(
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: "hi".to_owned(),
                }],
                32,
                0.0,
            )
            .await
            .expect("open stream");

        let first = rx.recv().await.expect("first token").expect("ok delta");
        assert_eq!(first, "Partial ");
        let second = rx
            .recv()
            .await
            .expect("error frame")
            .expect_err("must propagate in-stream error");
        assert!(
            second.contains("context window exceeded"),
            "unexpected error: {second}"
        );
        assert!(rx.recv().await.is_none());

        server.await.expect("server");
    }

    #[tokio::test]
    async fn sse_content_length_terminates_keepalive_without_done_and_joins_multiline_data() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;

            // Multi-line SSE `data:` frame with `Content-Length` and NO `data: [DONE]`,
            // while keeping the TCP socket open to verify we don't hang for timeout_secs!
            let sse = concat!(
                "data: {\"choices\":[\n",
                "data: {\"delta\":{\"content\":\"multi-line ok\"}}\n",
                "data: ]}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{sse}",
                sse.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = release_rx.await;
            drop(sock);
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);
        let started = Instant::now();
        let mut rx = client
            .chat_completion_stream(
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: "hi".to_owned(),
                }],
                32,
                0.0,
            )
            .await
            .expect("open stream");

        let mut parts = Vec::new();
        while let Some(item) = rx.recv().await {
            parts.push(item.expect("delta"));
        }
        assert_eq!(parts, vec!["multi-line ok"]);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Content-Length SSE stream should terminate promptly without waiting for TCP EOF"
        );

        let _ = release_tx.send(());
        server.await.expect("server");
    }

    #[tokio::test]
    async fn read_response_head_skips_1xx_interim_responses() {
        let wire = concat!(
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n",
            "body"
        );
        let mut reader = BufReader::new(wire.as_bytes());
        let head = read_response_head(&mut reader)
            .await
            .expect("skip 1xx heads");
        assert_eq!(head.status, 200);
        assert_eq!(head.content_length, Some(4));
        let body = read_http_body(&mut reader, &head, 1024)
            .await
            .expect("read body");
        assert_eq!(body, b"body");
    }

    #[tokio::test]
    async fn singleflight_probe_coalesces_and_stale_while_revalidate_returns_immediately() {
        let probe_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&probe_hits);

        let app = Router::new()
            .route(
                "/health",
                get(move || {
                    let hits = Arc::clone(&hits_clone);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/v1/models",
                get(|| async { Json(json!({ "data": [{ "id": "qwen" }] })) }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = Arc::new(KeeperClient::from_config(&cfg));

        // 1. Concurrent cold status() calls coalesce behind singleflight mutex into 1 probe.
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let c = Arc::clone(&client);
            tasks.push(tokio::spawn(async move { c.status().await }));
        }
        for task in tasks {
            assert!(task.await.expect("join").online);
        }
        assert_eq!(
            probe_hits.load(Ordering::SeqCst),
            1,
            "concurrent cold probes must coalesce into a single sidecar request"
        );

        // 2. Expire cache timestamp manually; concurrent is_available() calls must return
        //    immediately with stale value while spawning at most 1 background refresh!
        {
            let mut cache = client.health.cache.write().await;
            *cache = Some((
                Instant::now()
                    .checked_sub(HEALTH_CACHE_TTL + Duration::from_secs(5))
                    .unwrap_or_else(Instant::now),
                true,
                vec!["qwen".to_owned()],
            ));
        }

        let started = Instant::now();
        let mut swr_tasks = Vec::new();
        for _ in 0..8 {
            let c = Arc::clone(&client);
            swr_tasks.push(tokio::spawn(async move { c.is_available().await }));
        }
        for task in swr_tasks {
            assert!(task.await.expect("join"));
        }
        assert!(
            started.elapsed() < Duration::from_millis(80),
            "stale-while-revalidate must not block callers on the 120ms probe"
        );

        // Wait for background refresh to finish and verify exactly 1 refresh probe fired.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(probe_hits.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[tokio::test]
    async fn dropping_stream_receiver_closes_upstream_socket_immediately_and_output_cap_enforced() {
        // 1. Verify non-streaming completion timeout floor is 180s.
        let mut cfg = test_config(
            Some("http://127.0.0.1:11434"),
            Some(KeeperTier::Tier2),
            true,
        );
        cfg.keeper.timeout_secs = 30;
        assert_eq!(
            KeeperClient::from_config(&cfg).non_streaming_completion_timeout(),
            Duration::from_secs(180)
        );
        cfg.keeper.timeout_secs = 240;
        assert_eq!(
            KeeperClient::from_config(&cfg).non_streaming_completion_timeout(),
            Duration::from_secs(240)
        );

        // 2. Verify receiver drop closes the upstream TCP connection promptly even while
        //    the upstream server is idle waiting to send the next token.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 4096];
            let _ = sock.read(&mut req_buf).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
            let _ = sock.write_all(head.as_bytes()).await;
            // Wait until client closes the TCP socket.
            let mut drain = [0u8; 16];
            let _ = sock.read(&mut drain).await;
            let _ = closed_tx.send(());
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);
        let rx = client
            .chat_completion_stream(
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: "hi".to_owned(),
                }],
                32,
                0.0,
            )
            .await
            .expect("open stream");

        drop(rx);
        timeout(Duration::from_secs(2), closed_rx)
            .await
            .expect("upstream socket must close promptly when receiver drops")
            .expect("closed signal");
        server.await.expect("server");

        // 3. Verify output cap stops runaway streams cleanly with an error.
        let (tx, mut cap_rx) = mpsc::channel(8);
        let payload = "data: {\"choices\":[{\"delta\":{\"content\":\"1234567890\"}}]}\n\n\
                       data: {\"choices\":[{\"delta\":{\"content\":\"1234567890\"}}]}\n\n";
        let reader = StreamLineReader::new(BufReader::new(payload.as_bytes()), false, None);
        drive_sse_stream(
            reader,
            tx,
            Duration::from_secs(5),
            Duration::from_secs(10),
            15,
        )
        .await;
        assert_eq!(
            cap_rx.recv().await.expect("first").expect("ok"),
            "1234567890"
        );
        let cap_err = cap_rx
            .recv()
            .await
            .expect("cap error")
            .expect_err("must enforce output cap");
        assert!(cap_err.contains("maximum output size"));
    }

    #[tokio::test]
    async fn sse_content_length_premature_eof_returns_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 4096];
            let _ = sock.read(&mut req_buf).await;
            // Declare Content-Length: 200, send one partial SSE frame (< 200 bytes), then close TCP.
            let partial = "data: {\"choices\":[{\"delta\":{\"content\":\"truncated\"}}]}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{partial}"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            drop(sock);
        });

        let endpoint = format!("http://{addr}");
        let cfg = test_config(Some(&endpoint), Some(KeeperTier::Tier2), true);
        let client = KeeperClient::from_config(&cfg);
        let mut rx = client
            .chat_completion_stream(
                vec![ChatMessage {
                    role: "user".to_owned(),
                    content: "hi".to_owned(),
                }],
                32,
                0.0,
            )
            .await
            .expect("open stream");

        let first = rx.recv().await.expect("first token").expect("ok delta");
        assert_eq!(first, "truncated");
        let err =
            rx.recv().await.expect("EOF error").expect_err(
                "premature TCP EOF before Content-Length must fail instead of silent done",
            );
        assert!(
            err.contains("unexpected EOF before Content-Length"),
            "unexpected error: {err}"
        );
        assert!(rx.recv().await.is_none());

        server.await.expect("server");
    }
}
