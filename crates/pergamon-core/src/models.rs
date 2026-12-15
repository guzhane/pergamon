//! Offline GGUF model registry and Tier 4 specialist hooks (PGM-505).

use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{HardwareProfile, KeeperTier};
use crate::error::{PergamonError, Result};

/// 4-byte ASCII magic prefix for GGUF model files.
pub const GGUF_MAGIC: &[u8; 4] = b"GGUF";

/// Fixed byte length of the GGUF header prefix (magic + version + tensor count + metadata KV count).
pub const GGUF_HEADER_LEN: usize = 24;

/// Streaming chunk size (64 KiB) used for BLAKE3 model verification.
const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// Parsed fixed-width GGUF header fields.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GgufHeader {
    pub version: u32,
    pub tensor_count: u64,
    pub metadata_kv_count: u64,
}

/// Validates and parses the 24-byte GGUF header prefix.
pub fn parse_gguf_header(bytes: &[u8]) -> Result<GgufHeader> {
    if bytes.len() < GGUF_HEADER_LEN {
        return Err(PergamonError::InvalidPack(format!(
            "truncated GGUF header: expected at least {GGUF_HEADER_LEN} bytes, got {}",
            bytes.len()
        )));
    }

    if &bytes[0..4] != GGUF_MAGIC {
        return Err(PergamonError::InvalidPack(format!(
            "invalid GGUF magic: expected b\"GGUF\", got {:02X?}",
            &bytes[0..4]
        )));
    }

    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 && version != 3 {
        return Err(PergamonError::UnsupportedVersion(format!(
            "unsupported GGUF version {version} (expected 2 or 3)"
        )));
    }

    let tensor_count = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    let metadata_kv_count = u64::from_le_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);

    Ok(GgufHeader {
        version,
        tensor_count,
        metadata_kv_count,
    })
}

/// Builds a minimal 24-byte GGUF header for tests and synthetic local fixtures.
#[must_use]
pub fn build_minimal_gguf_header(
    version: u32,
    tensor_count: u64,
    metadata_kv_count: u64,
) -> [u8; 24] {
    let mut buf = [0u8; GGUF_HEADER_LEN];
    buf[0..4].copy_from_slice(GGUF_MAGIC);
    buf[4..8].copy_from_slice(&version.to_le_bytes());
    buf[8..16].copy_from_slice(&tensor_count.to_le_bytes());
    buf[16..24].copy_from_slice(&metadata_kv_count.to_le_bytes());
    buf
}

/// Functional role of a local GGUF model.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelRole {
    Chat,
    Embed,
    Whisper,
    Translate,
    Vision,
}

impl fmt::Display for ModelRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Chat => "chat",
            Self::Embed => "embed",
            Self::Whisper => "whisper",
            Self::Translate => "translate",
            Self::Vision => "vision",
        };
        f.write_str(s)
    }
}

/// Optional `<stem>.toml` sidecar manifest placed alongside `<stem>.gguf`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelManifest {
    pub name: Option<String>,
    pub tier: Option<KeeperTier>,
    pub role: Option<ModelRole>,
    pub ram_mb: Option<u64>,
    pub recommended_flags: Option<String>,
    pub expected_blake3: Option<String>,
}

/// A validated GGUF model discovered in the offline models directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedModel {
    pub filename: String,
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
    pub gguf_version: u32,
    pub tensor_count: u64,
    pub tier: KeeperTier,
    pub role: ModelRole,
    pub estimated_ram_mb: u64,
    pub recommended_flags: String,
    pub expected_blake3: Option<String>,
    pub verified: Option<bool>,
}

/// Scans `models_dir` for valid `*.gguf` files sorted by filename.
///
/// Returns an empty list if `models_dir` does not exist. Files with invalid or
/// truncated GGUF headers are skipped cleanly.
pub fn scan_models_dir(models_dir: &Path) -> Result<Vec<DetectedModel>> {
    let read_dir = match std::fs::read_dir(models_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(PergamonError::Io(err)),
    };

    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_gguf = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"));
        if !is_gguf {
            continue;
        }
        if let Some(filename) = path.file_name().and_then(|n| n.to_str()) {
            candidates.push((filename.to_owned(), path));
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    let mut detected = Vec::new();
    for (filename, path) in candidates {
        let Ok(mut file) = File::open(&path) else {
            continue;
        };

        let mut header_buf = [0u8; GGUF_HEADER_LEN];
        if file.read_exact(&mut header_buf).is_err() {
            continue;
        }
        let Ok(header) = parse_gguf_header(&header_buf) else {
            continue;
        };

        let size_bytes = file.metadata()?.len();
        let manifest = load_sidecar_manifest(&path);

        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&filename)
            .to_owned();
        let role = manifest.role.unwrap_or_else(|| infer_role(&filename));
        let tier = manifest
            .tier
            .unwrap_or_else(|| infer_tier(&stem, role, size_bytes));
        let name = manifest.name.unwrap_or(stem);
        let estimated_ram_mb = manifest
            .ram_mb
            .unwrap_or_else(|| estimate_ram_mb(size_bytes));
        let recommended_flags = manifest
            .recommended_flags
            .filter(|flags| is_safe_recommended_flags(flags))
            .unwrap_or_else(|| default_recommended_flags(&filename, tier, role));

        detected.push(DetectedModel {
            filename,
            path,
            name,
            size_bytes,
            gguf_version: header.version,
            tensor_count: header.tensor_count,
            tier,
            role,
            estimated_ram_mb,
            recommended_flags,
            expected_blake3: manifest.expected_blake3,
            verified: None,
        });
    }

    Ok(detected)
}

/// Streams a model's `.gguf` file in 64 KiB chunks to compute its BLAKE3 hex digest
/// and compares it against `expected_blake3` when present.
pub fn verify_model_blake3(model: &DetectedModel) -> Result<(String, Option<bool>)> {
    let mut file = File::open(&model.path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; HASH_CHUNK_BYTES];

    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(PergamonError::Io(err)),
        }
    }

    let digest = hasher.finalize().to_hex().to_string();
    let matched = model
        .expected_blake3
        .as_deref()
        .map(|expected| expected.trim().eq_ignore_ascii_case(&digest));

    Ok((digest, matched))
}

fn load_sidecar_manifest(gguf_path: &Path) -> ModelManifest {
    let sidecar_path = gguf_path.with_extension("toml");
    if !sidecar_path.is_file() {
        return ModelManifest::default();
    }
    let raw = match std::fs::read_to_string(&sidecar_path) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!(
                path = %sidecar_path.display(),
                error = %err,
                "failed to read model sidecar manifest; falling back to inferred metadata"
            );
            return ModelManifest::default();
        }
    };
    match toml::from_str::<ModelManifest>(&raw) {
        Ok(manifest) => manifest,
        Err(err) => {
            tracing::warn!(
                path = %sidecar_path.display(),
                error = %err,
                "ignoring malformed model sidecar manifest; falling back to inferred metadata"
            );
            ModelManifest::default()
        }
    }
}

fn infer_role(filename: &str) -> ModelRole {
    let lower = filename.to_ascii_lowercase();
    if lower.contains("whisper") {
        ModelRole::Whisper
    } else if lower.contains("embed")
        || lower.contains("bge")
        || lower.contains("nomic")
        || lower.contains("minilm")
    {
        ModelRole::Embed
    } else if lower.contains("opus-mt") || lower.contains("translate") || lower.contains("nllb") {
        ModelRole::Translate
    } else if lower.contains("vision")
        || lower.contains("llava")
        || lower.contains("moondream")
        || lower.contains("mmproj")
    {
        ModelRole::Vision
    } else {
        ModelRole::Chat
    }
}

fn infer_tier(stem: &str, role: ModelRole, size_bytes: u64) -> KeeperTier {
    if matches!(
        role,
        ModelRole::Whisper | ModelRole::Translate | ModelRole::Vision
    ) {
        return KeeperTier::Tier4;
    }

    if let Some(params_b) = parse_param_billions(stem) {
        return if params_b <= 1.2 {
            KeeperTier::Tier1
        } else if params_b <= 4.5 {
            KeeperTier::Tier2
        } else if params_b <= 10.0 {
            KeeperTier::Tier3
        } else {
            KeeperTier::Tier4
        };
    }

    let lower = stem.to_ascii_lowercase();
    if lower.contains("tiny") || lower.contains("smol") {
        return KeeperTier::Tier1;
    }

    const ONE_GB: u64 = 1_000_000_000;
    const THREE_GB: u64 = 3_000_000_000;
    const EIGHT_GB: u64 = 8_000_000_000;

    if size_bytes < ONE_GB {
        KeeperTier::Tier1
    } else if size_bytes < THREE_GB {
        KeeperTier::Tier2
    } else if size_bytes < EIGHT_GB {
        KeeperTier::Tier3
    } else {
        KeeperTier::Tier4
    }
}

fn parse_param_billions(stem: &str) -> Option<f64> {
    let bytes = stem.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let at_start_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_start_boundary && bytes[i].is_ascii_digit() {
            let start = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let num_end = i;
            if i < len && (bytes[i] == b'b' || bytes[i] == b'B') {
                let after_b = i + 1;
                let at_end_boundary = after_b == len || !bytes[after_b].is_ascii_alphanumeric();
                if at_end_boundary
                    && let Ok(val) = stem[start..num_end].parse::<f64>()
                    && val.is_finite()
                    && val > 0.0
                {
                    return Some(val);
                }
                i = after_b;
            }
        } else {
            i += 1;
        }
    }

    None
}

fn estimate_ram_mb(size_bytes: u64) -> u64 {
    let inflated = size_bytes.saturating_mul(5) / 4;
    (inflated / (1024 * 1024)).max(1)
}

fn is_safe_recommended_flags(flags: &str) -> bool {
    !flags.trim().is_empty()
        && !flags
            .chars()
            .any(|c| c.is_control() || matches!(c, ';' | '|' | '&' | '`' | '$' | '<' | '>'))
}

fn shell_quote_filename(filename: &str) -> String {
    let is_clean = !filename.is_empty()
        && !filename.starts_with('-')
        && filename
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if is_clean {
        return filename.to_owned();
    }

    let sanitized: String = filename.chars().filter(|c| !c.is_control()).collect();
    let prefixed = if sanitized.starts_with('-') {
        format!("./{sanitized}")
    } else {
        sanitized
    };
    let escaped = prefixed.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn default_recommended_flags(filename: &str, tier: KeeperTier, role: ModelRole) -> String {
    let ctx = match tier {
        KeeperTier::Tier0 | KeeperTier::Tier1 => 1024,
        KeeperTier::Tier2 => 4096,
        KeeperTier::Tier3 | KeeperTier::Tier4 => 8192,
    };
    let threads = match tier {
        KeeperTier::Tier0 | KeeperTier::Tier1 => 2,
        KeeperTier::Tier2 | KeeperTier::Tier3 | KeeperTier::Tier4 => 4,
    };
    let embed_flag = if role == ModelRole::Embed {
        " --embeddings"
    } else {
        ""
    };
    let quoted = shell_quote_filename(filename);
    format!("llama-server -m {quoted} -c {ctx} -t {threads}{embed_flag}")
}

/// Fixed RAM reserve (in MiB) kept for the kernel, tmpfs overlay, cog, and server.
pub const KEEPER_RAM_RESERVE_MIB: u64 = 1536;

/// Effective Keeper AI plan selected for a hardware profile, RAM size, and local model set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveKeeperPlan {
    pub tier: KeeperTier,
    pub ram_budget_mib: u64,
    pub chat_model: Option<DetectedModel>,
    pub embed_model: Option<DetectedModel>,
    pub reason: String,
}

/// Returns the effective RAM requirement (in MiB) for a detected GGUF model.
#[must_use]
pub fn effective_model_ram_mb(model: &DetectedModel) -> u64 {
    if model.estimated_ram_mb > 0 {
        model.estimated_ram_mb
    } else {
        (model.size_bytes / (1024 * 1024)).saturating_mul(12) / 10 + 128
    }
}

/// Resolves the effective Keeper tier and best-fitting chat/embed models within the
/// profile cap and available RAM budget (`mem_total_mib - KEEPER_RAM_RESERVE_MIB`).
#[must_use]
pub fn resolve_effective_keeper_tier(
    profile: HardwareProfile,
    mem_total_mib: u64,
    models: &[DetectedModel],
) -> EffectiveKeeperPlan {
    let profile_cap = profile.default_keeper_tier();
    let ram_budget_mib = mem_total_mib.saturating_sub(KEEPER_RAM_RESERVE_MIB);

    if profile_cap == KeeperTier::Tier0 {
        return EffectiveKeeperPlan {
            tier: KeeperTier::Tier0,
            ram_budget_mib,
            chat_model: None,
            embed_model: None,
            reason: format!("profile '{profile}' caps Keeper at tier0"),
        };
    }

    let best_chat = models
        .iter()
        .filter(|m| {
            m.role == ModelRole::Chat
                && m.tier > KeeperTier::Tier0
                && m.tier <= profile_cap
                && effective_model_ram_mb(m) <= ram_budget_mib
        })
        .max_by(|a, b| {
            a.tier
                .cmp(&b.tier)
                .then_with(|| effective_model_ram_mb(a).cmp(&effective_model_ram_mb(b)))
                .then_with(|| b.filename.cmp(&a.filename))
        })
        .cloned();

    let Some(chat) = best_chat else {
        let reason = if models.is_empty() {
            "no local GGUF models found".to_owned()
        } else {
            format!(
                "no chat model fits within {ram_budget_mib} MiB RAM budget and {profile_cap} profile cap"
            )
        };
        return EffectiveKeeperPlan {
            tier: KeeperTier::Tier0,
            ram_budget_mib,
            chat_model: None,
            embed_model: None,
            reason,
        };
    };

    let chat_ram = effective_model_ram_mb(&chat);
    let best_embed = models
        .iter()
        .filter(|m| {
            m.role == ModelRole::Embed
                && chat_ram.saturating_add(effective_model_ram_mb(m)) <= ram_budget_mib
        })
        .max_by(|a, b| {
            effective_model_ram_mb(a)
                .cmp(&effective_model_ram_mb(b))
                .then_with(|| b.filename.cmp(&a.filename))
        })
        .cloned();

    let tier = chat.tier.min(profile_cap);
    let reason = match &best_embed {
        Some(embed) => format!(
            "selected {} ({}) + {} ({}) within {ram_budget_mib} MiB RAM budget",
            chat.name, chat.tier, embed.name, embed.role
        ),
        None => format!(
            "selected {} ({}) within {ram_budget_mib} MiB RAM budget",
            chat.name, chat.tier
        ),
    };

    EffectiveKeeperPlan {
        tier,
        ram_budget_mib,
        chat_model: Some(chat),
        embed_model: best_embed,
        reason,
    }
}

/// Kind of optional Tier 4 offline specialist service.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpecialistKind {
    WhisperVoice,
    OpusMtTranslate,
    VisionIdentify,
}

impl fmt::Display for SpecialistKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::WhisperVoice => "whisper-voice",
            Self::OpusMtTranslate => "opus-mt-translate",
            Self::VisionIdentify => "vision-identify",
        };
        f.write_str(s)
    }
}

/// Registration entry for a Tier 4 specialist hook.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecialistHook {
    pub kind: SpecialistKind,
    pub name: String,
    pub endpoint: String,
    pub model: Option<String>,
    pub enabled: bool,
}

/// Registry of configured Tier 4 specialist hooks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecialistRegistry {
    hooks: Vec<SpecialistHook>,
}

impl SpecialistRegistry {
    /// Creates an empty specialist registry.
    #[must_use]
    pub fn new() -> Self {
        Self { hooks: Vec::new() }
    }

    /// Registers a specialist hook, replacing any existing hook of the same kind.
    pub fn register(&mut self, hook: SpecialistHook) {
        if let Some(existing) = self.hooks.iter_mut().find(|h| h.kind == hook.kind) {
            *existing = hook;
        } else {
            self.hooks.push(hook);
        }
    }

    /// Looks up a registered specialist hook by kind.
    #[must_use]
    pub fn get(&self, kind: SpecialistKind) -> Option<&SpecialistHook> {
        self.hooks.iter().find(|h| h.kind == kind)
    }

    /// Lists all enabled specialist hooks in registration order.
    #[must_use]
    pub fn list_enabled(&self) -> Vec<&SpecialistHook> {
        self.hooks.iter().filter(|h| h.enabled).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pergamon-models-test-{label}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parse_gguf_header_valid_v2_and_v3() {
        let v2_bytes = build_minimal_gguf_header(2, 128, 42);
        let v2 = parse_gguf_header(&v2_bytes).expect("parse v2 header");
        assert_eq!(
            v2,
            GgufHeader {
                version: 2,
                tensor_count: 128,
                metadata_kv_count: 42,
            }
        );

        let mut v3_with_payload = build_minimal_gguf_header(3, 512, 99).to_vec();
        v3_with_payload.extend_from_slice(&[0xAB; 32]);
        let v3 = parse_gguf_header(&v3_with_payload).expect("parse v3 header");
        assert_eq!(
            v3,
            GgufHeader {
                version: 3,
                tensor_count: 512,
                metadata_kv_count: 99,
            }
        );
    }

    #[test]
    fn parse_gguf_header_rejects_invalid_inputs() {
        // Bad magic
        let mut bad_magic = build_minimal_gguf_header(3, 10, 5);
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(parse_gguf_header(&bad_magic).is_err());

        // Unsupported versions
        let v1 = build_minimal_gguf_header(1, 10, 5);
        assert!(parse_gguf_header(&v1).is_err());
        let v4 = build_minimal_gguf_header(4, 10, 5);
        assert!(parse_gguf_header(&v4).is_err());

        // Truncated headers
        assert!(parse_gguf_header(&[]).is_err());
        assert!(parse_gguf_header(&v1[..23]).is_err());
    }

    #[test]
    fn scan_models_dir_missing_returns_empty() {
        let missing = std::env::temp_dir().join(format!(
            "pergamon-nonexistent-models-dir-{}",
            std::process::id()
        ));
        let models = scan_models_dir(&missing).expect("missing dir should return empty vec");
        assert!(models.is_empty());
    }

    #[test]
    fn scan_models_dir_manifest_inferred_and_corrupt() {
        let dir = TempTestDir::new("scan");

        // 1. Valid .gguf with .toml manifest
        let mut model_a = build_minimal_gguf_header(3, 256, 30).to_vec();
        model_a.extend_from_slice(b"synthetic weights A");
        let model_a_hash = blake3::hash(&model_a).to_hex().to_string();
        fs::write(dir.path().join("alpha-custom.gguf"), &model_a).expect("write alpha gguf");
        fs::write(
            dir.path().join("alpha-custom.toml"),
            format!(
                r#"
name = "Alpha Field Guide"
tier = "tier2"
role = "chat"
ram_mb = 2048
recommended_flags = "llama-server -m alpha-custom.gguf -c 4096 -t 4 --mlock"
expected_blake3 = "{model_a_hash}"
"#
            ),
        )
        .expect("write alpha toml");

        // 2. Valid .gguf without manifest (inferred tier & flags)
        let model_b = build_minimal_gguf_header(2, 64, 12);
        fs::write(dir.path().join("beta-qwen-0.5b-q4.gguf"), model_b).expect("write beta gguf");

        // 3. Corrupt .gguf (bad magic) — must be skipped cleanly
        fs::write(dir.path().join("corrupt.gguf"), b"NOT_A_GGUF_FILE_AT_ALL!!")
            .expect("write corrupt gguf");

        // 4. Truncated and 0-byte .gguf — must be skipped cleanly
        fs::write(dir.path().join("truncated.gguf"), b"GGUF").expect("write truncated gguf");
        fs::write(dir.path().join("empty.gguf"), b"").expect("write 0-byte gguf");

        // 5. Non-.gguf file — ignored
        fs::write(dir.path().join("README.txt"), b"ignore me").expect("write readme");

        let models = scan_models_dir(dir.path()).expect("scan models dir");
        assert_eq!(models.len(), 2);

        // Sorted by filename: alpha-custom.gguf first, beta-qwen-0.5b-q4.gguf second
        let alpha = &models[0];
        assert_eq!(alpha.filename, "alpha-custom.gguf");
        assert_eq!(alpha.name, "Alpha Field Guide");
        assert_eq!(alpha.gguf_version, 3);
        assert_eq!(alpha.tensor_count, 256);
        assert_eq!(alpha.tier, KeeperTier::Tier2);
        assert_eq!(alpha.role, ModelRole::Chat);
        assert_eq!(alpha.estimated_ram_mb, 2048);
        assert_eq!(
            alpha.recommended_flags,
            "llama-server -m alpha-custom.gguf -c 4096 -t 4 --mlock"
        );
        assert_eq!(
            alpha.expected_blake3.as_deref(),
            Some(model_a_hash.as_str())
        );
        assert_eq!(alpha.verified, None);

        let beta = &models[1];
        assert_eq!(beta.filename, "beta-qwen-0.5b-q4.gguf");
        assert_eq!(beta.name, "beta-qwen-0.5b-q4");
        assert_eq!(beta.gguf_version, 2);
        assert_eq!(beta.tensor_count, 64);
        assert_eq!(beta.tier, KeeperTier::Tier1);
        assert_eq!(beta.role, ModelRole::Chat);
        assert_eq!(beta.estimated_ram_mb, 1);
        assert_eq!(
            beta.recommended_flags,
            "llama-server -m beta-qwen-0.5b-q4.gguf -c 1024 -t 2"
        );
        assert_eq!(beta.expected_blake3, None);
        assert_eq!(beta.verified, None);
    }

    #[test]
    fn verify_model_blake3_matches_and_detects_tampering() {
        let dir = TempTestDir::new("blake3");
        let model_path = dir.path().join("streamed.gguf");

        // Exceed 64 KiB to exercise multi-chunk streaming.
        let mut payload = build_minimal_gguf_header(3, 32, 8).to_vec();
        payload.extend(vec![0x5Au8; 100 * 1024]);
        let expected_hash = blake3::hash(&payload).to_hex().to_string();

        fs::write(&model_path, &payload).expect("write streamed gguf");
        fs::write(
            dir.path().join("streamed.toml"),
            format!("expected_blake3 = \"{expected_hash}\"\n"),
        )
        .expect("write streamed toml");

        let models = scan_models_dir(dir.path()).expect("scan models");
        assert_eq!(models.len(), 1);

        let (digest, verified) = verify_model_blake3(&models[0]).expect("verify matching model");
        assert_eq!(digest, expected_hash);
        assert_eq!(verified, Some(true));

        // Tamper with a single byte and re-verify
        payload[70 * 1024] ^= 0xFF;
        fs::write(&model_path, &payload).expect("write tampered gguf");

        let (tampered_digest, tampered_verified) =
            verify_model_blake3(&models[0]).expect("verify tampered model");
        assert_ne!(tampered_digest, expected_hash);
        assert_eq!(tampered_verified, Some(false));

        // Without expected_blake3, verification returns None for match status
        let mut no_expected = models[0].clone();
        no_expected.expected_blake3 = None;
        let (digest_again, match_none) =
            verify_model_blake3(&no_expected).expect("verify without expected hash");
        assert_eq!(digest_again, tampered_digest);
        assert_eq!(match_none, None);
    }

    #[test]
    fn specialist_registry_registers_and_looks_up_hooks() {
        let mut registry = SpecialistRegistry::new();
        assert!(registry.list_enabled().is_empty());
        assert!(registry.get(SpecialistKind::WhisperVoice).is_none());

        registry.register(SpecialistHook {
            kind: SpecialistKind::WhisperVoice,
            name: "Whisper.cpp Local".to_owned(),
            endpoint: "http://127.0.0.1:8081/inference".to_owned(),
            model: Some("ggml-base.en.bin".to_owned()),
            enabled: true,
        });
        registry.register(SpecialistHook {
            kind: SpecialistKind::OpusMtTranslate,
            name: "Opus-MT Offline".to_owned(),
            endpoint: "http://127.0.0.1:8082/translate".to_owned(),
            model: Some("opus-mt-en-es".to_owned()),
            enabled: false,
        });
        registry.register(SpecialistHook {
            kind: SpecialistKind::VisionIdentify,
            name: "Moondream Vision".to_owned(),
            endpoint: "http://127.0.0.1:8083/v1/chat/completions".to_owned(),
            model: Some("moondream2-q4.gguf".to_owned()),
            enabled: true,
        });

        let whisper = registry
            .get(SpecialistKind::WhisperVoice)
            .expect("whisper hook");
        assert_eq!(whisper.name, "Whisper.cpp Local");
        assert!(whisper.enabled);

        let translate = registry
            .get(SpecialistKind::OpusMtTranslate)
            .expect("translate hook");
        assert_eq!(translate.endpoint, "http://127.0.0.1:8082/translate");
        assert!(!translate.enabled);

        let vision = registry
            .get(SpecialistKind::VisionIdentify)
            .expect("vision hook");
        assert_eq!(vision.model.as_deref(), Some("moondream2-q4.gguf"));

        let enabled = registry.list_enabled();
        assert_eq!(enabled.len(), 2);
        assert_eq!(enabled[0].kind, SpecialistKind::WhisperVoice);
        assert_eq!(enabled[1].kind, SpecialistKind::VisionIdentify);

        // Updating an existing kind replaces it in place
        registry.register(SpecialistHook {
            kind: SpecialistKind::OpusMtTranslate,
            name: "Opus-MT Updated".to_owned(),
            endpoint: "http://127.0.0.1:8082/v2/translate".to_owned(),
            model: Some("opus-mt-en-fr".to_owned()),
            enabled: true,
        });
        assert_eq!(registry.list_enabled().len(), 3);
        assert_eq!(
            registry
                .get(SpecialistKind::OpusMtTranslate)
                .expect("updated translate")
                .name,
            "Opus-MT Updated"
        );
    }

    #[test]
    fn recommended_flags_shell_quoting_and_manifest_validation() {
        // Clean filenames stay unquoted
        assert_eq!(
            default_recommended_flags("qwen2.5-1.5b_q4+k.gguf", KeeperTier::Tier2, ModelRole::Chat),
            "llama-server -m qwen2.5-1.5b_q4+k.gguf -c 4096 -t 4"
        );
        // Embedding role appends --embeddings and Tier1 uses -t 2
        assert_eq!(
            default_recommended_flags("bge-small-en.gguf", KeeperTier::Tier1, ModelRole::Embed),
            "llama-server -m bge-small-en.gguf -c 1024 -t 2 --embeddings"
        );
        // Spaces
        assert_eq!(
            default_recommended_flags("my local model.gguf", KeeperTier::Tier1, ModelRole::Chat),
            "llama-server -m 'my local model.gguf' -c 1024 -t 2"
        );
        // Single quotes
        assert_eq!(
            default_recommended_flags("bob's model.gguf", KeeperTier::Tier1, ModelRole::Chat),
            "llama-server -m 'bob'\\''s model.gguf' -c 1024 -t 2"
        );
        // Shell metacharacters: $() and semicolons
        assert_eq!(
            default_recommended_flags("$(whoami);evil.gguf", KeeperTier::Tier3, ModelRole::Chat),
            "llama-server -m '$(whoami);evil.gguf' -c 8192 -t 4"
        );
        // Leading dash gets ./ prefix and single-quoting
        assert_eq!(
            default_recommended_flags("-dash-model.gguf", KeeperTier::Tier1, ModelRole::Chat),
            "llama-server -m './-dash-model.gguf' -c 1024 -t 2"
        );
        // Control characters are stripped
        assert_eq!(
            default_recommended_flags("bad\n\rname.gguf", KeeperTier::Tier1, ModelRole::Chat),
            "llama-server -m 'badname.gguf' -c 1024 -t 2"
        );

        // Manifest recommended_flags validation rejects unsafe flags and falls back
        let dir = TempTestDir::new("unsafe-flags");
        let hdr = build_minimal_gguf_header(3, 16, 4);
        let cases = [
            ("unsafe-semi", "llama-server -m a.gguf; rm -rf /"),
            ("unsafe-pipe", "llama-server -m a.gguf | cat"),
            ("unsafe-amp", "llama-server -m a.gguf && id"),
            ("unsafe-bt", "llama-server -m `id`.gguf"),
            ("unsafe-sub", "llama-server -m $(id).gguf"),
            ("unsafe-redir", "llama-server -m a.gguf > /tmp/x"),
            ("unsafe-nl", "llama-server -m a.gguf\nwhoami"),
        ];
        for (stem, bad_flags) in cases {
            fs::write(dir.path().join(format!("{stem}.gguf")), hdr).expect("write gguf");
            fs::write(
                dir.path().join(format!("{stem}.toml")),
                format!("recommended_flags = {:?}\n", bad_flags),
            )
            .expect("write toml");
        }

        let models = scan_models_dir(dir.path()).expect("scan unsafe flags dir");
        assert_eq!(models.len(), cases.len());
        for model in &models {
            assert_eq!(
                model.recommended_flags,
                default_recommended_flags(&model.filename, model.tier, model.role)
            );
        }
    }

    #[test]
    fn infer_tier_parses_decimal_and_multi_digit_param_counts() {
        let cases = [
            ("qwen3-0.8b-q4", KeeperTier::Tier1),
            ("llama-3.2-1b-instruct", KeeperTier::Tier1),
            ("qwen3-1.7b-q4", KeeperTier::Tier2),
            ("phi-3.8b-mini", KeeperTier::Tier2),
            ("mistral-7b-v0.3", KeeperTier::Tier3),
            ("llama-3-8b-q4", KeeperTier::Tier3),
            ("mistral-nemo-12b-q4", KeeperTier::Tier4),
            ("gemma-2-27b-q4", KeeperTier::Tier4),
            ("model.1.7b.q4_k_m", KeeperTier::Tier2),
            ("tinyllama-q4", KeeperTier::Tier1),
            ("smollm-q4", KeeperTier::Tier1),
        ];
        for (stem, expected) in cases {
            assert_eq!(
                infer_tier(stem, ModelRole::Chat, 24),
                expected,
                "stem={stem}"
            );
        }

        // Hex/identifier substrings like "7bf3a1" must not match as 7B; falls back to size_bytes
        assert_eq!(
            infer_tier("sha256-7bf3a1", ModelRole::Chat, 24),
            KeeperTier::Tier1
        );
        assert_eq!(
            infer_tier("sha256-7bf3a1", ModelRole::Chat, 4_000_000_000),
            KeeperTier::Tier3
        );
    }

    #[test]
    fn verify_model_blake3_accepts_uppercase_and_whitespace_padded_hash() {
        let dir = TempTestDir::new("blake3-case");
        let model_path = dir.path().join("upper.gguf");
        let payload = build_minimal_gguf_header(3, 4, 2);
        let expected_upper = format!("  {} \n", blake3::hash(&payload).to_hex().to_uppercase());

        fs::write(&model_path, payload).expect("write upper gguf");
        fs::write(
            dir.path().join("upper.toml"),
            format!("expected_blake3 = {:?}\n", expected_upper),
        )
        .expect("write upper toml");

        let models = scan_models_dir(dir.path()).expect("scan upper dir");
        assert_eq!(models.len(), 1);

        let (digest, verified) = verify_model_blake3(&models[0]).expect("verify upper hash");
        assert_eq!(digest, blake3::hash(&payload).to_hex().to_string());
        assert_eq!(verified, Some(true));
    }

    fn make_test_model(
        filename: &str,
        role: ModelRole,
        tier: KeeperTier,
        estimated_ram_mb: u64,
    ) -> DetectedModel {
        DetectedModel {
            filename: filename.to_owned(),
            path: PathBuf::from(format!("/models/{filename}")),
            name: filename.trim_end_matches(".gguf").to_owned(),
            size_bytes: 1_000_000_000,
            gguf_version: 3,
            tensor_count: 100,
            tier,
            role,
            estimated_ram_mb,
            recommended_flags: String::new(),
            expected_blake3: None,
            verified: None,
        }
    }

    #[test]
    fn resolve_effective_keeper_tier_handles_budgets_caps_and_bundles() {
        let compact_bundle = vec![
            make_test_model(
                "qwen2.5-1.5b-q4.gguf",
                ModelRole::Chat,
                KeeperTier::Tier2,
                1600,
            ),
            make_test_model(
                "bge-small-en.gguf",
                ModelRole::Embed,
                KeeperTier::Tier1,
                200,
            ),
        ];

        // 16 GB + compact bundle -> Tier 2 (capped by present model, not Tier 3)
        let desktop_plan =
            resolve_effective_keeper_tier(HardwareProfile::Desktop, 16384, &compact_bundle);
        assert_eq!(desktop_plan.tier, KeeperTier::Tier2);
        assert_eq!(desktop_plan.ram_budget_mib, 16384 - KEEPER_RAM_RESERVE_MIB);
        assert_eq!(
            desktop_plan
                .chat_model
                .as_ref()
                .map(|m| m.filename.as_str()),
            Some("qwen2.5-1.5b-q4.gguf")
        );
        assert_eq!(
            desktop_plan
                .embed_model
                .as_ref()
                .map(|m| m.filename.as_str()),
            Some("bge-small-en.gguf")
        );

        // 2 GB -> Tier 0 (RAM budget 512 MiB < 1600 MiB)
        let low_ram_plan =
            resolve_effective_keeper_tier(HardwareProfile::Pi4, 2048, &compact_bundle);
        assert_eq!(low_ram_plan.tier, KeeperTier::Tier0);
        assert_eq!(low_ram_plan.ram_budget_mib, 512);
        assert!(low_ram_plan.chat_model.is_none());
        assert!(low_ram_plan.embed_model.is_none());

        // 8 GB + compact bundle -> Tier 2 with both chat & embed selected
        let pi5_plan = resolve_effective_keeper_tier(HardwareProfile::Pi5, 8192, &compact_bundle);
        assert_eq!(pi5_plan.tier, KeeperTier::Tier2);
        assert_eq!(
            pi5_plan.chat_model.as_ref().map(|m| m.filename.as_str()),
            Some("qwen2.5-1.5b-q4.gguf")
        );
        assert_eq!(
            pi5_plan.embed_model.as_ref().map(|m| m.filename.as_str()),
            Some("bge-small-en.gguf")
        );

        // Empty models -> Tier 0
        let empty_plan = resolve_effective_keeper_tier(HardwareProfile::Desktop, 16384, &[]);
        assert_eq!(empty_plan.tier, KeeperTier::Tier0);
        assert!(empty_plan.chat_model.is_none());
        assert!(empty_plan.embed_model.is_none());

        // Pi3 profile even with 8 GB -> Tier 0 (capped by profile)
        let pi3_plan = resolve_effective_keeper_tier(HardwareProfile::Pi3, 8192, &compact_bundle);
        assert_eq!(pi3_plan.tier, KeeperTier::Tier0);
        assert!(pi3_plan.chat_model.is_none());
        assert!(pi3_plan.embed_model.is_none());
    }
}
