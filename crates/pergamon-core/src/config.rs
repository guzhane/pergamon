//! Configuration system and Raspberry Pi / Desktop hardware profiles for Pergamon.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default config filename checked in the current working directory when `--config` is omitted.
pub const DEFAULT_CONFIG_FILENAME: &str = "pergamon.toml";

/// Target hardware profile determining default concurrency and memory budgets.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HardwareProfile {
    #[serde(rename = "auto")]
    Auto,
    PiZero,
    #[default]
    Pi3,
    Pi4,
    Pi5,
    Desktop,
}

/// Hardware resources detected from the host operating system.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DetectedHardware {
    pub mem_total_mib: u64,
    pub cpu_count: usize,
}

/// Outcome of resolving `HardwareProfile::Auto` against host hardware.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AutoProfileResolution {
    pub resolved_profile: HardwareProfile,
    pub detected: Option<DetectedHardware>,
    pub fell_back: bool,
    pub capped_workers: Option<usize>,
}

/// Parses `MemTotal: <kB> kB` from Linux `/proc/meminfo` into whole MiB.
#[must_use]
pub fn parse_meminfo_total_mib(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb_str = rest.split_whitespace().next()?;
            let kb = kb_str.parse::<u64>().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

/// Detects total system RAM (in MiB) and logical CPU count on Linux hosts.
#[must_use]
pub fn detect_hardware() -> Option<DetectedHardware> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mem_total_mib = parse_meminfo_total_mib(&meminfo)?;
    let cpu_count = std::thread::available_parallelism()
        .ok()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    Some(DetectedHardware {
        mem_total_mib,
        cpu_count,
    })
}

impl HardwareProfile {
    /// Selects a concrete hardware profile based on total physical RAM in MiB.
    #[must_use]
    pub const fn from_mem_mib(mem_mib: u64) -> Self {
        if mem_mib < 768 {
            Self::PiZero
        } else if mem_mib < 2048 {
            Self::Pi3
        } else if mem_mib < 6144 {
            Self::Pi4
        } else if mem_mib < 12288 {
            Self::Pi5
        } else {
            Self::Desktop
        }
    }

    /// Resolves `HardwareProfile::Auto` using detected hardware, falling back to
    /// `Pi3` when hardware detection is unavailable.
    ///
    /// Returns `(resolved_profile, fell_back)`.
    #[must_use]
    pub const fn resolve(self, hw: Option<DetectedHardware>) -> (Self, bool) {
        match self {
            Self::Auto => match hw {
                Some(h) => (Self::from_mem_mib(h.mem_total_mib), false),
                None => (Self::Pi3, true),
            },
            concrete => (concrete, false),
        }
    }

    /// Systemd `(MemoryHigh, MemoryMax)` limits for this hardware profile.
    #[must_use]
    pub const fn memory_limits(self) -> (&'static str, &'static str) {
        match self {
            Self::PiZero | Self::Pi3 | Self::Auto => ("96M", "128M"),
            Self::Pi4 => ("192M", "256M"),
            Self::Pi5 | Self::Desktop => ("384M", "512M"),
        }
    }

    /// Default HTTP/worker thread count for this hardware profile.
    #[must_use]
    pub const fn worker_threads(self) -> usize {
        match self {
            Self::PiZero => 1,
            Self::Pi3 | Self::Auto => 2,
            Self::Pi4 | Self::Pi5 => 4,
            Self::Desktop => 8,
        }
    }

    /// Default SQLite page cache size in KiB for this hardware profile.
    #[must_use]
    pub const fn sqlite_cache_kb(self) -> usize {
        match self {
            Self::PiZero => 1024,
            Self::Pi3 | Self::Auto => 2048,
            Self::Pi4 => 8192,
            Self::Pi5 => 16384,
            Self::Desktop => 32768,
        }
    }

    /// Default Zstd block LRU cache size in MiB for this hardware profile.
    #[must_use]
    pub const fn block_lru_mb(self) -> usize {
        match self {
            Self::PiZero => 2,
            Self::Pi3 | Self::Auto => 4,
            Self::Pi4 => 16,
            Self::Pi5 => 32,
            Self::Desktop => 64,
        }
    }

    /// Default maximum number of concurrently open `.perg` pack handles.
    #[must_use]
    pub const fn max_open_packs(self) -> usize {
        match self {
            Self::PiZero => 6,
            Self::Pi3 | Self::Auto => 10,
            Self::Pi4 => 24,
            Self::Pi5 => 32,
            Self::Desktop => 64,
        }
    }

    /// Default Keeper AI tier for this hardware profile.
    #[must_use]
    pub const fn default_keeper_tier(self) -> KeeperTier {
        match self {
            Self::PiZero | Self::Pi3 | Self::Auto => KeeperTier::Tier0,
            Self::Pi4 => KeeperTier::Tier2,
            Self::Pi5 | Self::Desktop => KeeperTier::Tier3,
        }
    }
}

impl fmt::Display for HardwareProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Auto => "auto",
            Self::PiZero => "pi-zero",
            Self::Pi3 => "pi3",
            Self::Pi4 => "pi4",
            Self::Pi5 => "pi5",
            Self::Desktop => "desktop",
        };
        f.write_str(s)
    }
}

impl FromStr for HardwareProfile {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "pi-zero" => Ok(Self::PiZero),
            "pi3" => Ok(Self::Pi3),
            "pi4" => Ok(Self::Pi4),
            "pi5" => Ok(Self::Pi5),
            "desktop" => Ok(Self::Desktop),
            _ => Err(ConfigError::InvalidProfile(s.to_owned())),
        }
    }
}

/// Capability tier for the optional local Keeper AI assistant.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeeperTier {
    Tier0,
    Tier1,
    Tier2,
    Tier3,
    Tier4,
}

impl fmt::Display for KeeperTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Tier0 => "tier0",
            Self::Tier1 => "tier1",
            Self::Tier2 => "tier2",
            Self::Tier3 => "tier3",
            Self::Tier4 => "tier4",
        };
        f.write_str(s)
    }
}

impl FromStr for KeeperTier {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tier0" => Ok(Self::Tier0),
            "tier1" => Ok(Self::Tier1),
            "tier2" => Ok(Self::Tier2),
            "tier3" => Ok(Self::Tier3),
            "tier4" => Ok(Self::Tier4),
            _ => Err(ConfigError::Validation(format!(
                "unknown keeper tier '{s}' (expected tier0, tier1, tier2, tier3, or tier4)"
            ))),
        }
    }
}

/// Errors produced while loading, parsing, or validating Pergamon configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse TOML config: {0}")]
    TomlParse(#[from] toml::de::Error),

    #[error("failed to serialize TOML config: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    #[error("unknown hardware profile '{0}' (expected auto, pi-zero, pi3, pi4, pi5, or desktop)")]
    InvalidProfile(String),

    #[error("invalid environment variable {name}='{value}': {reason}")]
    InvalidEnvVar {
        name: &'static str,
        value: String,
        reason: String,
    },

    #[error("invalid configuration: {0}")]
    Validation(String),
}

/// Top-level Pergamon configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub profile: HardwareProfile,
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub emergency_links: Vec<EmergencyLink>,
    pub keeper: KeeperConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile: HardwareProfile::default(),
            server: ServerConfig::default(),
            storage: StorageConfig::default(),
            emergency_links: default_emergency_links(),
            keeper: KeeperConfig::default(),
        }
    }
}

/// HTTP server bind and concurrency settings.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    pub port: u16,
    pub worker_threads: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_token: Option<String>,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind", &self.bind)
            .field("port", &self.port)
            .field("worker_threads", &self.worker_threads)
            .field(
                "admin_token",
                &self.admin_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0".to_owned(),
            port: 8080,
            worker_threads: None,
            admin_token: None,
        }
    }
}

/// Pack, data, and cache storage settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub packs_dir: PathBuf,
    pub data_dir: PathBuf,
    pub models_dir: PathBuf,
    pub sqlite_cache_kb: Option<usize>,
    pub block_lru_mb: Option<usize>,
    pub max_open_packs: Option<usize>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            packs_dir: PathBuf::from("./packs"),
            data_dir: PathBuf::from("./data"),
            models_dir: PathBuf::from("./models"),
            sqlite_cache_kb: None,
            block_lru_mb: None,
            max_open_packs: None,
        }
    }
}

/// Quick-access survival strip link displayed on the Pergamon home page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmergencyLink {
    pub label: String,
    pub query_or_path: String,
    pub icon: Option<String>,
}

/// Optional local LLM ("Keeper") configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeeperConfig {
    pub enabled: bool,
    pub tier: Option<KeeperTier>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    pub timeout_secs: u64,
}

impl Default for KeeperConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            tier: None,
            endpoint: None,
            model: None,
            embedding_endpoint: None,
            embedding_model: None,
            timeout_secs: 60,
        }
    }
}

/// Default 5-item survival quick-access strip.
#[must_use]
pub fn default_emergency_links() -> Vec<EmergencyLink> {
    vec![
        EmergencyLink {
            label: "Water Purification".to_owned(),
            query_or_path: "water purification".to_owned(),
            icon: Some("droplet".to_owned()),
        },
        EmergencyLink {
            label: "Trauma / First Aid".to_owned(),
            query_or_path: "trauma first aid".to_owned(),
            icon: Some("heart-pulse".to_owned()),
        },
        EmergencyLink {
            label: "Fire & Shelter".to_owned(),
            query_or_path: "fire and shelter".to_owned(),
            icon: Some("flame".to_owned()),
        },
        EmergencyLink {
            label: "Radio Frequencies".to_owned(),
            query_or_path: "radio frequencies".to_owned(),
            icon: Some("radio".to_owned()),
        },
        EmergencyLink {
            label: "Local Map".to_owned(),
            query_or_path: "/maps".to_owned(),
            icon: Some("map".to_owned()),
        },
    ]
}

impl Config {
    /// Deserializes a `Config` from a TOML string, filling omitted fields with defaults.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }

    /// Reads and parses a `Config` from a TOML file on disk.
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&contents)
    }

    /// Loads configuration using the standard precedence chain:
    /// defaults -> explicit file (or `./pergamon.toml` if present) -> `PERGAMON_*` env vars.
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut cfg = match path {
            Some(p) => Self::from_file(p)?,
            None => {
                let default_path = Path::new(DEFAULT_CONFIG_FILENAME);
                if default_path.exists() {
                    Self::from_file(default_path)?
                } else {
                    Self::default()
                }
            }
        };

        cfg.apply_env()?;
        Ok(cfg)
    }

    /// Applies `PERGAMON_*` overrides from the process environment.
    pub fn apply_env(&mut self) -> Result<(), ConfigError> {
        self.apply_env_with(|key| std::env::var(key).ok())
    }

    /// Applies `PERGAMON_*` overrides using a caller-supplied lookup function.
    pub fn apply_env_with<F>(&mut self, get: F) -> Result<(), ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(val) = get("PERGAMON_PROFILE") {
            self.profile = HardwareProfile::from_str(&val)?;
        }
        if let Some(val) = get("PERGAMON_BIND") {
            self.server.bind = val;
        }
        if let Some(val) = get("PERGAMON_PORT") {
            self.server.port =
                val.trim()
                    .parse::<u16>()
                    .map_err(|err| ConfigError::InvalidEnvVar {
                        name: "PERGAMON_PORT",
                        value: val,
                        reason: err.to_string(),
                    })?;
        }
        if let Some(val) = get("PERGAMON_ADMIN_TOKEN") {
            let trimmed = val.trim();
            self.server.admin_token = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        }
        if let Some(val) = get("PERGAMON_PACKS_DIR") {
            self.storage.packs_dir = PathBuf::from(val);
        }
        if let Some(val) = get("PERGAMON_DATA_DIR") {
            self.storage.data_dir = PathBuf::from(val);
        }
        if let Some(val) = get("PERGAMON_MODELS_DIR") {
            self.storage.models_dir = PathBuf::from(val);
        }
        if let Some(val) = get("PERGAMON_KEEPER_ENABLED") {
            self.keeper.enabled = parse_env_bool("PERGAMON_KEEPER_ENABLED", &val)?;
        }
        if let Some(val) = get("PERGAMON_KEEPER_TIER") {
            self.keeper.tier =
                Some(
                    KeeperTier::from_str(&val).map_err(|err| ConfigError::InvalidEnvVar {
                        name: "PERGAMON_KEEPER_TIER",
                        value: val,
                        reason: err.to_string(),
                    })?,
                );
        }
        if let Some(val) = get("PERGAMON_KEEPER_ENDPOINT") {
            self.keeper.endpoint = Some(val);
        }
        if let Some(val) = get("PERGAMON_KEEPER_MODEL") {
            self.keeper.model = Some(val);
        }
        if let Some(val) = get("PERGAMON_KEEPER_EMBEDDING_ENDPOINT") {
            self.keeper.embedding_endpoint = Some(val);
        }
        if let Some(val) = get("PERGAMON_KEEPER_EMBEDDING_MODEL") {
            self.keeper.embedding_model = Some(val);
        }

        Ok(())
    }

    /// Resolves `HardwareProfile::Auto` using caller-supplied hardware info.
    ///
    /// Returns `None` when `self.profile` is already a concrete profile.
    pub fn resolve_auto_profile_with(
        &mut self,
        hw: Option<DetectedHardware>,
    ) -> Option<AutoProfileResolution> {
        if self.profile != HardwareProfile::Auto {
            return None;
        }
        let (resolved_profile, fell_back) = self.profile.resolve(hw);
        self.profile = resolved_profile;
        let mut capped_workers = None;
        if self.server.worker_threads.is_none()
            && let Some(h) = hw
            && h.cpu_count > 0
        {
            let workers = resolved_profile.worker_threads().min(h.cpu_count.max(1));
            self.server.worker_threads = Some(workers);
            capped_workers = Some(workers);
        }
        Some(AutoProfileResolution {
            resolved_profile,
            detected: hw,
            fell_back,
            capped_workers,
        })
    }

    /// Resolves `HardwareProfile::Auto` using host hardware detection.
    ///
    /// Returns `None` when `self.profile` is already a concrete profile.
    pub fn resolve_auto_profile(&mut self) -> Option<AutoProfileResolution> {
        if self.profile != HardwareProfile::Auto {
            return None;
        }
        self.resolve_auto_profile_with(detect_hardware())
    }

    /// Returns the effective worker thread count (explicit override or profile preset).
    #[must_use]
    pub const fn effective_worker_threads(&self) -> usize {
        match self.server.worker_threads {
            Some(n) => n,
            None => self.profile.worker_threads(),
        }
    }

    /// Returns the effective SQLite page cache size in KiB.
    #[must_use]
    pub const fn effective_sqlite_cache_kb(&self) -> usize {
        match self.storage.sqlite_cache_kb {
            Some(kb) => kb,
            None => self.profile.sqlite_cache_kb(),
        }
    }

    /// Returns the effective Zstd block LRU cache size in MiB.
    #[must_use]
    pub const fn effective_block_lru_mb(&self) -> usize {
        match self.storage.block_lru_mb {
            Some(mb) => mb,
            None => self.profile.block_lru_mb(),
        }
    }

    /// Returns the effective maximum number of open `.perg` packs.
    #[must_use]
    pub const fn effective_max_open_packs(&self) -> usize {
        match self.storage.max_open_packs {
            Some(n) => n,
            None => self.profile.max_open_packs(),
        }
    }

    /// Returns the effective Keeper AI tier.
    ///
    /// When `keeper.tier` is unset and `keeper.enabled` is `true` on a `Tier0`-default
    /// profile (`pi-zero`, `pi3`), promotes to [`KeeperTier::Tier1`] so Keeper is not
    /// silently disabled.
    #[must_use]
    pub const fn effective_keeper_tier(&self) -> KeeperTier {
        match self.keeper.tier {
            Some(tier) => tier,
            None => {
                let default_tier = self.profile.default_keeper_tier();
                if self.keeper.enabled && matches!(default_tier, KeeperTier::Tier0) {
                    KeeperTier::Tier1
                } else {
                    default_tier
                }
            }
        }
    }

    /// Validates configuration invariants after all overrides have been applied.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.server.bind.trim().is_empty() {
            return Err(ConfigError::Validation(
                "server.bind must not be empty".to_owned(),
            ));
        }
        if self.server.port == 0 {
            return Err(ConfigError::Validation(
                "server.port must be between 1 and 65535".to_owned(),
            ));
        }
        if self.server.worker_threads == Some(0) {
            return Err(ConfigError::Validation(
                "server.worker_threads must be greater than 0".to_owned(),
            ));
        }
        if self
            .server
            .admin_token
            .as_deref()
            .is_some_and(|t| t.trim().is_empty())
        {
            return Err(ConfigError::Validation(
                "server.admin_token must not be empty or whitespace-only".to_owned(),
            ));
        }
        if self.storage.sqlite_cache_kb == Some(0) {
            return Err(ConfigError::Validation(
                "storage.sqlite_cache_kb must be greater than 0".to_owned(),
            ));
        }
        if self.storage.max_open_packs == Some(0) {
            return Err(ConfigError::Validation(
                "storage.max_open_packs must be greater than 0".to_owned(),
            ));
        }
        if self.keeper.enabled {
            if self.keeper.tier == Some(KeeperTier::Tier0) {
                return Err(ConfigError::Validation(
                    "keeper.tier cannot be 'tier0' when keeper.enabled is true".to_owned(),
                ));
            }
            match self.keeper.endpoint.as_deref() {
                Some(ep) if is_valid_http_endpoint(ep) => {}
                Some(_) => {
                    return Err(ConfigError::Validation(
                        "keeper.endpoint must start with 'http://' and include a valid host"
                            .to_owned(),
                    ));
                }
                None => {
                    return Err(ConfigError::Validation(
                        "keeper.endpoint must be set when keeper.enabled is true".to_owned(),
                    ));
                }
            }
            if let Some(ep) = self.keeper.embedding_endpoint.as_deref()
                && !is_valid_http_endpoint(ep)
            {
                return Err(ConfigError::Validation(
                    "keeper.embedding_endpoint must start with 'http://' and include a valid host"
                        .to_owned(),
                ));
            }
        }
        if self.keeper.timeout_secs == 0 {
            return Err(ConfigError::Validation(
                "keeper.timeout_secs must be greater than 0".to_owned(),
            ));
        }

        Ok(())
    }

    /// Serializes this configuration to pretty-printed TOML.
    pub fn to_toml_pretty(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Serializes this configuration to pretty-printed TOML with secrets (such as
    /// `server.admin_token`) replaced by `"<redacted>"`.
    pub fn to_toml_redacted(&self) -> Result<String, ConfigError> {
        let mut redacted = self.clone();
        if redacted.server.admin_token.is_some() {
            redacted.server.admin_token = Some("<redacted>".to_owned());
        }
        redacted.to_toml_pretty()
    }
}

fn is_valid_http_endpoint(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("http://") else {
        return false;
    };
    if rest.is_empty()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return false;
        };
        let host = &after_open[..close];
        let port_part = &after_open[close + 1..];
        !host.is_empty()
            && (port_part.is_empty()
                || port_part
                    .strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .is_some_and(|p| p > 0))
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        !host.is_empty() && !host.contains(':') && port_str.parse::<u16>().is_ok_and(|p| p > 0)
    } else {
        true
    }
}

fn parse_env_bool(name: &'static str, raw: &str) -> Result<bool, ConfigError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(ConfigError::InvalidEnvVar {
            name,
            value: raw.to_owned(),
            reason: "expected true/false, 1/0, or yes/no".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn default_config_and_pi3_presets() {
        let cfg = Config::default();
        assert_eq!(cfg.profile, HardwareProfile::Pi3);
        assert_eq!(cfg.server.bind, "0.0.0.0");
        assert_eq!(cfg.server.port, 8080);
        assert_eq!(cfg.server.worker_threads, None);
        assert_eq!(cfg.storage.packs_dir, PathBuf::from("./packs"));
        assert_eq!(cfg.storage.data_dir, PathBuf::from("./data"));
        assert_eq!(cfg.storage.models_dir, PathBuf::from("./models"));
        assert_eq!(cfg.emergency_links.len(), 5);
        assert!(!cfg.keeper.enabled);
        assert_eq!(cfg.keeper.timeout_secs, 60);
        cfg.validate().expect("default config should validate");
    }

    #[test]
    fn hardware_profile_presets_match_spec() {
        let cases = [
            (HardwareProfile::PiZero, 1, 1024, 2, 6, KeeperTier::Tier0),
            (HardwareProfile::Pi3, 2, 2048, 4, 10, KeeperTier::Tier0),
            (HardwareProfile::Pi4, 4, 8192, 16, 24, KeeperTier::Tier2),
            (HardwareProfile::Pi5, 4, 16384, 32, 32, KeeperTier::Tier3),
            (
                HardwareProfile::Desktop,
                8,
                32768,
                64,
                64,
                KeeperTier::Tier3,
            ),
        ];

        for (profile, threads, cache_kb, lru_mb, max_packs, tier) in cases {
            let cfg = Config {
                profile,
                ..Config::default()
            };
            assert_eq!(cfg.effective_worker_threads(), threads);
            assert_eq!(cfg.effective_sqlite_cache_kb(), cache_kb);
            assert_eq!(cfg.effective_block_lru_mb(), lru_mb);
            assert_eq!(cfg.effective_max_open_packs(), max_packs);
            assert_eq!(cfg.effective_keeper_tier(), tier);
        }
    }

    #[test]
    fn hardware_profile_roundtrip_str() {
        for (raw, expected) in [
            ("pi-zero", HardwareProfile::PiZero),
            ("pi3", HardwareProfile::Pi3),
            ("pi4", HardwareProfile::Pi4),
            ("pi5", HardwareProfile::Pi5),
            ("desktop", HardwareProfile::Desktop),
        ] {
            let parsed = HardwareProfile::from_str(raw).expect("valid profile");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.to_string(), raw);
        }
        assert!(HardwareProfile::from_str("pi99").is_err());
    }

    #[test]
    fn toml_partial_and_override_parsing() {
        let toml_str = r#"
profile = "pi4"

[server]
port = 9090
worker_threads = 6

[storage]
packs_dir = "/mnt/usb/packs"
sqlite_cache_kb = 4096
block_lru_mb = 32
max_open_packs = 12

[keeper]
enabled = true
tier = "tier3"
endpoint = "http://127.0.0.1:11434"
model = "qwen2.5:1.5b"
timeout_secs = 90
"#;
        let cfg = Config::from_toml_str(toml_str).expect("parse partial TOML");
        cfg.validate().expect("valid config");

        assert_eq!(cfg.profile, HardwareProfile::Pi4);
        assert_eq!(cfg.server.bind, "0.0.0.0");
        assert_eq!(cfg.server.port, 9090);
        assert_eq!(cfg.effective_worker_threads(), 6);
        assert_eq!(cfg.storage.packs_dir, PathBuf::from("/mnt/usb/packs"));
        assert_eq!(cfg.storage.data_dir, PathBuf::from("./data"));
        assert_eq!(cfg.effective_sqlite_cache_kb(), 4096);
        assert_eq!(cfg.effective_block_lru_mb(), 32);
        assert_eq!(cfg.effective_max_open_packs(), 12);
        assert_eq!(cfg.effective_keeper_tier(), KeeperTier::Tier3);
        assert!(cfg.keeper.enabled);
        assert_eq!(
            cfg.keeper.endpoint.as_deref(),
            Some("http://127.0.0.1:11434")
        );
        assert_eq!(cfg.keeper.model.as_deref(), Some("qwen2.5:1.5b"));
        assert_eq!(cfg.keeper.timeout_secs, 90);
        assert_eq!(cfg.emergency_links.len(), 5);
    }

    #[test]
    fn env_overrides_apply_cleanly() {
        let mut env = HashMap::new();
        env.insert("PERGAMON_PROFILE", "pi5");
        env.insert("PERGAMON_BIND", "127.0.0.1");
        env.insert("PERGAMON_PORT", "8888");
        env.insert("PERGAMON_PACKS_DIR", "/srv/packs");
        env.insert("PERGAMON_DATA_DIR", "/srv/data");
        env.insert("PERGAMON_MODELS_DIR", "/srv/models");
        env.insert("PERGAMON_KEEPER_ENABLED", "true");
        env.insert("PERGAMON_KEEPER_ENDPOINT", "http://localhost:8000");
        env.insert("PERGAMON_KEEPER_MODEL", "llama3.2:1b");

        let mut cfg = Config::default();
        cfg.apply_env_with(|k| env.get(k).map(|s| (*s).to_owned()))
            .expect("env overrides should succeed");
        cfg.validate().expect("overridden config should validate");

        assert_eq!(cfg.profile, HardwareProfile::Pi5);
        assert_eq!(cfg.server.bind, "127.0.0.1");
        assert_eq!(cfg.server.port, 8888);
        assert_eq!(cfg.storage.packs_dir, PathBuf::from("/srv/packs"));
        assert_eq!(cfg.storage.data_dir, PathBuf::from("/srv/data"));
        assert_eq!(cfg.storage.models_dir, PathBuf::from("/srv/models"));
        assert!(cfg.keeper.enabled);
        assert_eq!(
            cfg.keeper.endpoint.as_deref(),
            Some("http://localhost:8000")
        );
        assert_eq!(cfg.keeper.model.as_deref(), Some("llama3.2:1b"));
    }

    #[test]
    fn validation_rejects_invalid_values() {
        let mut cfg = Config::default();
        cfg.server.bind = "   ".to_owned();
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.server.port = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.server.worker_threads = Some(0);
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.storage.sqlite_cache_kb = Some(0);
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.storage.max_open_packs = Some(0);
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.keeper.enabled = true;
        cfg.keeper.endpoint = None;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.keeper.enabled = true;
        cfg.keeper.endpoint = Some("  ".to_owned());
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.keeper.timeout_secs = 0;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn to_toml_pretty_roundtrips() {
        let cfg = Config {
            profile: HardwareProfile::Desktop,
            ..Config::default()
        };
        let rendered = cfg.to_toml_pretty().expect("serialize TOML");
        let reparsed = Config::from_toml_str(&rendered).expect("reparse TOML");
        assert_eq!(cfg, reparsed);
    }

    #[test]
    fn example_toml_parses_and_validates() {
        let example = include_str!("../../../pergamon.example.toml");
        let cfg = Config::from_toml_str(example).expect("parse pergamon.example.toml");
        cfg.validate()
            .expect("pergamon.example.toml should validate");
    }

    #[test]
    fn admin_token_redacted_in_debug_and_toml() {
        let mut cfg = Config::default();
        cfg.server.admin_token = Some("super-secret-token-42".to_owned());
        cfg.validate().expect("non-empty token should validate");

        let dbg = format!("{:?}", cfg.server);
        assert!(
            !dbg.contains("super-secret-token-42"),
            "Debug must not leak admin_token: {dbg}"
        );
        assert!(dbg.contains("[REDACTED]"));

        let toml_redacted = cfg.to_toml_redacted().expect("to_toml_redacted");
        assert!(!toml_redacted.contains("super-secret-token-42"));
        assert!(toml_redacted.contains("admin_token = \"<redacted>\""));

        let mut no_token = Config::default();
        let no_token_toml = no_token.to_toml_redacted().expect("to_toml_redacted");
        assert!(!no_token_toml.contains("admin_token"));

        no_token.server.admin_token = Some("   \t ".to_owned());
        assert!(no_token.validate().is_err());
    }

    #[test]
    fn keeper_tier_promotion_env_overrides_and_endpoint_validation() {
        // When keeper is enabled on pi3/pi-zero without explicit tier, promote Tier0 -> Tier1.
        let mut cfg = Config {
            profile: HardwareProfile::Pi3,
            ..Config::default()
        };
        assert_eq!(cfg.effective_keeper_tier(), KeeperTier::Tier0);
        cfg.keeper.enabled = true;
        cfg.keeper.endpoint = Some("http://127.0.0.1:11434".to_owned());
        assert_eq!(cfg.effective_keeper_tier(), KeeperTier::Tier1);
        cfg.validate().expect("promoted keeper config validates");

        // Explicit tier0 while enabled must fail validation.
        cfg.keeper.tier = Some(KeeperTier::Tier0);
        assert!(cfg.validate().is_err());

        // Non-http endpoints or missing hosts must fail validation.
        cfg.keeper.tier = Some(KeeperTier::Tier2);
        for bad_ep in [
            "https://127.0.0.1:11434",
            "http://",
            "http:///v1",
            "http://:11434",
            "127.0.0.1:11434",
            "http://127.0.0.1:0",
        ] {
            cfg.keeper.endpoint = Some(bad_ep.to_owned());
            assert!(cfg.validate().is_err(), "endpoint '{bad_ep}' must fail");
        }

        cfg.keeper.endpoint = Some("http://127.0.0.1:11434".to_owned());
        cfg.keeper.embedding_endpoint = Some("https://embed.local".to_owned());
        assert!(cfg.validate().is_err());
        cfg.keeper.embedding_endpoint = Some("http://127.0.0.1:11435".to_owned());
        cfg.validate().expect("valid embedding endpoint");

        // Env overrides for admin token, keeper tier, and embedding settings.
        let mut env = HashMap::new();
        env.insert("PERGAMON_ADMIN_TOKEN", "  tok-123  ");
        env.insert("PERGAMON_KEEPER_TIER", "tier4");
        env.insert("PERGAMON_KEEPER_EMBEDDING_ENDPOINT", "http://[::1]:11435");
        env.insert("PERGAMON_KEEPER_EMBEDDING_MODEL", "nomic-embed-text");
        let mut env_cfg = Config::default();
        env_cfg.keeper.enabled = true;
        env_cfg.keeper.endpoint = Some("http://127.0.0.1:11434".to_owned());
        env_cfg
            .apply_env_with(|k| env.get(k).map(|s| (*s).to_owned()))
            .expect("apply env");
        env_cfg.validate().expect("validate env cfg");
        assert_eq!(env_cfg.server.admin_token.as_deref(), Some("tok-123"));
        assert_eq!(env_cfg.effective_keeper_tier(), KeeperTier::Tier4);
        assert_eq!(
            env_cfg.keeper.embedding_endpoint.as_deref(),
            Some("http://[::1]:11435")
        );
        assert_eq!(
            env_cfg.keeper.embedding_model.as_deref(),
            Some("nomic-embed-text")
        );

        // KeeperTier FromStr round-trip & rejection.
        for (raw, expected) in [
            ("tier0", KeeperTier::Tier0),
            ("tier1", KeeperTier::Tier1),
            ("tier2", KeeperTier::Tier2),
            ("tier3", KeeperTier::Tier3),
            ("tier4", KeeperTier::Tier4),
        ] {
            assert_eq!(KeeperTier::from_str(raw).expect("parse tier"), expected);
        }
        assert!(KeeperTier::from_str("tier9").is_err());
    }

    #[test]
    fn hardware_profile_auto_roundtrip_default_and_memory_limits() {
        assert_eq!(HardwareProfile::default(), HardwareProfile::Pi3);

        let parsed = HardwareProfile::from_str("auto").expect("parse auto");
        assert_eq!(parsed, HardwareProfile::Auto);
        assert_eq!(parsed.to_string(), "auto");

        // Safe fallback presets on Auto before resolution match Pi3
        assert_eq!(HardwareProfile::Auto.worker_threads(), 2);
        assert_eq!(HardwareProfile::Auto.sqlite_cache_kb(), 2048);
        assert_eq!(HardwareProfile::Auto.block_lru_mb(), 4);
        assert_eq!(HardwareProfile::Auto.max_open_packs(), 10);
        assert_eq!(
            HardwareProfile::Auto.default_keeper_tier(),
            KeeperTier::Tier0
        );

        assert_eq!(HardwareProfile::PiZero.memory_limits(), ("96M", "128M"));
        assert_eq!(HardwareProfile::Pi3.memory_limits(), ("96M", "128M"));
        assert_eq!(HardwareProfile::Auto.memory_limits(), ("96M", "128M"));
        assert_eq!(HardwareProfile::Pi4.memory_limits(), ("192M", "256M"));
        assert_eq!(HardwareProfile::Pi5.memory_limits(), ("384M", "512M"));
        assert_eq!(HardwareProfile::Desktop.memory_limits(), ("384M", "512M"));
    }

    #[test]
    fn from_mem_mib_thresholds_and_meminfo_parser() {
        let cases = [
            (0, HardwareProfile::PiZero),
            (767, HardwareProfile::PiZero),
            (768, HardwareProfile::Pi3),
            (2047, HardwareProfile::Pi3),
            (2048, HardwareProfile::Pi4),
            (6143, HardwareProfile::Pi4),
            (6144, HardwareProfile::Pi5),
            (12287, HardwareProfile::Pi5),
            (12288, HardwareProfile::Desktop),
            (16384, HardwareProfile::Desktop),
        ];
        for (mem_mib, expected) in cases {
            assert_eq!(
                HardwareProfile::from_mem_mib(mem_mib),
                expected,
                "mem_mib={mem_mib}"
            );
        }

        let sample = "MemTotal:       16384000 kB\nMemFree:         1000000 kB\n";
        assert_eq!(parse_meminfo_total_mib(sample), Some(16000));
        assert_eq!(parse_meminfo_total_mib("MemFree: 1024 kB\n"), None);
        assert_eq!(parse_meminfo_total_mib("MemTotal: bad kB\n"), None);
    }

    #[test]
    fn resolve_auto_profile_cpu_cap_and_fallback() {
        // 16 GiB RAM + 2 CPUs -> Desktop profile capped to 2 worker threads
        let mut cfg = Config {
            profile: HardwareProfile::Auto,
            ..Config::default()
        };
        let hw = DetectedHardware {
            mem_total_mib: 16384,
            cpu_count: 2,
        };
        let res = cfg
            .resolve_auto_profile_with(Some(hw))
            .expect("auto profile should resolve");
        assert_eq!(res.resolved_profile, HardwareProfile::Desktop);
        assert_eq!(res.detected, Some(hw));
        assert!(!res.fell_back);
        assert_eq!(res.capped_workers, Some(2));
        assert_eq!(cfg.profile, HardwareProfile::Desktop);
        assert_eq!(cfg.effective_worker_threads(), 2);

        // Fallback to Pi3 when hardware detection returns None
        let mut fallback_cfg = Config {
            profile: HardwareProfile::Auto,
            ..Config::default()
        };
        let fb = fallback_cfg
            .resolve_auto_profile_with(None)
            .expect("auto profile should fall back");
        assert_eq!(fb.resolved_profile, HardwareProfile::Pi3);
        assert_eq!(fb.detected, None);
        assert!(fb.fell_back);
        assert_eq!(fb.capped_workers, None);
        assert_eq!(fallback_cfg.profile, HardwareProfile::Pi3);
        assert_eq!(fallback_cfg.effective_worker_threads(), 2);

        // Concrete profile returns None and does not overwrite profile
        let mut concrete_cfg = Config {
            profile: HardwareProfile::Pi4,
            ..Config::default()
        };
        assert!(concrete_cfg.resolve_auto_profile_with(Some(hw)).is_none());
        assert_eq!(concrete_cfg.profile, HardwareProfile::Pi4);
    }
}
