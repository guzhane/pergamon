//! Pergamon CLI entrypoint.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use pergamon_build::builder::{BuildOptions, BuildStats};
use pergamon_build::distill::distill_html;
use pergamon_build::folder::build_folder_pack;
use pergamon_build::gutenberg::build_gutenberg_pack;
use pergamon_build::manuals::build_manuals_pack;
use pergamon_build::maps::build_maps_pack;
use pergamon_build::stackexchange::build_stackexchange_pack;
use pergamon_build::video::build_video_pack;
use pergamon_build::wikipedia::build_wikipedia_pack;
use pergamon_build::zim::{ZimBuildOptions, build_zim_packs_sharded};
use pergamon_core::config::{
    AutoProfileResolution, Config, HardwareProfile, KeeperTier, detect_hardware,
};
use pergamon_core::library::LibraryDb;
use pergamon_core::library::sync::{ExportOptions, default_source_node, peek_delta_blake3_hex};
use pergamon_core::models::{
    DetectedModel, EffectiveKeeperPlan, resolve_effective_keeper_tier, scan_models_dir,
};
use pergamon_core::pack::cold::{ColdCodec, pack_cold, unpack_cold};
use pergamon_core::pack::reader::PackReader;
use pergamon_core::pack::repack::{RepackOptions, repack_pack};
use pergamon_core::pack::schema as pack_schema;
use pergamon_core::pack::types::{
    BlockCodec, CompressionProfile, ContentFormat, DocumentRecord, FtsDetail, IndexMode, MediaTier,
    PackMetaInput, pack_stem_path,
};
use pergamon_core::pack::verify::verify_pack;
use pergamon_core::pack::writer::SolidBlockConfig;
use pergamon_core::pack::zdb::{
    DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT, DEFAULT_ZDB_CHUNK_SIZE, DEFAULT_ZDB_LEVEL, is_zdb_file,
    optimize_pack_in_place, pack_zdb, unpack_zdb,
};
use pergamon_core::publish::{
    DEFAULT_PIECE_LENGTH, PublishOptions, generate_signing_keypair, publish_directory,
    signing_key_from_hex,
};
use pergamon_core::vec_sidecar::{MAX_DIM, MIN_DIM, VecSidecarReader, VecSidecarWriter};
use pergamon_server::keeper::client::KeeperClient;
use tracing_subscriber::EnvFilter;

const DEFAULT_VEC_CHUNK_WORDS: usize = 180;
const DEFAULT_VEC_BATCH_SIZE: usize = 16;
const VEC_DOC_PAGE_SIZE: i64 = 256;
const MAX_VEC_TOKEN_CHARS: usize = 128;
const MAX_VEC_CHUNK_CHARS: usize = 4096;

#[derive(Parser, Debug)]
#[command(
    name = "pergamon",
    version,
    about = "Offline-first survival & reference library server"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start the Pergamon HTTP server.
    Serve(ServeArgs),
    /// Inspect and validate resolved configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Verify a .perg pack's integrity and signature (Section 1).
    Verify {
        /// Path to the .perg pack file.
        path: PathBuf,
    },
    /// Build a .perg pack from source content (Section 2).
    Build {
        #[command(subcommand)]
        source: BuildSource,
    },
    /// Build a quantized .perg-vec embedding sidecar for a .perg pack (Tier 3/4 hybrid search).
    BuildVec(BuildVecArgs),
    /// Export or import offline sneakernet .perg-delta sync bundles.
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },
    /// Publish a signed catalog.toml, .torrent files, and LICENSE-ATTRIBUTION.txt for a pack directory.
    Publish(PublishArgs),
    /// Compress a .perg pack into an ultra-compressed .perg.cold transfer container.
    PackCold(PackColdArgs),
    /// Decompress and verify a .perg.cold transfer container back into a .perg pack.
    UnpackCold(UnpackColdArgs),
    /// Re-compress an existing .perg or .perg.zdb pack with a new profile, FTS5 detail, or container format.
    Repack(RepackArgs),
    /// Wrap a .perg pack into a random-access Zstd-paged .perg.zdb container.
    PackZdb(PackZdbArgs),
    /// Losslessly unpack and verify a .perg.zdb container back into a standard .perg pack.
    UnpackZdb(UnpackZdbArgs),
    /// Export any .perg pack (auto-optimized or plain SQLite) to a standard SQLite database file.
    ExportSqlite(ExportSqliteArgs),
    /// Compute the effective Keeper AI tier and model plan for host hardware and local models.
    KeeperPlan(KeeperPlanArgs),
}

#[derive(Args, Debug, Clone)]
#[group(required = true, multiple = false)]
struct PublishKeyArgs {
    /// 64-character hex-encoded Ed25519 signing key.
    #[arg(long, value_name = "HEX")]
    signing_key_hex: Option<String>,

    /// Path to a file containing the 64-character hex-encoded Ed25519 signing key.
    #[arg(long, value_name = "PATH")]
    signing_key_file: Option<PathBuf>,

    /// Generate a fresh Ed25519 signing keypair and print it.
    #[arg(long)]
    generate_key: bool,
}

#[derive(Args, Debug, Clone)]
struct PublishArgs {
    /// Directory containing .perg, .perg-map, and .gguf artifacts to publish.
    #[arg(long, value_name = "DIR")]
    packs: PathBuf,

    /// Output directory for catalog.toml, .torrent files, and LICENSE-ATTRIBUTION.txt.
    #[arg(long, value_name = "DIR")]
    output: PathBuf,

    #[command(flatten)]
    key: PublishKeyArgs,

    /// Base HTTP/HTTPS WebSeed URL(s) where artifacts are hosted (repeatable).
    #[arg(long = "webseed", value_name = "URL")]
    webseeds: Vec<String>,

    /// BitTorrent announce tracker URL(s) (repeatable).
    #[arg(long = "tracker", value_name = "URL")]
    trackers: Vec<String>,

    /// BitTorrent piece length in bytes (16 KiB..=16 MiB, power of two).
    #[arg(long, default_value_t = DEFAULT_PIECE_LENGTH, value_name = "BYTES")]
    piece_length: u32,
}

#[derive(Args, Debug, Clone)]
struct PackColdArgs {
    /// Input .perg pack file path.
    #[arg(long, value_name = "PACK.perg")]
    input: PathBuf,

    /// Output .perg.cold transfer file path.
    #[arg(long, value_name = "OUT.perg.cold")]
    output: PathBuf,
}

#[derive(Args, Debug, Clone)]
struct UnpackColdArgs {
    /// Input .perg.cold transfer file path.
    #[arg(long, value_name = "IN.perg.cold")]
    input: PathBuf,

    /// Output .perg pack file path.
    #[arg(long, value_name = "OUT.perg")]
    output: PathBuf,
}

#[derive(Args, Debug, Clone)]
#[group(required = true, multiple = false)]
struct RepackTargetArgs {
    /// Output .perg or .perg.zdb pack file path.
    #[arg(long, value_name = "PATH")]
    output: Option<PathBuf>,

    /// Overwrite the input pack file in place via atomic rename.
    #[arg(long)]
    in_place: bool,
}

#[derive(Args, Debug, Clone)]
struct RepackArgs {
    /// Input .perg or .perg.zdb pack file path.
    #[arg(long, value_name = "PATH")]
    input: PathBuf,

    #[command(flatten)]
    target: RepackTargetArgs,

    /// Target compression profile preset (fast, compact, archive).
    #[arg(
        long,
        default_value_t = CompressionProfile::Fast,
        value_name = "PROFILE"
    )]
    profile: CompressionProfile,

    /// Override FTS5 detail storage mode (full, column, none).
    #[arg(long, value_name = "DETAIL")]
    fts_detail: Option<FtsDetail>,

    /// FTS5 body indexing mode (full, keywords, metadata).
    #[arg(long, default_value = "full", value_name = "MODE")]
    index_mode: IndexMode,

    /// Force wrapping the repacked output in a random-access ZDB container.
    #[arg(long, conflicts_with = "no_zdb")]
    zdb: bool,

    /// Disable automatic ZDB optimization (always emit a plain SQLite .perg pack).
    #[arg(long, conflicts_with = "zdb")]
    no_zdb: bool,

    /// Zstd compression level for .perg.zdb chunks (1..=22).
    #[arg(
        long,
        default_value_t = DEFAULT_ZDB_LEVEL,
        value_parser = clap::value_parser!(i32).range(1..=22),
        value_name = "LEVEL"
    )]
    zdb_level: i32,

    /// Uncompressed chunk size in bytes for .perg.zdb containers (power of two in 4096..=1048576).
    #[arg(long, default_value_t = DEFAULT_ZDB_CHUNK_SIZE, value_name = "BYTES")]
    zdb_chunk_size: u32,
}

#[derive(Args, Debug, Clone)]
struct PackZdbArgs {
    /// Input .perg pack file path.
    #[arg(long, value_name = "PACK.perg")]
    input: PathBuf,

    /// Output .perg.zdb random-access compressed container path.
    #[arg(long, value_name = "OUT.perg.zdb")]
    output: PathBuf,

    /// Zstd compression level (1..=22).
    #[arg(
        long,
        default_value_t = DEFAULT_ZDB_LEVEL,
        value_parser = clap::value_parser!(i32).range(1..=22),
        value_name = "LEVEL"
    )]
    level: i32,

    /// Uncompressed chunk size in bytes (power of two in 4096..=1048576).
    #[arg(long, default_value_t = DEFAULT_ZDB_CHUNK_SIZE, value_name = "BYTES")]
    chunk_size: u32,
}

#[derive(Args, Debug, Clone)]
struct UnpackZdbArgs {
    /// Input .perg.zdb container file path.
    #[arg(long, value_name = "IN.perg.zdb")]
    input: PathBuf,

    /// Output .perg pack file path.
    #[arg(long, value_name = "OUT.perg")]
    output: PathBuf,
}

#[derive(Args, Debug, Clone)]
struct ExportSqliteArgs {
    /// Input .perg (or .perg.zdb) pack file path.
    #[arg(long, value_name = "PACK.perg")]
    input: PathBuf,

    /// Output standard SQLite database file path.
    #[arg(long, value_name = "OUT.sqlite")]
    output: PathBuf,
}

#[derive(Args, Debug, Clone)]
struct BuildVecArgs {
    /// Input .perg pack file path.
    #[arg(long, value_name = "PACK.perg")]
    pack: PathBuf,

    /// Output .perg-vec sidecar file path (defaults to replacing .perg with .perg-vec).
    #[arg(long, value_name = "PACK.perg-vec")]
    output: Option<PathBuf>,

    /// OpenAI-compatible HTTP embeddings endpoint (e.g. http://127.0.0.1:11434).
    #[arg(long, value_name = "HTTP_URL")]
    endpoint: String,

    /// Embedding model identifier sent to /v1/embeddings and recorded in the sidecar header.
    #[arg(long, value_name = "MODEL")]
    model: String,

    /// Maximum number of words per chunk.
    #[arg(long, default_value_t = DEFAULT_VEC_CHUNK_WORDS, value_name = "WORDS")]
    chunk_words: usize,

    /// Number of text chunks sent per /v1/embeddings batch request.
    #[arg(long, default_value_t = DEFAULT_VEC_BATCH_SIZE, value_name = "N")]
    batch_size: usize,
}

#[derive(Subcommand, Debug)]
enum SyncAction {
    /// Export local wiki articles, public annotations, and public uploads to a .perg-delta file.
    Export(SyncExportArgs),
    /// Verify and merge a .perg-delta bundle into the local library database.
    Import(SyncImportArgs),
}

#[derive(Args, Debug, Clone)]
struct SyncExportArgs {
    /// Directory containing library.db and uploads/.
    #[arg(long, value_name = "DIR")]
    data: PathBuf,

    /// Output .perg-delta bundle file path.
    #[arg(long, value_name = "FILE")]
    output: PathBuf,

    /// Optional ISO-8601 UTC timestamp lower bound (export only records updated since this time).
    #[arg(long, value_name = "ISO8601")]
    since: Option<String>,

    /// Exclude public uploaded files from the exported bundle.
    #[arg(long)]
    no_uploads: bool,
}

#[derive(Args, Debug, Clone)]
struct SyncImportArgs {
    /// Directory containing library.db and uploads/.
    #[arg(long, value_name = "DIR")]
    data: PathBuf,

    /// Input .perg-delta bundle file path.
    #[arg(long, value_name = "FILE")]
    input: PathBuf,
}

#[derive(Subcommand, Debug)]
enum BuildSource {
    /// Build a pack from a directory of Markdown, HTML, text, PDF, and media files.
    Folder(BuildCommonArgs),
    /// Build a pack from Project Gutenberg / Standard Ebooks EPUB or HTML files.
    Gutenberg(BuildCommonArgs),
    /// Build a pack from a Wikimedia XML dump.
    Wikipedia(BuildCommonArgs),
    /// Build a pack from Survivor Library / CD3WD manuals (PDFs, HTML, Markdown, diagrams).
    Manuals(BuildCommonArgs),
    /// Build a Q&A pack from a Stack Exchange XML dump (Posts.xml and optional Comments.xml).
    Stackexchange(BuildCommonArgs),
    /// Build a curated video pack with WebVTT transcripts and companion media files.
    Video(BuildCommonArgs),
    /// Build an offline gazetteer pack and validated PMTiles v3 companion map.
    Maps(BuildCommonArgs),
    /// Build one or more .perg packs from a Kiwix OpenZIM (.zim) archive with media discipline.
    Zim(BuildZimArgs),
}

#[derive(Args, Debug, Clone)]
struct BuildZimArgs {
    #[command(flatten)]
    common: BuildCommonArgs,

    /// Split large ZIM archives into bounded .perg shard volumes of at most N documents each.
    #[arg(long, value_name = "N")]
    shard_docs: Option<usize>,

    /// When sharded, skip any shard .perg file that already exists and passes BLAKE3 verification.
    #[arg(long)]
    resume: bool,
}

#[derive(Args, Debug, Clone)]
struct BuildCommonArgs {
    /// Input directory or dump file path.
    #[arg(long, value_name = "PATH")]
    input: PathBuf,

    /// Output .perg pack file path.
    #[arg(long, value_name = "PATH")]
    output: PathBuf,

    /// Unique pack identifier.
    #[arg(long, value_name = "ID")]
    pack_id: String,

    /// Human-readable pack title.
    #[arg(long, value_name = "TITLE")]
    title: String,

    /// Short pack description.
    #[arg(long, default_value = "", value_name = "TEXT")]
    description: String,

    /// Upstream source URL.
    #[arg(long, default_value = "", value_name = "URL")]
    source_url: String,

    /// Content license identifier.
    #[arg(long, default_value = "CC-BY-SA-4.0", value_name = "LICENSE")]
    license: String,

    /// Primary ISO 639-1 language code.
    #[arg(long, default_value = "en", value_name = "LANG")]
    language: String,

    /// Media fidelity tier (text, diagrams, standard, full).
    #[arg(long, default_value_t = MediaTier::Diagrams, value_name = "TIER")]
    media_tier: MediaTier,

    /// Compression profile preset (fast, compact, archive).
    #[arg(
        long,
        default_value_t = CompressionProfile::Fast,
        value_name = "PROFILE"
    )]
    compression_profile: CompressionProfile,

    /// Override FTS5 detail storage mode (full, column, none).
    #[arg(long, value_name = "DETAIL")]
    fts_detail: Option<FtsDetail>,

    /// FTS5 body indexing mode (full, keywords, metadata).
    #[arg(long, default_value = "full", value_name = "MODE")]
    index_mode: IndexMode,

    /// Force wrapping the built .perg pack into a random-access .perg.zdb container.
    #[arg(long, conflicts_with = "no_zdb")]
    zdb: bool,

    /// Disable automatic ZDB optimization (always emit a plain SQLite .perg pack).
    #[arg(long, conflicts_with = "zdb")]
    no_zdb: bool,

    /// Override solid-block compression level (Zstd 1..=22 or LZMA2 0..=9).
    #[arg(long, value_name = "LEVEL")]
    level: Option<i32>,

    /// Disable Zstd dictionary training.
    #[arg(long)]
    no_dict: bool,

    /// Default taxonomy tag(s) applied to documents (repeatable).
    #[arg(long, value_name = "SLUG")]
    taxonomy: Vec<String>,

    /// Maximum number of documents to pack.
    #[arg(long, value_name = "N")]
    max_documents: Option<usize>,
}

#[derive(Args, Debug, Clone)]
struct ConfigOverrideArgs {
    /// Path to a TOML configuration file.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Hardware profile preset (auto, pi-zero, pi3, pi4, pi5, desktop).
    #[arg(long, value_name = "PROFILE")]
    profile: Option<HardwareProfile>,

    /// Directory containing .perg pack files.
    #[arg(long, value_name = "DIR")]
    packs: Option<PathBuf>,

    /// Directory for mutable runtime data (SQLite WAL, bookmarks, logs).
    #[arg(long, value_name = "DIR")]
    data: Option<PathBuf>,

    /// IP address to bind the HTTP server to.
    #[arg(long, value_name = "ADDR")]
    bind: Option<String>,

    /// TCP port to listen on.
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
}

#[derive(Args, Debug)]
struct ServeArgs {
    #[command(flatten)]
    overrides: ConfigOverrideArgs,

    /// Print the resolved configuration and exit without starting the server.
    #[arg(long)]
    print_config: bool,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum ConfigShowFormat {
    #[default]
    Toml,
    Env,
}

#[derive(Args, Debug, Clone)]
struct ConfigShowArgs {
    #[command(flatten)]
    overrides: ConfigOverrideArgs,

    /// Output format (toml or env).
    #[arg(
        long,
        value_enum,
        default_value_t = ConfigShowFormat::Toml,
        value_name = "FORMAT"
    )]
    format: ConfigShowFormat,
}

#[derive(Subcommand, Debug)]
enum ConfigAction {
    /// Print the resolved configuration as TOML or shell environment variables.
    Show(ConfigShowArgs),
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum KeeperPlanFormat {
    #[default]
    Text,
    Env,
    Json,
}

#[derive(Args, Debug, Clone)]
struct KeeperPlanArgs {
    /// Directory containing local .gguf models and optional .toml manifests.
    #[arg(long, default_value = "./models", value_name = "DIR")]
    models: PathBuf,

    /// Hardware profile preset (auto, pi-zero, pi3, pi4, pi5, desktop).
    #[arg(long, default_value_t = HardwareProfile::Auto, value_name = "PROFILE")]
    profile: HardwareProfile,

    /// Override detected total system RAM in MiB (for testing or scripts).
    #[arg(long, value_name = "N")]
    mem_mib: Option<u64>,

    /// Output format (text, env, or json).
    #[arg(
        long,
        value_enum,
        default_value_t = KeeperPlanFormat::Text,
        value_name = "FORMAT"
    )]
    format: KeeperPlanFormat,
}

impl ConfigOverrideArgs {
    fn load_and_validate(&self) -> Result<Config, Box<dyn std::error::Error>> {
        let mut cfg = Config::load(self.config.as_deref())?;
        if let Some(profile) = self.profile {
            cfg.profile = profile;
        }
        if let Some(packs) = &self.packs {
            cfg.storage.packs_dir = packs.clone();
        }
        if let Some(data) = &self.data {
            cfg.storage.data_dir = data.clone();
        }
        if let Some(bind) = &self.bind {
            cfg.server.bind = bind.clone();
        }
        if let Some(port) = self.port {
            cfg.server.port = port;
        }
        cfg.validate()?;
        Ok(cfg)
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn format_resolved_config(cfg: &Config) -> Result<String, Box<dyn std::error::Error>> {
    let (memory_high, memory_max) = cfg.profile.memory_limits();
    let header = format!(
        "# resolved_profile = {}\n# memory_high = {memory_high}\n# memory_max = {memory_max}\n# effective_worker_threads = {}\n# Effective hardware profile: {}\n# Effective worker_threads={}, sqlite_cache_kb={}, block_lru_mb={}, max_open_packs={}, keeper_tier={}\n",
        cfg.profile,
        cfg.effective_worker_threads(),
        cfg.profile,
        cfg.effective_worker_threads(),
        cfg.effective_sqlite_cache_kb(),
        cfg.effective_block_lru_mb(),
        cfg.effective_max_open_packs(),
        cfg.effective_keeper_tier(),
    );
    let body = cfg.to_toml_redacted()?;
    Ok(format!("{header}{body}"))
}

fn format_resolved_config_env(cfg: &Config) -> String {
    let (memory_high, memory_max) = cfg.profile.memory_limits();
    format!(
        "PERGAMON_PROFILE={}\nPERGAMON_MEMORY_HIGH={memory_high}\nPERGAMON_MEMORY_MAX={memory_max}\nPERGAMON_WORKER_THREADS={}\n",
        cfg.profile,
        cfg.effective_worker_threads(),
    )
}

fn format_config_output(
    cfg: &Config,
    format: ConfigShowFormat,
) -> Result<String, Box<dyn std::error::Error>> {
    match format {
        ConfigShowFormat::Toml => format_resolved_config(cfg),
        ConfigShowFormat::Env => Ok(format_resolved_config_env(cfg)),
    }
}

fn log_auto_profile_resolution(res: &AutoProfileResolution, effective_worker_threads: usize) {
    if res.fell_back {
        tracing::warn!(
            resolved_profile = %res.resolved_profile,
            effective_worker_threads,
            "hardware detection failed; fell back to pi3 profile"
        );
    } else {
        let (mem_total_mib, cpu_count) = res
            .detected
            .map(|h| (h.mem_total_mib, h.cpu_count))
            .unwrap_or((0, 0));
        tracing::info!(
            resolved_profile = %res.resolved_profile,
            mem_total_mib,
            cpu_count,
            effective_worker_threads,
            "resolved auto hardware profile"
        );
    }
}

fn json_escape(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_detected_model_json(m: &DetectedModel, indent: &str) -> String {
    let expected_blake3 = match &m.expected_blake3 {
        Some(h) => json_escape(h),
        None => "null".to_owned(),
    };
    let verified = match m.verified {
        Some(v) => v.to_string(),
        None => "null".to_owned(),
    };
    format!(
        "{{\n{indent}  \"filename\": {},\n{indent}  \"path\": {},\n{indent}  \"name\": {},\n{indent}  \"size_bytes\": {},\n{indent}  \"gguf_version\": {},\n{indent}  \"tensor_count\": {},\n{indent}  \"tier\": {},\n{indent}  \"role\": {},\n{indent}  \"estimated_ram_mb\": {},\n{indent}  \"recommended_flags\": {},\n{indent}  \"expected_blake3\": {expected_blake3},\n{indent}  \"verified\": {verified}\n{indent}}}",
        json_escape(&m.filename),
        json_escape(&m.path.to_string_lossy()),
        json_escape(&m.name),
        m.size_bytes,
        m.gguf_version,
        m.tensor_count,
        json_escape(&m.tier.to_string()),
        json_escape(&m.role.to_string()),
        m.estimated_ram_mb,
        json_escape(&m.recommended_flags),
    )
}

fn format_keeper_plan_json(plan: &EffectiveKeeperPlan) -> String {
    let chat_model = match &plan.chat_model {
        Some(m) => format_detected_model_json(m, "  "),
        None => "null".to_owned(),
    };
    let embed_model = match &plan.embed_model {
        Some(m) => format_detected_model_json(m, "  "),
        None => "null".to_owned(),
    };
    format!(
        "{{\n  \"tier\": {},\n  \"ram_budget_mib\": {},\n  \"chat_model\": {chat_model},\n  \"embed_model\": {embed_model},\n  \"reason\": {}\n}}\n",
        json_escape(&plan.tier.to_string()),
        plan.ram_budget_mib,
        json_escape(&plan.reason),
    )
}

fn compute_keeper_plan(
    args: &KeeperPlanArgs,
) -> Result<(HardwareProfile, EffectiveKeeperPlan), Box<dyn std::error::Error>> {
    let (resolved_profile, mem_mib) = match args.mem_mib {
        Some(mem) => {
            let profile = if args.profile == HardwareProfile::Auto {
                HardwareProfile::from_mem_mib(mem)
            } else {
                args.profile
            };
            (profile, mem)
        }
        None => {
            let hw = detect_hardware();
            let mem = hw.map(|h| h.mem_total_mib).unwrap_or(0);
            let (profile, _fell_back) = args.profile.resolve(hw);
            (profile, mem)
        }
    };
    let models = scan_models_dir(&args.models)?;
    let plan = resolve_effective_keeper_tier(resolved_profile, mem_mib, &models);
    Ok((resolved_profile, plan))
}

fn format_keeper_plan(
    profile: HardwareProfile,
    plan: &EffectiveKeeperPlan,
    format: KeeperPlanFormat,
) -> String {
    match format {
        KeeperPlanFormat::Text => {
            let chat = plan
                .chat_model
                .as_ref()
                .map(|m| m.filename.as_str())
                .unwrap_or("none");
            let embed = plan
                .embed_model
                .as_ref()
                .map(|m| m.filename.as_str())
                .unwrap_or("none");
            format!(
                "Profile: {profile}\nRAM budget: {} MiB\nEffective tier: {}\nChat model: {chat}\nEmbed model: {embed}\nReason: {}\n",
                plan.ram_budget_mib, plan.tier, plan.reason
            )
        }
        KeeperPlanFormat::Env => {
            let chat_model = plan
                .chat_model
                .as_ref()
                .map(|m| m.filename.as_str())
                .unwrap_or("");
            let embed_model = plan
                .embed_model
                .as_ref()
                .map(|m| m.filename.as_str())
                .unwrap_or("");
            let chat_flags = plan
                .chat_model
                .as_ref()
                .map(|m| m.recommended_flags.as_str())
                .unwrap_or("");
            format!(
                "KEEPER_TIER={}\nKEEPER_RAM_BUDGET_MIB={}\nKEEPER_CHAT_MODEL={chat_model}\nKEEPER_EMBED_MODEL={embed_model}\nKEEPER_CHAT_FLAGS={chat_flags}\n",
                plan.tier, plan.ram_budget_mib
            )
        }
        KeeperPlanFormat::Json => format_keeper_plan_json(plan),
    }
}

fn run_keeper_plan(args: KeeperPlanArgs) -> Result<(), Box<dyn std::error::Error>> {
    let (profile, plan) = compute_keeper_plan(&args)?;
    print!("{}", format_keeper_plan(profile, &plan, args.format));
    Ok(())
}

fn print_resolved_config(cfg: &Config) -> Result<(), Box<dyn std::error::Error>> {
    print!("{}", format_resolved_config(cfg)?);
    Ok(())
}

/// Verifies a single `.perg` file, or every top-level `*.perg` file in a directory.
///
/// Prints one status line per pack. Returns `Err` if any pack fails or if the
/// path cannot be scanned (missing, unreadable, or a directory with no packs).
fn verify_path(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let targets = collect_targets(path)?;

    let mut passed = 0usize;
    let mut failed = 0usize;
    for target in &targets {
        if verify_one(target) {
            passed += 1;
        } else {
            failed += 1;
        }
    }

    if failed > 0 {
        let total = passed + failed;
        println!("Verified {total} packs: {passed} passed, {failed} failed");
        return Err(format!("{failed} of {total} pack(s) failed verification").into());
    }

    println!("Verified {} pack(s): all OK", targets.len());
    Ok(())
}

fn is_pack_file_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    (lower.ends_with(".perg") && lower.len() > ".perg".len())
        || (lower.ends_with(".perg.zdb") && lower.len() > ".perg.zdb".len())
}

/// Resolves the list of pack files to verify, sorted by path for deterministic output.
fn collect_targets(path: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    if !path.exists() {
        return Err(format!("no such file or directory: {}", path.display()).into());
    }
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }

    let mut targets = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry_path = entry?.path();
        if entry_path.is_file() && is_pack_file_path(&entry_path) {
            targets.push(entry_path);
        }
    }
    if targets.is_empty() {
        return Err(format!("no .perg files found in {}", path.display()).into());
    }
    targets.sort();
    Ok(targets)
}

/// Verifies one pack, prints its status line, and returns whether it passed.
fn verify_one(path: &Path) -> bool {
    match verify_pack(path) {
        Ok(report) if report.is_ok() => {
            let root: String = report.root_hash.chars().take(16).collect();
            println!(
                "OK  {} (pack_id={}, blocks={}, blobs={}, media={}, root={}...)",
                path.display(),
                report.pack_id,
                report.blocks_checked,
                report.blobs_checked,
                report.media_files_checked,
                root
            );
            true
        }
        Ok(report) => {
            println!(
                "FAIL {} (pack_id={}, {} errors)",
                path.display(),
                report.pack_id,
                report.errors.len()
            );
            for err in &report.errors {
                println!("  - {err}");
            }
            false
        }
        Err(err) => {
            println!("FAIL {} (pack_id=unknown, 1 errors)", path.display());
            println!("  - {err}");
            false
        }
    }
}

fn utc_now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

static BUILD_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

impl BuildCommonArgs {
    fn resolve_solid_block_config(&self) -> Result<SolidBlockConfig, String> {
        let mut config = SolidBlockConfig::from_profile(self.compression_profile);
        if let Some(level) = self.level {
            match config.codec {
                BlockCodec::Zstd if !(1..=22).contains(&level) => {
                    return Err(format!(
                        "invalid --level {level} for {} profile (zstd codec requires 1..=22)",
                        self.compression_profile
                    ));
                }
                BlockCodec::Lzma2 if !(0..=9).contains(&level) => {
                    return Err(format!(
                        "invalid --level {level} for {} profile (lzma2 codec requires 0..=9)",
                        self.compression_profile
                    ));
                }
                _ => {}
            }
            config.compression_level = level;
        }
        if self.no_dict {
            config.train_dict = false;
        }
        if let Some(detail) = self.fts_detail {
            config.fts_detail = detail;
        }
        config.index_mode = self.index_mode;
        Ok(config)
    }
}

fn path_ends_with_zdb(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zdb"))
}

fn append_zdb_extension(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".zdb");
    PathBuf::from(os)
}

fn strip_zdb_extension(path: &Path) -> PathBuf {
    if path_ends_with_zdb(path) {
        path.with_extension("")
    } else {
        path.to_path_buf()
    }
}

fn sibling_temp_path(target: &Path, tag: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = BUILD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(".");
    name.push(
        target
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("pergamon")),
    );
    name.push(format!(".{tag}-{pid}-{seq}.tmp"));
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn sibling_temp_perg_path(target: &Path) -> PathBuf {
    sibling_temp_path(target, "build")
}

struct TempPergGuard(PathBuf);

impl TempPergGuard {
    fn new_sibling(target: &Path) -> Self {
        Self(sibling_temp_perg_path(target))
    }

    fn from_path(path: PathBuf) -> Self {
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPergGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for ext in ["-journal", "-wal", "-shm"] {
            let mut os = self.0.as_os_str().to_os_string();
            os.push(ext);
            let _ = std::fs::remove_file(PathBuf::from(os));
        }
    }
}

fn wrap_built_pack_zdb(
    built_perg: &Path,
    final_zdb: &Path,
    stats: &BuildStats,
) -> Result<(), Box<dyn std::error::Error>> {
    let zdb_report = pack_zdb(
        built_perg,
        final_zdb,
        DEFAULT_ZDB_LEVEL,
        DEFAULT_ZDB_CHUNK_SIZE,
    )?;
    if let Err(err) = std::fs::remove_file(built_perg)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err.into());
    }
    let root: String = stats.meta.root_hash.chars().take(16).collect();
    let zdb_ratio = if zdb_report.zdb_bytes == 0 {
        0.0
    } else {
        zdb_report.raw_bytes as f64 / zdb_report.zdb_bytes as f64
    };
    println!(
        "Built {} (pack_id={}, docs={}, blobs={} stored / {} dropped, skipped={})",
        final_zdb.display(),
        stats.meta.pack_id,
        stats.meta.document_count,
        stats.blobs_stored,
        stats.blobs_dropped,
        stats.skipped_files,
    );
    println!(
        "Size: {} B -> {} B (.perg) -> {} B (.zdb, {:.2}x container, root={root}...)",
        stats.meta.raw_bytes, zdb_report.raw_bytes, zdb_report.zdb_bytes, zdb_ratio,
    );
    Ok(())
}

fn finalize_built_perg(
    path: &Path,
    stats: &BuildStats,
    auto_optimize: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let opt_report = if auto_optimize {
        Some(optimize_pack_in_place(
            path,
            DEFAULT_ZDB_LEVEL,
            DEFAULT_ZDB_CHUNK_SIZE,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        )?)
    } else {
        None
    };

    let root: String = stats.meta.root_hash.chars().take(16).collect();
    println!(
        "Built {} (pack_id={}, docs={}, blobs={} stored / {} dropped, skipped={})",
        path.display(),
        stats.meta.pack_id,
        stats.meta.document_count,
        stats.blobs_stored,
        stats.blobs_dropped,
        stats.skipped_files,
    );
    println!(
        "Size: {} B -> {} B ({:.2}x, root={root}...)",
        stats.meta.raw_bytes,
        stats.meta.compressed_bytes,
        stats.compression_ratio(),
    );

    if let Some(opt) = opt_report
        && opt.applied_zdb
    {
        let ratio = if opt.final_bytes == 0 {
            0.0
        } else {
            opt.raw_bytes as f64 / opt.final_bytes as f64
        };
        let saved_pct = if opt.raw_bytes == 0 {
            0.0
        } else {
            (opt.raw_bytes.saturating_sub(opt.final_bytes)) as f64 / opt.raw_bytes as f64 * 100.0
        };
        println!(
            "Auto-optimized {}: {} B -> {} B ({:.2}x, -{:.1}%)",
            path.display(),
            opt.raw_bytes,
            opt.final_bytes,
            ratio,
            saved_pct,
        );
    }

    Ok(())
}

fn build_pack(source: BuildSource) -> Result<(), Box<dyn std::error::Error>> {
    if let BuildSource::Zim(zim_args) = source {
        let args = zim_args.common;
        if args.no_zdb && path_ends_with_zdb(&args.output) {
            return Err(format!(
                "--no-zdb cannot be used with .zdb output path '{}'",
                args.output.display()
            )
            .into());
        }
        let force_zdb = args.zdb || path_ends_with_zdb(&args.output);
        let auto_optimize = !force_zdb && !args.no_zdb;
        let solid_block = args.resolve_solid_block_config()?;
        let meta = PackMetaInput {
            pack_id: args.pack_id,
            title: args.title,
            description: args.description,
            source_url: args.source_url,
            license: args.license,
            language: args.language,
            media_tier: args.media_tier,
            created_at: utc_now_iso8601(),
        };
        let options = BuildOptions {
            solid_block,
            media_tier: args.media_tier,
            default_taxonomy: args.taxonomy,
            max_documents: args.max_documents,
        }
        .with_index_mode(args.index_mode);
        let zim_opts = ZimBuildOptions {
            shard_docs: zim_args.shard_docs,
            resume: zim_args.resume,
        };
        let temp_guard =
            if force_zdb && path_ends_with_zdb(&args.output) && zim_opts.shard_docs.is_none() {
                Some(TempPergGuard::new_sibling(&args.output))
            } else {
                None
            };
        let build_output = if let Some(guard) = &temp_guard {
            guard.path().to_path_buf()
        } else if force_zdb && path_ends_with_zdb(&args.output) {
            let staging = strip_zdb_extension(&args.output);
            if staging != args.output && staging.exists() {
                return Err(format!(
                    "refusing to overwrite existing intermediate pack '{}'; remove it or choose a different --output",
                    staging.display()
                )
                .into());
            }
            staging
        } else {
            args.output.clone()
        };
        let report = build_zim_packs_sharded(&args.input, &build_output, meta, options, zim_opts)?;
        let shard_guards: Vec<TempPergGuard> = if force_zdb {
            report
                .packs
                .iter()
                .map(|(path, _)| TempPergGuard::from_path(path.clone()))
                .collect()
        } else {
            Vec::new()
        };
        for (path, stats) in &report.packs {
            if force_zdb {
                let final_zdb = if path == &build_output && path_ends_with_zdb(&args.output) {
                    args.output.clone()
                } else {
                    append_zdb_extension(path)
                };
                wrap_built_pack_zdb(path, &final_zdb, stats)?;
            } else {
                finalize_built_perg(path, stats, auto_optimize)?;
            }
        }
        drop(shard_guards);
        drop(temp_guard);
        if report.shards_skipped > 0 {
            println!(
                "Skipped {} already-verified shard(s).",
                report.shards_skipped
            );
        }
        return Ok(());
    }

    enum SourceKind {
        Folder,
        Gutenberg,
        Wikipedia,
        Manuals,
        Stackexchange,
        Video,
        Maps,
    }

    let (kind, args) = match source {
        BuildSource::Folder(args) => (SourceKind::Folder, args),
        BuildSource::Gutenberg(args) => (SourceKind::Gutenberg, args),
        BuildSource::Wikipedia(args) => (SourceKind::Wikipedia, args),
        BuildSource::Manuals(args) => (SourceKind::Manuals, args),
        BuildSource::Stackexchange(args) => (SourceKind::Stackexchange, args),
        BuildSource::Video(args) => (SourceKind::Video, args),
        BuildSource::Maps(args) => (SourceKind::Maps, args),
        BuildSource::Zim(_) => unreachable!("handled above"),
    };

    if args.no_zdb && path_ends_with_zdb(&args.output) {
        return Err(format!(
            "--no-zdb cannot be used with .zdb output path '{}'",
            args.output.display()
        )
        .into());
    }
    let force_zdb = args.zdb || path_ends_with_zdb(&args.output);
    let auto_optimize = !force_zdb && !args.no_zdb;

    let solid_block = args.resolve_solid_block_config()?;
    let meta = PackMetaInput {
        pack_id: args.pack_id,
        title: args.title,
        description: args.description,
        source_url: args.source_url,
        license: args.license,
        language: args.language,
        media_tier: args.media_tier,
        created_at: utc_now_iso8601(),
    };
    let options = BuildOptions {
        solid_block,
        media_tier: args.media_tier,
        default_taxonomy: args.taxonomy,
        max_documents: args.max_documents,
    };

    let temp_guard = if force_zdb && path_ends_with_zdb(&args.output) {
        if matches!(kind, SourceKind::Video | SourceKind::Maps) {
            let mut os = pack_stem_path(&args.output).into_os_string();
            os.push(".perg");
            let staging_perg = PathBuf::from(os);
            if staging_perg != args.output && staging_perg.exists() {
                return Err(format!(
                    "refusing to overwrite existing intermediate pack '{}'; remove it or choose a different --output",
                    staging_perg.display()
                )
                .into());
            }
            Some(TempPergGuard::from_path(staging_perg))
        } else {
            Some(TempPergGuard::new_sibling(&args.output))
        }
    } else {
        None
    };
    let build_output = temp_guard
        .as_ref()
        .map_or(args.output.as_path(), TempPergGuard::path);

    let stats: BuildStats = match kind {
        SourceKind::Folder => build_folder_pack(&args.input, build_output, meta, options)?,
        SourceKind::Gutenberg => build_gutenberg_pack(&args.input, build_output, meta, options)?,
        SourceKind::Wikipedia => build_wikipedia_pack(&args.input, build_output, meta, options)?,
        SourceKind::Manuals => build_manuals_pack(&args.input, build_output, meta, options)?,
        SourceKind::Stackexchange => {
            build_stackexchange_pack(&args.input, build_output, meta, options)?
        }
        SourceKind::Video => build_video_pack(&args.input, build_output, meta, options)?,
        SourceKind::Maps => build_maps_pack(&args.input, build_output, meta, options)?,
    };

    if force_zdb {
        let final_zdb = if path_ends_with_zdb(&args.output) {
            args.output.clone()
        } else {
            append_zdb_extension(&args.output)
        };
        wrap_built_pack_zdb(build_output, &final_zdb, &stats)?;
        drop(temp_guard);
    } else {
        finalize_built_perg(&args.output, &stats, auto_optimize)?;
    }

    Ok(())
}

fn run_sync(action: SyncAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        SyncAction::Export(args) => {
            let db_path = args.data.join("library.db");
            let uploads_dir = args.data.join("uploads");
            let db = LibraryDb::open(&db_path)?;
            let opts = ExportOptions {
                since: args.since,
                include_uploads: !args.no_uploads,
                source_node: default_source_node(),
            };
            let report = db.export_delta(&uploads_dir, &args.output, &opts)?;
            println!(
                "Exported {} (bundle_id={}, articles={}, revisions={}, annotations={}, uploads={}, bytes={})",
                args.output.display(),
                report.bundle_id,
                report.articles_exported,
                report.revisions_exported,
                report.annotations_exported,
                report.uploads_exported,
                report.bytes_written,
            );
            println!("BLAKE3: {}", report.blake3_hex);
        }
        SyncAction::Import(args) => {
            let db_path = args.data.join("library.db");
            let uploads_dir = args.data.join("uploads");
            let db = LibraryDb::open(&db_path)?;
            let report = db.import_delta(&uploads_dir, &args.input)?;
            let mut header = [0u8; pergamon_core::library::sync::PERG_DELTA_HEADER_LEN];
            let digest = std::fs::File::open(&args.input)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header))
                .ok()
                .and_then(|()| peek_delta_blake3_hex(&header).ok())
                .unwrap_or_else(|| "unknown".to_owned());
            println!(
                "Imported {} (bundle_id={}, articles_added={}, articles_updated={}, conflicts={}, revisions_added={}, annotations_added={}, uploads_added={})",
                args.input.display(),
                report.bundle_id,
                report.articles_added,
                report.articles_updated,
                report.conflicts_created,
                report.revisions_added,
                report.annotations_added,
                report.uploads_added,
            );
            println!("BLAKE3: {digest}");
        }
    }
    Ok(())
}

fn run_publish(args: PublishArgs) -> Result<(), Box<dyn std::error::Error>> {
    let (signing_key, generated_keypair) = if let Some(hex) = &args.key.signing_key_hex {
        (signing_key_from_hex(hex.trim())?, None)
    } else if let Some(path) = &args.key.signing_key_file {
        let raw = std::fs::read_to_string(path)?;
        (signing_key_from_hex(raw.trim())?, None)
    } else if args.key.generate_key {
        let kp = generate_signing_keypair();
        let key = signing_key_from_hex(&kp.signing_key_hex)?;
        (key, Some(kp))
    } else {
        return Err(
            "one of --signing-key-hex, --signing-key-file, or --generate-key is required".into(),
        );
    };

    let opts = PublishOptions {
        webseed_bases: args.webseeds,
        trackers: args.trackers,
        piece_length: args.piece_length,
    };

    let report = publish_directory(&args.packs, &args.output, &signing_key, &opts)?;

    println!(
        "Published {} entry/entries and {} torrent(s)",
        report.entries_published, report.torrents_written,
    );
    println!("Catalog:     {}", report.catalog_path.display());
    println!("Attribution: {}", report.attribution_path.display());
    println!("Public key:  {}", report.public_key_hex);
    if let Some(generated) = generated_keypair {
        println!("Generated verifying key: {}", generated.verifying_key_hex);
        println!("Generated signing key:   {}", generated.signing_key_hex);
        eprintln!(
            "warning: store the generated signing key safely; it is required to sign future catalog updates"
        );
    }

    Ok(())
}

fn run_pack_cold(args: PackColdArgs) -> Result<(), Box<dyn std::error::Error>> {
    let report = pack_cold(&args.input, &args.output, ColdCodec::ZstdMax)?;
    let ratio = if report.cold_bytes == 0 {
        0.0
    } else {
        report.raw_bytes as f64 / report.cold_bytes as f64
    };
    println!(
        "Packed {} -> {} ({} B -> {} B, {:.2}x)",
        args.input.display(),
        args.output.display(),
        report.raw_bytes,
        report.cold_bytes,
        ratio,
    );
    println!("BLAKE3: {}", report.blake3_hex);
    Ok(())
}

fn run_unpack_cold(args: UnpackColdArgs) -> Result<(), Box<dyn std::error::Error>> {
    let report = unpack_cold(&args.input, &args.output)?;
    println!(
        "Unpacked {} -> {} ({} B verified from {} B cold)",
        args.input.display(),
        args.output.display(),
        report.raw_bytes,
        report.cold_bytes,
    );
    println!("BLAKE3: {}", report.blake3_hex);
    Ok(())
}

fn run_repack(args: RepackArgs) -> Result<(), Box<dyn std::error::Error>> {
    let (output, remove_input_after) = if args.target.in_place {
        let target = if args.no_zdb && path_ends_with_zdb(&args.input) {
            strip_zdb_extension(&args.input)
        } else {
            args.input.clone()
        };
        let renamed = target != args.input;
        if renamed && target.exists() {
            return Err(format!(
                "refusing to overwrite existing target '{}' during --in-place repack",
                target.display()
            )
            .into());
        }
        (target, renamed)
    } else if let Some(out) = args.target.output {
        if args.no_zdb && path_ends_with_zdb(&out) {
            return Err(format!(
                "--no-zdb cannot be used with .zdb output path '{}'",
                out.display()
            )
            .into());
        }
        (out, false)
    } else {
        return Err("either --output or --in-place is required".into());
    };

    let force_zdb = args.zdb || (!args.no_zdb && path_ends_with_zdb(&output));
    let auto_optimize = !force_zdb && !args.no_zdb;

    if (force_zdb || auto_optimize)
        && (!(4096..=1_048_576).contains(&args.zdb_chunk_size)
            || !args.zdb_chunk_size.is_power_of_two())
    {
        return Err(format!(
            "invalid --zdb-chunk-size {}: must be a power of two in 4096..=1048576",
            args.zdb_chunk_size
        )
        .into());
    }

    let mut config = SolidBlockConfig::from_profile(args.profile);
    if let Some(detail) = args.fts_detail {
        config.fts_detail = detail;
    }
    config.index_mode = args.index_mode;

    let options = RepackOptions {
        config,
        zdb: force_zdb,
        zdb_chunk_size: args.zdb_chunk_size,
        zdb_level: args.zdb_level,
    };

    let mut report = repack_pack(&args.input, &output, &options)?;
    if auto_optimize {
        let opt = optimize_pack_in_place(
            &output,
            args.zdb_level,
            args.zdb_chunk_size,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        )?;
        report.output_bytes = opt.final_bytes;
        report.zdb = opt.applied_zdb;
    }
    if remove_input_after
        && let Err(err) = std::fs::remove_file(&args.input)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err.into());
    }
    let ratio = if report.output_bytes == 0 {
        0.0
    } else {
        report.input_bytes as f64 / report.output_bytes as f64
    };
    let delta_pct = if report.input_bytes == 0 {
        0.0
    } else {
        (report.output_bytes as f64 - report.input_bytes as f64) / report.input_bytes as f64 * 100.0
    };
    let root: String = report.root_hash.chars().take(16).collect();
    println!(
        "Repacked {} -> {} ({} B -> {} B, {:.2}x, {:+.1}%)",
        args.input.display(),
        output.display(),
        report.input_bytes,
        report.output_bytes,
        ratio,
        delta_pct,
    );
    println!(
        "Details: codec={}, fts_detail={}, index_mode={}, zdb={}, docs={}, blobs={}, root={root}...",
        report.codec,
        report.fts_detail,
        args.index_mode,
        report.zdb,
        report.documents_repacked,
        report.blobs_repacked,
    );
    Ok(())
}

fn run_pack_zdb(args: PackZdbArgs) -> Result<(), Box<dyn std::error::Error>> {
    if is_zdb_file(&args.input)? {
        return Err(format!(
            "input '{}' is already a .perg.zdb container; refusing to double-wrap",
            args.input.display()
        )
        .into());
    }
    let report = pack_zdb(&args.input, &args.output, args.level, args.chunk_size)?;
    let ratio = if report.zdb_bytes == 0 {
        0.0
    } else {
        report.raw_bytes as f64 / report.zdb_bytes as f64
    };
    println!(
        "Packed {} -> {} ({} B -> {} B, {:.2}x, chunks={} x {} B)",
        args.input.display(),
        args.output.display(),
        report.raw_bytes,
        report.zdb_bytes,
        ratio,
        report.chunk_count,
        report.chunk_size,
    );
    println!("BLAKE3: {}", report.blake3_hex);
    Ok(())
}

fn run_unpack_zdb(args: UnpackZdbArgs) -> Result<(), Box<dyn std::error::Error>> {
    let report = unpack_zdb(&args.input, &args.output)?;
    println!(
        "Unpacked {} -> {} ({} B verified from {} B zdb, chunks={} x {} B)",
        args.input.display(),
        args.output.display(),
        report.raw_bytes,
        report.zdb_bytes,
        report.chunk_count,
        report.chunk_size,
    );
    println!("BLAKE3: {}", report.blake3_hex);
    Ok(())
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn atomic_copy_file(src: &Path, dst: &Path) -> Result<u64, Box<dyn std::error::Error>> {
    let mut src_file = std::fs::File::open(src)?;
    let mut last_err = None;
    let mut created = None;
    for _ in 0..64 {
        let tmp_path = sibling_temp_path(dst, "export");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(err.into()),
        }
    }
    let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
        last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "exhausted sibling temp file attempts",
            )
        })
    })?;

    struct AtomicCopyGuard {
        path: PathBuf,
        committed: bool,
    }

    impl Drop for AtomicCopyGuard {
        fn drop(&mut self) {
            if !self.committed {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    let mut guard = AtomicCopyGuard {
        path: tmp_path,
        committed: false,
    };

    let bytes = std::io::copy(&mut src_file, &mut tmp_file)?;
    tmp_file.sync_all()?;
    drop(tmp_file);
    drop(src_file);

    std::fs::rename(&guard.path, dst)?;
    guard.committed = true;
    Ok(bytes)
}

fn run_export_sqlite(args: ExportSqliteArgs) -> Result<(), Box<dyn std::error::Error>> {
    if args.output.is_dir() {
        return Err(format!(
            "--output '{}' is a directory, expected a file path",
            args.output.display()
        )
        .into());
    }
    if paths_refer_to_same_file(&args.input, &args.output) {
        return Err(format!(
            "--input and --output refer to the same file '{}'; choose a distinct --output path",
            args.output.display()
        )
        .into());
    }

    // Validate that the input is a valid .perg archive (whether ZDB-wrapped or plain SQLite).
    drop(pack_schema::open_readonly(&args.input, 512)?);

    let exported_bytes = if is_zdb_file(&args.input)? {
        let report = unpack_zdb(&args.input, &args.output)?;
        report.raw_bytes
    } else {
        atomic_copy_file(&args.input, &args.output)?
    };

    println!(
        "Exported standard SQLite database: {} ({exported_bytes} B)",
        args.output.display(),
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BuildVecReport {
    pack_id: String,
    model: String,
    dim: usize,
    docs_indexed: usize,
    chunks_written: usize,
    output_path: PathBuf,
}

fn default_vec_output_path(pack_path: &Path) -> PathBuf {
    if is_pack_file_path(pack_path) {
        let mut os = pack_stem_path(pack_path).into_os_string();
        os.push(".perg-vec");
        PathBuf::from(os)
    } else {
        let mut os = pack_path.as_os_str().to_os_string();
        os.push(".perg-vec");
        PathBuf::from(os)
    }
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for word in input.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn extract_document_text(doc: &DocumentRecord, body_bytes: &[u8]) -> String {
    let raw_body = String::from_utf8_lossy(body_bytes);
    let body_plain = match doc.content_format {
        ContentFormat::Html | ContentFormat::PdfRef | ContentFormat::VideoRef => {
            distill_html(&raw_body).plain_text
        }
        ContentFormat::Markdown => collapse_whitespace(&raw_body),
    };
    let body_trimmed = body_plain.trim();
    let title = doc.title.trim();

    if !body_trimmed.is_empty() {
        if !title.is_empty() && !starts_with_ascii_case_insensitive(body_trimmed, title) {
            format!("{title}\n{body_trimmed}")
        } else {
            body_trimmed.to_owned()
        }
    } else if let Some(summary) = doc
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !title.is_empty() && !starts_with_ascii_case_insensitive(summary, title) {
            format!("{title}\n{summary}")
        } else {
            summary.to_owned()
        }
    } else {
        title.to_owned()
    }
}

fn starts_with_ascii_case_insensitive(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

fn chunk_text(text: &str, chunk_words: usize) -> Vec<String> {
    if chunk_words == 0 {
        return Vec::new();
    }

    let max_chunk_chars = chunk_words
        .saturating_mul(16)
        .clamp(MAX_VEC_TOKEN_CHARS, MAX_VEC_CHUNK_CHARS);

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut words_in_chunk = 0usize;
    let mut chars_in_chunk = 0usize;

    for raw_tok in text.split_whitespace() {
        let tok = truncate_chars(raw_tok, MAX_VEC_TOKEN_CHARS);
        if tok.is_empty() {
            continue;
        }
        let tok_chars = tok.chars().count();

        if !current.is_empty()
            && (words_in_chunk >= chunk_words || chars_in_chunk + 1 + tok_chars > max_chunk_chars)
        {
            chunks.push(std::mem::take(&mut current));
            words_in_chunk = 0;
            chars_in_chunk = 0;
        }

        if !current.is_empty() {
            current.push(' ');
            chars_in_chunk += 1;
        }
        current.push_str(tok);
        words_in_chunk += 1;
        chars_in_chunk += tok_chars;
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

fn normalize_model_name(raw: &str) -> String {
    let basename = raw
        .trim()
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("");
    let mut s = basename.to_ascii_lowercase();
    loop {
        if let Some(stripped) = s.strip_suffix(".gguf") {
            s = stripped.to_owned();
        } else if let Some(stripped) = s.strip_suffix(":latest") {
            s = stripped.to_owned();
        } else {
            break;
        }
    }
    s
}

fn validate_embedding_vec(
    doc_id: i64,
    chunk_idx: u16,
    vec: &[f32],
    expected_dim: Option<usize>,
) -> Result<usize, Box<dyn std::error::Error>> {
    let dim = vec.len();
    if !(MIN_DIM..=MAX_DIM).contains(&dim) {
        return Err(format!(
            "embedding dimension {dim} for doc_id={doc_id} chunk={chunk_idx} is out of supported range {MIN_DIM}..={MAX_DIM}"
        )
        .into());
    }
    if let Some(expected) = expected_dim
        && dim != expected
    {
        return Err(format!(
            "embedding dimension mismatch for doc_id={doc_id} chunk={chunk_idx}: expected {expected}, got {dim}"
        )
        .into());
    }
    if !vec.iter().all(|v| v.is_finite()) {
        return Err(format!(
            "embedding for doc_id={doc_id} chunk={chunk_idx} contains non-finite (NaN/Inf) value"
        )
        .into());
    }
    let max_abs = vec.iter().copied().map(f32::abs).fold(0.0_f32, f32::max);
    if max_abs == 0.0 || (max_abs / 127.0) == 0.0 {
        return Err(
            format!("embedding for doc_id={doc_id} chunk={chunk_idx} has zero norm").into(),
        );
    }
    Ok(dim)
}

async fn flush_embedding_batch(
    client: &KeeperClient,
    model: &str,
    pending: &mut Vec<(i64, u16, String)>,
    writer: &mut Option<VecSidecarWriter>,
    expected_dim: &mut Option<usize>,
    chunks_written: &mut usize,
) -> Result<(), Box<dyn std::error::Error>> {
    if pending.is_empty() {
        return Ok(());
    }

    let inputs: Vec<String> = pending.iter().map(|(_, _, text)| text.clone()).collect();
    let (model_used, embeddings) = client
        .embed(&inputs)
        .await
        .map_err(|err| format!("embedding request failed: {err}"))?;

    if normalize_model_name(&model_used) != normalize_model_name(model) {
        return Err(format!(
            "embedding server reported model '{model_used}', which does not match requested --model '{model}'"
        )
        .into());
    }

    if embeddings.len() != pending.len() {
        return Err(format!(
            "embedding response count mismatch: expected {}, got {}",
            pending.len(),
            embeddings.len()
        )
        .into());
    }

    for ((doc_id, chunk_idx, excerpt), vec) in pending.drain(..).zip(embeddings) {
        let dim = validate_embedding_vec(doc_id, chunk_idx, &vec, *expected_dim)?;
        if expected_dim.is_none() {
            *expected_dim = Some(dim);
        }
        let sidecar = writer.get_or_insert_with(|| VecSidecarWriter::new(dim, model));
        sidecar.add_embedding(doc_id, chunk_idx, &excerpt, &vec)?;
        *chunks_written += 1;
    }

    Ok(())
}

async fn build_vec_sidecar(
    args: &BuildVecArgs,
) -> Result<BuildVecReport, Box<dyn std::error::Error>> {
    if args.chunk_words == 0 {
        return Err("--chunk-words must be at least 1".into());
    }
    if args.batch_size == 0 {
        return Err("--batch-size must be at least 1".into());
    }

    let model = args.model.trim().to_owned();
    if model.is_empty() {
        return Err("--model must not be empty".into());
    }
    if model.len() > usize::from(u16::MAX) {
        return Err(format!("--model exceeds maximum length of {} bytes", u16::MAX).into());
    }
    if normalize_model_name(&model).is_empty() {
        return Err(
            format!("invalid --model '{model}': normalized model identifier is empty").into(),
        );
    }

    let endpoint = args.endpoint.trim().to_owned();
    let mut cfg = Config::default();
    cfg.keeper.enabled = true;
    cfg.keeper.tier = Some(KeeperTier::Tier3);
    cfg.keeper.endpoint = Some(endpoint.clone());
    cfg.keeper.embedding_endpoint = Some(endpoint);
    cfg.keeper.embedding_model = Some(model.clone());
    cfg.validate()?;

    let output_path = args
        .output
        .clone()
        .unwrap_or_else(|| default_vec_output_path(&args.pack));
    if output_path.is_dir() {
        return Err(format!(
            "--output '{}' is a directory, expected a .perg-vec file path",
            output_path.display()
        )
        .into());
    }

    let reader = PackReader::open(&args.pack, 2048, 4)?;
    let pack_id = reader.meta().pack_id.clone();
    let list_conn = pack_schema::open_readonly(&args.pack, 512)?;
    let client = KeeperClient::from_config(&cfg);

    let mut pending: Vec<(i64, u16, String)> = Vec::with_capacity(args.batch_size.min(256));
    let mut writer: Option<VecSidecarWriter> = None;
    let mut expected_dim: Option<usize> = None;
    let mut docs_indexed = 0usize;
    let mut chunks_written = 0usize;
    let mut last_doc_id: Option<i64> = None;

    loop {
        let page: Vec<(i64, String)> = {
            let mut batch = Vec::new();
            match last_doc_id {
                None => {
                    let mut stmt = list_conn.prepare(
                        "SELECT doc_id, slug FROM documents ORDER BY doc_id ASC LIMIT ?1",
                    )?;
                    let mut rows = stmt.query([VEC_DOC_PAGE_SIZE])?;
                    while let Some(row) = rows.next()? {
                        batch.push((row.get::<_, i64>(0)?, row.get::<_, String>(1)?));
                    }
                }
                Some(cursor) => {
                    let mut stmt = list_conn.prepare(
                        "SELECT doc_id, slug FROM documents WHERE doc_id > ?1 ORDER BY doc_id ASC LIMIT ?2",
                    )?;
                    let mut rows = stmt.query([cursor, VEC_DOC_PAGE_SIZE])?;
                    while let Some(row) = rows.next()? {
                        batch.push((row.get::<_, i64>(0)?, row.get::<_, String>(1)?));
                    }
                }
            }
            batch
        };

        if page.is_empty() {
            break;
        }

        for (doc_id, slug) in page {
            last_doc_id = Some(doc_id);
            let doc = reader.get_document_by_slug(&slug)?;
            let body_bytes = reader.read_document_body(&doc)?;
            let plain_text = extract_document_text(&doc, &body_bytes);
            let chunks = chunk_text(&plain_text, args.chunk_words);
            if chunks.is_empty() {
                continue;
            }
            docs_indexed += 1;

            for (idx, chunk) in chunks.into_iter().enumerate() {
                let Ok(chunk_idx) = u16::try_from(idx) else {
                    break;
                };
                pending.push((doc.doc_id, chunk_idx, chunk));
                if pending.len() >= args.batch_size {
                    flush_embedding_batch(
                        &client,
                        &model,
                        &mut pending,
                        &mut writer,
                        &mut expected_dim,
                        &mut chunks_written,
                    )
                    .await?;
                }
            }
        }
    }

    flush_embedding_batch(
        &client,
        &model,
        &mut pending,
        &mut writer,
        &mut expected_dim,
        &mut chunks_written,
    )
    .await?;

    let sidecar_writer = writer.ok_or_else(|| {
        format!("pack '{pack_id}' produced no indexable text chunks; cannot write .perg-vec")
    })?;

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    sidecar_writer.write_to_file(&output_path)?;
    drop(sidecar_writer);
    drop(reader);
    drop(list_conn);

    let verified = VecSidecarReader::open(&output_path)?;
    if !verified.matches_model(&model) {
        return Err(format!(
            "verified sidecar model '{}' does not match requested model '{model}'",
            verified.model_name()
        )
        .into());
    }
    if verified.len() != chunks_written || Some(verified.dim()) != expected_dim {
        return Err(format!(
            "verified sidecar metadata mismatch: expected {chunks_written} chunks of dim {:?}, got {} chunks of dim {}",
            expected_dim,
            verified.len(),
            verified.dim()
        )
        .into());
    }

    Ok(BuildVecReport {
        pack_id,
        model: verified.model_name().to_owned(),
        dim: verified.dim(),
        docs_indexed,
        chunks_written,
        output_path,
    })
}

fn run_build_vec(args: BuildVecArgs) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let report = runtime.block_on(build_vec_sidecar(&args))?;
    println!(
        "Built {} (pack_id={}, model={}, dim={}, docs={}, chunks={})",
        report.output_path.display(),
        report.pack_id,
        report.model,
        report.dim,
        report.docs_indexed,
        report.chunks_written,
    );
    Ok(())
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Serve(args) => {
            let mut cfg = args.overrides.load_and_validate()?;
            if let Some(res) = cfg.resolve_auto_profile() {
                log_auto_profile_resolution(&res, cfg.effective_worker_threads());
            }
            if args.print_config {
                print_resolved_config(&cfg)?;
                return Ok(());
            }

            tracing::info!(
                profile = %cfg.profile,
                bind = %cfg.server.bind,
                port = cfg.server.port,
                worker_threads = cfg.effective_worker_threads(),
                sqlite_cache_kb = cfg.effective_sqlite_cache_kb(),
                block_lru_mb = cfg.effective_block_lru_mb(),
                max_open_packs = cfg.effective_max_open_packs(),
                packs_dir = %cfg.storage.packs_dir.display(),
                data_dir = %cfg.storage.data_dir.display(),
                "configuration resolved"
            );
            let workers = cfg.effective_worker_threads();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .enable_all()
                .build()?;
            runtime.block_on(pergamon_server::serve(cfg))?;
        }
        Commands::Config { action } => match action {
            ConfigAction::Show(show_args) => {
                let mut cfg = show_args.overrides.load_and_validate()?;
                cfg.resolve_auto_profile();
                print!("{}", format_config_output(&cfg, show_args.format)?);
            }
        },
        Commands::Verify { path } => verify_path(&path)?,
        Commands::Build { source } => build_pack(source)?,
        Commands::BuildVec(args) => run_build_vec(args)?,
        Commands::Sync { action } => run_sync(action)?,
        Commands::Publish(args) => run_publish(args)?,
        Commands::PackCold(args) => run_pack_cold(args)?,
        Commands::UnpackCold(args) => run_unpack_cold(args)?,
        Commands::Repack(args) => run_repack(args)?,
        Commands::PackZdb(args) => run_pack_zdb(args)?,
        Commands::UnpackZdb(args) => run_unpack_zdb(args)?,
        Commands::ExportSqlite(args) => run_export_sqlite(args)?,
        Commands::KeeperPlan(args) => run_keeper_plan(args)?,
    }

    Ok(())
}

fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serve_with_overrides() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "serve",
            "--config",
            "/tmp/pergamon.toml",
            "--profile",
            "pi4",
            "--packs",
            "/mnt/packs",
            "--data",
            "/mnt/data",
            "--bind",
            "127.0.0.1",
            "--port",
            "9090",
            "--print-config",
        ])
        .expect("parse serve command");

        match cli.command {
            Commands::Serve(args) => {
                assert_eq!(
                    args.overrides.config,
                    Some(PathBuf::from("/tmp/pergamon.toml"))
                );
                assert_eq!(args.overrides.profile, Some(HardwareProfile::Pi4));
                assert_eq!(args.overrides.packs, Some(PathBuf::from("/mnt/packs")));
                assert_eq!(args.overrides.data, Some(PathBuf::from("/mnt/data")));
                assert_eq!(args.overrides.bind.as_deref(), Some("127.0.0.1"));
                assert_eq!(args.overrides.port, Some(9090));
                assert!(args.print_config);
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn parses_config_show_with_profile() {
        let cli = Cli::try_parse_from(["pergamon", "config", "show", "--profile", "pi-zero"])
            .expect("parse config show");

        match cli.command {
            Commands::Config {
                action: ConfigAction::Show(args),
            } => {
                assert_eq!(args.overrides.profile, Some(HardwareProfile::PiZero));
                assert_eq!(args.overrides.config, None);
                assert_eq!(args.format, ConfigShowFormat::Toml);
            }
            other => panic!("expected Config::Show, got {other:?}"),
        }
    }

    #[test]
    fn parses_verify() {
        let verify =
            Cli::try_parse_from(["pergamon", "verify", "medical.perg"]).expect("parse verify");
        assert!(matches!(verify.command, Commands::Verify { .. }));
    }

    #[test]
    fn parses_build_folder_with_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "folder",
            "--input",
            "/tmp/src",
            "--output",
            "/tmp/out.perg",
            "--pack-id",
            "field-guide",
            "--title",
            "Field Guide",
        ])
        .expect("parse build folder with defaults");

        match cli.command {
            Commands::Build {
                source: BuildSource::Folder(args),
            } => {
                assert_eq!(args.input, PathBuf::from("/tmp/src"));
                assert_eq!(args.output, PathBuf::from("/tmp/out.perg"));
                assert_eq!(args.pack_id, "field-guide");
                assert_eq!(args.title, "Field Guide");
                assert_eq!(args.description, "");
                assert_eq!(args.source_url, "");
                assert_eq!(args.license, "CC-BY-SA-4.0");
                assert_eq!(args.language, "en");
                assert_eq!(args.media_tier, MediaTier::Diagrams);
                assert_eq!(args.compression_profile, CompressionProfile::Fast);
                assert_eq!(args.fts_detail, None);
                assert!(!args.zdb);
                assert!(!args.no_zdb);
                assert_eq!(args.level, None);
                assert!(!args.no_dict);
                assert_eq!(
                    args.resolve_solid_block_config()
                        .expect("valid default config"),
                    SolidBlockConfig::from_profile(CompressionProfile::Fast)
                );
                assert!(args.taxonomy.is_empty());
                assert_eq!(args.max_documents, None);
            }
            other => panic!("expected Build::Folder, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "folder",
            "--input",
            "/tmp/src",
            "--output",
            "/tmp/out.perg",
            "--pack-id",
            "field-guide",
            "--title",
            "Field Guide",
            "--description",
            "Offline notes",
            "--source-url",
            "https://example.org",
            "--license",
            "CC0-1.0",
            "--language",
            "fr",
            "--media-tier",
            "full",
            "--level",
            "9",
            "--no-dict",
            "--taxonomy",
            "medical",
            "--taxonomy",
            "water",
            "--max-documents",
            "42",
        ])
        .expect("parse build folder with all flags");

        match cli.command {
            Commands::Build {
                source: BuildSource::Folder(args),
            } => {
                assert_eq!(args.description, "Offline notes");
                assert_eq!(args.source_url, "https://example.org");
                assert_eq!(args.license, "CC0-1.0");
                assert_eq!(args.language, "fr");
                assert_eq!(args.media_tier, MediaTier::Full);
                assert_eq!(args.level, Some(9));
                assert!(args.no_dict);
                assert_eq!(args.taxonomy, vec!["medical", "water"]);
                assert_eq!(args.max_documents, Some(42));
            }
            other => panic!("expected Build::Folder, got {other:?}"),
        }
    }

    #[test]
    fn parses_build_compression_profile_fts_detail_zdb_and_overrides() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "folder",
            "--input",
            "/tmp/src",
            "--output",
            "/tmp/out.perg",
            "--pack-id",
            "archive-guide",
            "--title",
            "Archive Guide",
            "--compression-profile",
            "archive",
            "--fts-detail",
            "none",
            "--zdb",
        ])
        .expect("parse build with archive profile and zdb");

        match cli.command {
            Commands::Build {
                source: BuildSource::Folder(args),
            } => {
                assert_eq!(args.compression_profile, CompressionProfile::Archive);
                assert_eq!(args.fts_detail, Some(FtsDetail::None));
                assert!(args.zdb);
                assert!(!args.no_zdb);
                assert_eq!(args.level, None);
                let resolved = args
                    .resolve_solid_block_config()
                    .expect("valid archive config");
                let mut expected = SolidBlockConfig::from_profile(CompressionProfile::Archive);
                expected.fts_detail = FtsDetail::None;
                assert_eq!(resolved, expected);
            }
            other => panic!("expected Build::Folder, got {other:?}"),
        }

        // Explicit --level and --no-dict override the chosen profile cleanly.
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "folder",
            "--input",
            "/tmp/src",
            "--output",
            "/tmp/out.perg",
            "--pack-id",
            "compact-guide",
            "--title",
            "Compact Guide",
            "--compression-profile",
            "compact",
            "--level",
            "15",
            "--no-dict",
        ])
        .expect("parse build with compact profile overrides");

        match cli.command {
            Commands::Build {
                source: BuildSource::Folder(args),
            } => {
                let resolved = args
                    .resolve_solid_block_config()
                    .expect("valid compact override");
                assert_eq!(resolved.compression_level, 15);
                assert!(!resolved.train_dict);
                assert_eq!(resolved.target_block_bytes, 524_288);
                assert_eq!(resolved.fts_detail, FtsDetail::Column);
            }
            other => panic!("expected Build::Folder, got {other:?}"),
        }

        // Out-of-range --level is rejected per codec (Zstd 1..=22, LZMA2 0..=9).
        for (profile, bad_level) in [
            ("fast", "0"),
            ("compact", "23"),
            ("archive", "10"),
            ("archive", "-1"),
        ] {
            let level_flag = format!("--level={bad_level}");
            let cli = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                "/tmp/src",
                "--output",
                "/tmp/out.perg",
                "--pack-id",
                "bad-level",
                "--title",
                "Bad Level",
                "--compression-profile",
                profile,
                &level_flag,
            ])
            .expect("clap parses numeric level");
            match cli.command {
                Commands::Build {
                    source: BuildSource::Folder(args),
                } => {
                    assert!(
                        args.resolve_solid_block_config().is_err(),
                        "expected profile={profile} level={bad_level} to fail validation"
                    );
                }
                other => panic!("expected Build::Folder, got {other:?}"),
            }
        }

        // --no-zdb parses cleanly and conflicts with --zdb.
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "folder",
            "--input",
            "/tmp/src",
            "--output",
            "/tmp/out.perg",
            "--pack-id",
            "plain-guide",
            "--title",
            "Plain Guide",
            "--no-zdb",
        ])
        .expect("parse build with --no-zdb");
        match cli.command {
            Commands::Build {
                source: BuildSource::Folder(args),
            } => {
                assert!(!args.zdb);
                assert!(args.no_zdb);
            }
            other => panic!("expected Build::Folder, got {other:?}"),
        }

        assert!(
            Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                "/tmp/src",
                "--output",
                "/tmp/out.perg",
                "--pack-id",
                "conflict-guide",
                "--title",
                "Conflict Guide",
                "--zdb",
                "--no-zdb",
            ])
            .is_err(),
            "build with both --zdb and --no-zdb must be rejected"
        );
    }

    #[test]
    fn pack_file_path_rejects_dotfiles_empty_stems_and_hidden_temp_paths() {
        assert!(is_pack_file_path(Path::new("/packs/medical.perg")));
        assert!(is_pack_file_path(Path::new("/packs/medical.perg.zdb")));
        assert!(is_pack_file_path(Path::new("/packs/MEDICAL.PERG.ZDB")));

        assert!(!is_pack_file_path(Path::new("/packs/.perg")));
        assert!(!is_pack_file_path(Path::new("/packs/.perg.zdb")));
        assert!(!is_pack_file_path(Path::new("/packs/.hidden.perg")));
        assert!(!is_pack_file_path(Path::new("/packs/.hidden.perg.zdb")));
        assert!(!is_pack_file_path(Path::new("/packs/notes.txt")));

        let tmp = sibling_temp_perg_path(Path::new("/packs/guide.perg.zdb"));
        let fname = tmp
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf8 temp filename");
        assert!(fname.starts_with('.'));
        assert!(fname.ends_with(".tmp"));
        assert!(!is_pack_file_path(&tmp));
    }

    #[test]
    fn parses_repack_output_in_place_and_rejects_conflicts() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "repack",
            "--input",
            "/mnt/packs/wiki.perg",
            "--output",
            "/mnt/packs/wiki.perg.zdb",
            "--profile",
            "compact",
            "--fts-detail",
            "none",
            "--zdb",
            "--zdb-level",
            "15",
            "--zdb-chunk-size",
            "32768",
        ])
        .expect("parse repack with --output and --zdb");

        match cli.command {
            Commands::Repack(args) => {
                assert_eq!(args.input, PathBuf::from("/mnt/packs/wiki.perg"));
                assert_eq!(
                    args.target.output,
                    Some(PathBuf::from("/mnt/packs/wiki.perg.zdb"))
                );
                assert!(!args.target.in_place);
                assert_eq!(args.profile, CompressionProfile::Compact);
                assert_eq!(args.fts_detail, Some(FtsDetail::None));
                assert!(args.zdb);
                assert!(!args.no_zdb);
                assert_eq!(args.zdb_level, 15);
                assert_eq!(args.zdb_chunk_size, 32_768);
            }
            other => panic!("expected Repack, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "pergamon",
            "repack",
            "--input",
            "/mnt/packs/wiki.perg",
            "--in-place",
        ])
        .expect("parse repack with --in-place defaults");

        match cli.command {
            Commands::Repack(args) => {
                assert_eq!(args.input, PathBuf::from("/mnt/packs/wiki.perg"));
                assert_eq!(args.target.output, None);
                assert!(args.target.in_place);
                assert_eq!(args.profile, CompressionProfile::Fast);
                assert_eq!(args.fts_detail, None);
                assert!(!args.zdb);
                assert!(!args.no_zdb);
                assert_eq!(args.zdb_level, DEFAULT_ZDB_LEVEL);
                assert_eq!(args.zdb_chunk_size, DEFAULT_ZDB_CHUNK_SIZE);
            }
            other => panic!("expected Repack, got {other:?}"),
        }

        assert!(
            Cli::try_parse_from(["pergamon", "repack", "--input", "/mnt/packs/wiki.perg"]).is_err(),
            "repack without --output or --in-place must be rejected"
        );
        assert!(
            Cli::try_parse_from([
                "pergamon",
                "repack",
                "--input",
                "/mnt/packs/wiki.perg",
                "--output",
                "/mnt/packs/out.perg",
                "--in-place",
            ])
            .is_err(),
            "repack with both --output and --in-place must be rejected"
        );
        assert!(
            Cli::try_parse_from([
                "pergamon",
                "repack",
                "--input",
                "/mnt/packs/wiki.perg",
                "--in-place",
                "--zdb-level",
                "25",
            ])
            .is_err(),
            "repack with out-of-range --zdb-level must be rejected"
        );

        let cli = Cli::try_parse_from([
            "pergamon",
            "repack",
            "--input",
            "/mnt/packs/wiki.perg",
            "--in-place",
            "--no-zdb",
        ])
        .expect("parse repack with --no-zdb");
        match cli.command {
            Commands::Repack(args) => {
                assert!(!args.zdb);
                assert!(args.no_zdb);
            }
            other => panic!("expected Repack, got {other:?}"),
        }

        assert!(
            Cli::try_parse_from([
                "pergamon",
                "repack",
                "--input",
                "/mnt/packs/wiki.perg",
                "--in-place",
                "--zdb",
                "--no-zdb",
            ])
            .is_err(),
            "repack with both --zdb and --no-zdb must be rejected"
        );
    }

    #[test]
    fn parses_export_sqlite() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "export-sqlite",
            "--input",
            "/mnt/packs/medical.perg",
            "--output",
            "/tmp/medical.sqlite",
        ])
        .expect("parse export-sqlite");

        match cli.command {
            Commands::ExportSqlite(args) => {
                assert_eq!(args.input, PathBuf::from("/mnt/packs/medical.perg"));
                assert_eq!(args.output, PathBuf::from("/tmp/medical.sqlite"));
            }
            other => panic!("expected ExportSqlite, got {other:?}"),
        }
    }

    #[test]
    fn parses_pack_zdb_and_unpack_zdb() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "pack-zdb",
            "--input",
            "/mnt/packs/medical.perg",
            "--output",
            "/mnt/packs/medical.perg.zdb",
        ])
        .expect("parse pack-zdb defaults");

        match cli.command {
            Commands::PackZdb(args) => {
                assert_eq!(args.input, PathBuf::from("/mnt/packs/medical.perg"));
                assert_eq!(args.output, PathBuf::from("/mnt/packs/medical.perg.zdb"));
                assert_eq!(args.level, DEFAULT_ZDB_LEVEL);
                assert_eq!(args.chunk_size, DEFAULT_ZDB_CHUNK_SIZE);
            }
            other => panic!("expected PackZdb, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "pergamon",
            "pack-zdb",
            "--input",
            "/mnt/packs/medical.perg",
            "--output",
            "/mnt/packs/medical.perg.zdb",
            "--level",
            "11",
            "--chunk-size",
            "131072",
        ])
        .expect("parse pack-zdb with explicit flags");

        match cli.command {
            Commands::PackZdb(args) => {
                assert_eq!(args.level, 11);
                assert_eq!(args.chunk_size, 131_072);
            }
            other => panic!("expected PackZdb, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "pergamon",
            "unpack-zdb",
            "--input",
            "/mnt/packs/medical.perg.zdb",
            "--output",
            "/mnt/packs/medical.perg",
        ])
        .expect("parse unpack-zdb");

        match cli.command {
            Commands::UnpackZdb(args) => {
                assert_eq!(args.input, PathBuf::from("/mnt/packs/medical.perg.zdb"));
                assert_eq!(args.output, PathBuf::from("/mnt/packs/medical.perg"));
            }
            other => panic!("expected UnpackZdb, got {other:?}"),
        }
    }

    #[test]
    fn parses_build_gutenberg() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "gutenberg",
            "--input",
            "/tmp/books",
            "--output",
            "/tmp/books.perg",
            "--pack-id",
            "classics",
            "--title",
            "Public Domain Classics",
            "--media-tier",
            "text",
        ])
        .expect("parse build gutenberg");

        match cli.command {
            Commands::Build {
                source: BuildSource::Gutenberg(args),
            } => {
                assert_eq!(args.input, PathBuf::from("/tmp/books"));
                assert_eq!(args.output, PathBuf::from("/tmp/books.perg"));
                assert_eq!(args.pack_id, "classics");
                assert_eq!(args.title, "Public Domain Classics");
                assert_eq!(args.media_tier, MediaTier::Text);
            }
            other => panic!("expected Build::Gutenberg, got {other:?}"),
        }
    }

    #[test]
    fn parses_build_wikipedia() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "wikipedia",
            "--input",
            "/tmp/wiki.xml",
            "--output",
            "/tmp/wiki.perg",
            "--pack-id",
            "enwiki-mini",
            "--title",
            "Wikipedia Mini",
            "--max-documents",
            "100",
        ])
        .expect("parse build wikipedia");

        match cli.command {
            Commands::Build {
                source: BuildSource::Wikipedia(args),
            } => {
                assert_eq!(args.input, PathBuf::from("/tmp/wiki.xml"));
                assert_eq!(args.output, PathBuf::from("/tmp/wiki.perg"));
                assert_eq!(args.pack_id, "enwiki-mini");
                assert_eq!(args.title, "Wikipedia Mini");
                assert_eq!(args.max_documents, Some(100));
            }
            other => panic!("expected Build::Wikipedia, got {other:?}"),
        }
    }

    #[test]
    fn parses_build_manuals() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "manuals",
            "--input",
            "/tmp/manuals",
            "--output",
            "/tmp/manuals.perg",
            "--pack-id",
            "survivor-manuals",
            "--title",
            "Survivor Manuals",
            "--taxonomy",
            "engineering",
        ])
        .expect("parse build manuals");

        match cli.command {
            Commands::Build {
                source: BuildSource::Manuals(args),
            } => {
                assert_eq!(args.input, PathBuf::from("/tmp/manuals"));
                assert_eq!(args.output, PathBuf::from("/tmp/manuals.perg"));
                assert_eq!(args.pack_id, "survivor-manuals");
                assert_eq!(args.title, "Survivor Manuals");
                assert_eq!(args.taxonomy, vec!["engineering"]);
            }
            other => panic!("expected Build::Manuals, got {other:?}"),
        }
    }

    #[test]
    fn parses_build_stackexchange() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "stackexchange",
            "--input",
            "/tmp/se-dump",
            "--output",
            "/tmp/diy.perg",
            "--pack-id",
            "diy-se",
            "--title",
            "DIY Stack Exchange",
            "--max-documents",
            "250",
        ])
        .expect("parse build stackexchange");

        match cli.command {
            Commands::Build {
                source: BuildSource::Stackexchange(args),
            } => {
                assert_eq!(args.input, PathBuf::from("/tmp/se-dump"));
                assert_eq!(args.output, PathBuf::from("/tmp/diy.perg"));
                assert_eq!(args.pack_id, "diy-se");
                assert_eq!(args.title, "DIY Stack Exchange");
                assert_eq!(args.max_documents, Some(250));
            }
            other => panic!("expected Build::Stackexchange, got {other:?}"),
        }
    }

    #[test]
    fn parses_build_video() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "video",
            "--input",
            "/tmp/videos",
            "--output",
            "/tmp/videos.perg",
            "--pack-id",
            "field-videos",
            "--title",
            "Field Instructional Videos",
            "--media-tier",
            "standard",
        ])
        .expect("parse build video");

        match cli.command {
            Commands::Build {
                source: BuildSource::Video(args),
            } => {
                assert_eq!(args.input, PathBuf::from("/tmp/videos"));
                assert_eq!(args.output, PathBuf::from("/tmp/videos.perg"));
                assert_eq!(args.pack_id, "field-videos");
                assert_eq!(args.title, "Field Instructional Videos");
                assert_eq!(args.media_tier, MediaTier::Standard);
            }
            other => panic!("expected Build::Video, got {other:?}"),
        }
    }

    #[test]
    fn parses_build_maps() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "maps",
            "--input",
            "/tmp/maps-src",
            "--output",
            "/tmp/region.perg",
            "--pack-id",
            "region-maps",
            "--title",
            "Regional Gazetteer & Maps",
        ])
        .expect("parse build maps");

        match cli.command {
            Commands::Build {
                source: BuildSource::Maps(args),
            } => {
                assert_eq!(args.input, PathBuf::from("/tmp/maps-src"));
                assert_eq!(args.output, PathBuf::from("/tmp/region.perg"));
                assert_eq!(args.pack_id, "region-maps");
                assert_eq!(args.title, "Regional Gazetteer & Maps");
            }
            other => panic!("expected Build::Maps, got {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_profile() {
        let res = Cli::try_parse_from(["pergamon", "config", "show", "--profile", "pi99"]);
        assert!(res.is_err());
    }

    #[test]
    fn parses_sync_export_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "sync",
            "export",
            "--data",
            "/var/lib/pergamon",
            "--output",
            "/mnt/usb/delta.perg-delta",
        ])
        .expect("parse sync export defaults");

        match cli.command {
            Commands::Sync {
                action: SyncAction::Export(args),
            } => {
                assert_eq!(args.data, PathBuf::from("/var/lib/pergamon"));
                assert_eq!(args.output, PathBuf::from("/mnt/usb/delta.perg-delta"));
                assert_eq!(args.since, None);
                assert!(!args.no_uploads);
            }
            other => panic!("expected Sync::Export, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "pergamon",
            "sync",
            "export",
            "--data",
            "/var/lib/pergamon",
            "--output",
            "/mnt/usb/delta.perg-delta",
            "--since",
            "2026-12-01T00:00:00Z",
            "--no-uploads",
        ])
        .expect("parse sync export with optional flags");

        match cli.command {
            Commands::Sync {
                action: SyncAction::Export(args),
            } => {
                assert_eq!(args.since.as_deref(), Some("2026-12-01T00:00:00Z"));
                assert!(args.no_uploads);
            }
            other => panic!("expected Sync::Export, got {other:?}"),
        }
    }

    #[test]
    fn parses_sync_import() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "sync",
            "import",
            "--data",
            "/var/lib/pergamon",
            "--input",
            "/mnt/usb/delta.perg-delta",
        ])
        .expect("parse sync import");

        match cli.command {
            Commands::Sync {
                action: SyncAction::Import(args),
            } => {
                assert_eq!(args.data, PathBuf::from("/var/lib/pergamon"));
                assert_eq!(args.input, PathBuf::from("/mnt/usb/delta.perg-delta"));
            }
            other => panic!("expected Sync::Import, got {other:?}"),
        }
    }

    #[test]
    fn parses_publish_with_generate_key_and_all_flags() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "publish",
            "--packs",
            "/mnt/packs",
            "--output",
            "/mnt/publish",
            "--generate-key",
        ])
        .expect("parse publish with defaults");

        match cli.command {
            Commands::Publish(args) => {
                assert_eq!(args.packs, PathBuf::from("/mnt/packs"));
                assert_eq!(args.output, PathBuf::from("/mnt/publish"));
                assert!(args.key.generate_key);
                assert_eq!(args.key.signing_key_hex, None);
                assert_eq!(args.key.signing_key_file, None);
                assert!(args.webseeds.is_empty());
                assert!(args.trackers.is_empty());
                assert_eq!(args.piece_length, DEFAULT_PIECE_LENGTH);
            }
            other => panic!("expected Publish, got {other:?}"),
        }

        let hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let cli = Cli::try_parse_from([
            "pergamon",
            "publish",
            "--packs",
            "/mnt/packs",
            "--output",
            "/mnt/publish",
            "--signing-key-hex",
            hex,
            "--webseed",
            "https://mirror1.example.org/packs/",
            "--webseed",
            "https://mirror2.example.org/packs/",
            "--tracker",
            "udp://tracker.example.org:6969/announce",
            "--piece-length",
            "524288",
        ])
        .expect("parse publish with hex key and optional flags");

        match cli.command {
            Commands::Publish(args) => {
                assert_eq!(args.key.signing_key_hex.as_deref(), Some(hex));
                assert_eq!(args.key.signing_key_file, None);
                assert!(!args.key.generate_key);
                assert_eq!(
                    args.webseeds,
                    vec![
                        "https://mirror1.example.org/packs/",
                        "https://mirror2.example.org/packs/",
                    ]
                );
                assert_eq!(
                    args.trackers,
                    vec!["udp://tracker.example.org:6969/announce"]
                );
                assert_eq!(args.piece_length, 524_288);
            }
            other => panic!("expected Publish, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "pergamon",
            "publish",
            "--packs",
            "/mnt/packs",
            "--output",
            "/mnt/publish",
            "--signing-key-file",
            "/etc/pergamon/signing.key",
        ])
        .expect("parse publish with signing key file");

        match cli.command {
            Commands::Publish(args) => {
                assert_eq!(
                    args.key.signing_key_file,
                    Some(PathBuf::from("/etc/pergamon/signing.key"))
                );
                assert_eq!(args.key.signing_key_hex, None);
                assert!(!args.key.generate_key);
            }
            other => panic!("expected Publish, got {other:?}"),
        }

        assert!(
            Cli::try_parse_from([
                "pergamon",
                "publish",
                "--packs",
                "/mnt/packs",
                "--output",
                "/mnt/publish",
            ])
            .is_err(),
            "publish without key option should be rejected"
        );

        assert!(
            Cli::try_parse_from([
                "pergamon",
                "publish",
                "--packs",
                "/mnt/packs",
                "--output",
                "/mnt/publish",
                "--generate-key",
                "--signing-key-hex",
                hex,
            ])
            .is_err(),
            "publish with conflicting key options should be rejected"
        );
    }

    #[test]
    fn parses_pack_cold() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "pack-cold",
            "--input",
            "/mnt/packs/medical.perg",
            "--output",
            "/mnt/usb/medical.perg.cold",
        ])
        .expect("parse pack-cold");

        match cli.command {
            Commands::PackCold(args) => {
                assert_eq!(args.input, PathBuf::from("/mnt/packs/medical.perg"));
                assert_eq!(args.output, PathBuf::from("/mnt/usb/medical.perg.cold"));
            }
            other => panic!("expected PackCold, got {other:?}"),
        }
    }

    #[test]
    fn parses_unpack_cold() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "unpack-cold",
            "--input",
            "/mnt/usb/medical.perg.cold",
            "--output",
            "/mnt/packs/medical.perg",
        ])
        .expect("parse unpack-cold");

        match cli.command {
            Commands::UnpackCold(args) => {
                assert_eq!(args.input, PathBuf::from("/mnt/usb/medical.perg.cold"));
                assert_eq!(args.output, PathBuf::from("/mnt/packs/medical.perg"));
            }
            other => panic!("expected UnpackCold, got {other:?}"),
        }
    }

    mod verify_path_tests {
        use super::super::*;
        use pergamon_core::pack::types::{ContentFormat, DocType, DocumentInput, PackMetaInput};
        use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
        use std::fs;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        /// Unique scratch directory under the system temp dir, removed on drop.
        struct Scratch(PathBuf);

        impl Scratch {
            fn new(name: &str) -> Self {
                let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let dir = std::env::temp_dir().join(format!(
                    "pergamon_cli_verify_{name}_{}_{seq}",
                    std::process::id()
                ));
                fs::create_dir_all(&dir).expect("create scratch dir");
                Self(dir)
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        /// Builds a small, valid `.perg` pack at `path` using the real writer.
        fn write_valid_pack(path: &Path) {
            let meta = PackMetaInput {
                pack_id: "cli-test-pack".to_owned(),
                title: "CLI Test Pack".to_owned(),
                description: "Fixture for verify_path tests".to_owned(),
                source_url: "https://example.org/cli-test".to_owned(),
                license: "CC0-1.0".to_owned(),
                language: "en".to_owned(),
                media_tier: pergamon_core::pack::types::MediaTier::Text,
                created_at: "2026-12-13T00:00:00Z".to_owned(),
            };
            // Dictionary training needs more samples than this fixture provides.
            let config = SolidBlockConfig {
                train_dict: false,
                ..SolidBlockConfig::default()
            };
            let mut writer = PackWriter::create(path, meta, config).expect("create pack");
            writer.add_document(DocumentInput {
                slug: "boiling-water".to_owned(),
                parent_slug: None,
                doc_type: DocType::Article,
                title: "Boiling Water".to_owned(),
                subtitle: None,
                author: None,
                published_year: None,
                language: "en".to_owned(),
                summary: Some("How to make water safe to drink.".to_owned()),
                content_format: ContentFormat::Markdown,
                body: b"# Boiling Water\n\nBring water to a rolling boil.".to_vec(),
                plain_text: "Boiling Water. Bring water to a rolling boil.".to_owned(),
                toc_json: None,
                metadata_json: None,
                word_count: 8,
                taxonomy: vec!["water".to_owned()],
            });
            writer.finish().expect("finish pack");
        }

        #[test]
        fn valid_file_passes() {
            let scratch = Scratch::new("valid_file");
            let path = scratch.0.join("valid.perg");
            write_valid_pack(&path);

            verify_path(&path).expect("valid pack should verify");
        }

        #[test]
        fn directory_with_valid_pack_passes() {
            let scratch = Scratch::new("valid_dir");
            write_valid_pack(&scratch.0.join("a.perg"));
            fs::write(scratch.0.join("notes.txt"), b"ignored").expect("write unrelated file");

            verify_path(&scratch.0).expect("directory with valid pack should verify");
        }

        #[test]
        fn corrupted_file_fails() {
            let scratch = Scratch::new("corrupted");
            let path = scratch.0.join("broken.perg");
            fs::write(&path, b"this is not a sqlite pack at all").expect("write garbage");

            assert!(verify_path(&path).is_err());
        }

        #[test]
        fn empty_directory_fails() {
            let scratch = Scratch::new("empty_dir");

            let err = verify_path(&scratch.0).expect_err("empty directory should fail");
            assert!(err.to_string().contains("no .perg files found"));
        }

        #[test]
        fn build_folder_then_verify_and_read_end_to_end() {
            use pergamon_core::pack::reader::PackReader;

            let scratch = Scratch::new("build_folder_e2e");
            let input_dir = scratch.0.join("src");
            fs::create_dir_all(&input_dir).expect("create input dir");
            fs::write(
                input_dir.join("water-purification.md"),
                "# Water Purification\n\nBoiling water for one minute kills pathogens.\n\n![Filter](diagram.svg)\n",
            )
            .expect("write markdown");
            fs::write(
                input_dir.join("diagram.svg"),
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><circle cx="5" cy="5" r="4"/></svg>"#,
            )
            .expect("write svg");

            let output_path = scratch.0.join("guide.perg");

            let build_cli = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                output_path.to_str().expect("utf8 output"),
                "--pack-id",
                "e2e-guide",
                "--title",
                "E2E Survival Guide",
                "--taxonomy",
                "water",
                "--no-dict",
            ])
            .expect("parse build cli");
            run(build_cli).expect("run build folder");

            let verify_cli = Cli::try_parse_from([
                "pergamon",
                "verify",
                output_path.to_str().expect("utf8 output"),
            ])
            .expect("parse verify cli");
            run(verify_cli).expect("run verify");

            let reader = PackReader::open(&output_path, 1024, 4).expect("open built pack");
            assert_eq!(reader.meta().pack_id, "e2e-guide");
            assert_eq!(reader.meta().document_count, 1);

            let doc = reader
                .get_document_by_slug("water-purification")
                .expect("fetch document by slug");
            assert_eq!(doc.title, "Water Purification");
            let body = reader.read_document_body(&doc).expect("read document body");
            let body_str = String::from_utf8(body).expect("utf8 body");
            assert!(body_str.contains("Boiling water for one minute kills pathogens."));

            let hits = reader.search_fts("pathogens", 5).expect("search fts");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].slug, "water-purification");

            let (mime, svg_bytes) = reader
                .get_asset_by_path("diagram.svg")
                .expect("fetch stored svg asset");
            assert_eq!(mime, "image/svg+xml");
            assert!(!svg_bytes.is_empty());
        }

        #[test]
        fn build_archive_zdb_repack_and_pack_unpack_zdb_end_to_end() {
            use pergamon_core::pack::reader::PackReader;
            use pergamon_core::pack::zdb::is_zdb_file;

            let scratch = Scratch::new("compression_zdb_e2e");
            let input_dir = scratch.0.join("src");
            fs::create_dir_all(&input_dir).expect("create input dir");
            fs::write(
                input_dir.join("water-purification.md"),
                "# Water Purification\n\nBoiling water for one minute kills pathogens reliably.\n",
            )
            .expect("write markdown");
            fs::write(
                input_dir.join("shelter-building.md"),
                "# Shelter Building\n\nDry insulation beneath the sleeping surface prevents hypothermia.\n",
            )
            .expect("write second markdown");

            // 1. Build with --compression-profile archive --zdb when --output does not end with .zdb.
            let base_out = scratch.0.join("guide.perg");
            let expected_zdb = scratch.0.join("guide.perg.zdb");
            let build_cli = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                base_out.to_str().expect("utf8 output"),
                "--pack-id",
                "archive-zdb-guide",
                "--title",
                "Archive ZDB Guide",
                "--compression-profile",
                "archive",
                "--zdb",
            ])
            .expect("parse build archive zdb");
            run(build_cli).expect("run build archive zdb");

            assert!(
                !base_out.exists(),
                "intermediate .perg should be removed after --zdb wrap"
            );
            assert!(expected_zdb.is_file(), "expected <output>.zdb to exist");
            assert!(is_zdb_file(&expected_zdb).expect("check zdb magic"));
            let report = verify_pack(&expected_zdb).expect("verify built archive .perg.zdb");
            assert!(report.is_ok(), "verify errors: {:?}", report.errors);

            let reader = PackReader::open(&expected_zdb, 1024, 4).expect("open built .perg.zdb");
            assert_eq!(reader.meta().pack_id, "archive-zdb-guide");
            assert_eq!(reader.meta().document_count, 2);
            let doc = reader
                .get_document_by_slug("water-purification")
                .expect("fetch doc from .perg.zdb");
            let body = String::from_utf8(reader.read_document_body(&doc).expect("read body"))
                .expect("utf8 body");
            assert!(body.contains("Boiling water for one minute kills pathogens reliably."));
            drop(reader);

            // 2. Build with --compression-profile archive --zdb when --output already ends with .zdb.
            let direct_zdb = scratch.0.join("direct.perg.zdb");
            let build_direct_cli = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                direct_zdb.to_str().expect("utf8 output"),
                "--pack-id",
                "direct-zdb-guide",
                "--title",
                "Direct ZDB Guide",
                "--compression-profile",
                "archive",
                "--zdb",
            ])
            .expect("parse direct .zdb build");
            run(build_direct_cli).expect("run direct .zdb build");
            assert!(direct_zdb.is_file());
            assert!(verify_pack(&direct_zdb).expect("verify direct zdb").is_ok());

            // Directory verify discovers .perg.zdb files cleanly.
            verify_path(&scratch.0).expect("verify directory containing .perg.zdb packs");

            // 3. unpack-zdb -> standard .perg, verify, then pack-zdb back -> .perg.zdb and verify.
            let unpacked_perg = scratch.0.join("unpacked.perg");
            run_unpack_zdb(UnpackZdbArgs {
                input: expected_zdb.clone(),
                output: unpacked_perg.clone(),
            })
            .expect("run unpack-zdb");
            assert!(!is_zdb_file(&unpacked_perg).expect("check unpacked is not zdb"));
            assert!(
                verify_pack(&unpacked_perg)
                    .expect("verify unpacked .perg")
                    .is_ok()
            );

            let repacked_zdb_direct = scratch.0.join("repacked-direct.perg.zdb");
            run_pack_zdb(PackZdbArgs {
                input: unpacked_perg.clone(),
                output: repacked_zdb_direct.clone(),
                level: 3,
                chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            })
            .expect("run pack-zdb");
            assert!(is_zdb_file(&repacked_zdb_direct).expect("check pack-zdb output"));
            assert!(
                verify_pack(&repacked_zdb_direct)
                    .expect("verify pack-zdb output")
                    .is_ok()
            );

            // 3b. pack-zdb refuses to double-wrap an already-.perg.zdb input.
            let double_wrap_out = scratch.0.join("double.perg.zdb");
            let double_err = run_pack_zdb(PackZdbArgs {
                input: repacked_zdb_direct.clone(),
                output: double_wrap_out.clone(),
                level: 3,
                chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            })
            .expect_err("pack-zdb must refuse to double-wrap a .perg.zdb input");
            assert!(
                double_err.to_string().contains("already a .perg.zdb"),
                "unexpected error: {double_err}"
            );
            assert!(!double_wrap_out.exists());

            // 4. repack --output with compact profile and --zdb.
            let repacked_compact_zdb = scratch.0.join("compact.perg.zdb");
            run_repack(RepackArgs {
                input: unpacked_perg.clone(),
                target: RepackTargetArgs {
                    output: Some(repacked_compact_zdb.clone()),
                    in_place: false,
                },
                profile: CompressionProfile::Compact,
                fts_detail: Some(FtsDetail::None),
                index_mode: IndexMode::Full,
                zdb: true,
                no_zdb: false,
                zdb_level: 3,
                zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            })
            .expect("run repack --output --zdb");
            assert!(is_zdb_file(&repacked_compact_zdb).expect("check repacked zdb"));
            assert!(
                verify_pack(&repacked_compact_zdb)
                    .expect("verify repacked compact .perg.zdb")
                    .is_ok()
            );

            // 5. repack --in-place --no-zdb on unpacked_perg (to archive profile, stays plain SQLite .perg).
            run_repack(RepackArgs {
                input: unpacked_perg.clone(),
                target: RepackTargetArgs {
                    output: None,
                    in_place: true,
                },
                profile: CompressionProfile::Archive,
                fts_detail: None,
                index_mode: IndexMode::Full,
                zdb: false,
                no_zdb: true,
                zdb_level: DEFAULT_ZDB_LEVEL,
                zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            })
            .expect("run repack --in-place --no-zdb");
            assert!(
                !is_zdb_file(&unpacked_perg).expect("in-place --no-zdb should remain plain SQLite")
            );
            assert!(
                verify_pack(&unpacked_perg)
                    .expect("verify in-place repacked .perg")
                    .is_ok()
            );

            // 6. repack --in-place --zdb on a .perg file keeps the exact .perg filename (no rename to .perg.zdb).
            let unexpected_zdb = scratch.0.join("unpacked.perg.zdb");
            run_repack(RepackArgs {
                input: unpacked_perg.clone(),
                target: RepackTargetArgs {
                    output: None,
                    in_place: true,
                },
                profile: CompressionProfile::Fast,
                fts_detail: Some(FtsDetail::Column),
                index_mode: IndexMode::Full,
                zdb: true,
                no_zdb: false,
                zdb_level: 3,
                zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            })
            .expect("run repack --in-place --zdb");
            assert!(
                unpacked_perg.is_file(),
                ".perg filename must be preserved on --in-place --zdb"
            );
            assert!(
                !unexpected_zdb.exists(),
                "--in-place --zdb on .perg must not rename to .perg.zdb"
            );
            assert!(is_zdb_file(&unpacked_perg).expect("in-place --zdb should be zdb"));
            assert!(
                verify_pack(&unpacked_perg)
                    .expect("verify --in-place --zdb .perg pack")
                    .is_ok()
            );

            // 7. repack --in-place --no-zdb on legacy .perg.zdb refuses to overwrite an existing stripped .perg target.
            let legacy_zdb = scratch.0.join("legacy.perg.zdb");
            let legacy_perg = scratch.0.join("legacy.perg");
            fs::copy(&repacked_compact_zdb, &legacy_zdb).expect("copy legacy .perg.zdb");
            fs::write(&legacy_perg, b"sentinel").expect("create conflicting .perg");
            let conflict_err = run_repack(RepackArgs {
                input: legacy_zdb.clone(),
                target: RepackTargetArgs {
                    output: None,
                    in_place: true,
                },
                profile: CompressionProfile::Fast,
                fts_detail: None,
                index_mode: IndexMode::Full,
                zdb: false,
                no_zdb: true,
                zdb_level: DEFAULT_ZDB_LEVEL,
                zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            })
            .expect_err(
                "repack --in-place --no-zdb must refuse to overwrite existing stripped target",
            );
            assert!(conflict_err.to_string().contains("refusing to overwrite"));
            fs::remove_file(&legacy_perg).expect("remove sentinel");

            // 8. repack --in-place --no-zdb converting legacy .perg.zdb -> .perg strips .zdb & removes old .perg.zdb.
            run_repack(RepackArgs {
                input: legacy_zdb.clone(),
                target: RepackTargetArgs {
                    output: None,
                    in_place: true,
                },
                profile: CompressionProfile::Fast,
                fts_detail: None,
                index_mode: IndexMode::Full,
                zdb: false,
                no_zdb: true,
                zdb_level: DEFAULT_ZDB_LEVEL,
                zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            })
            .expect("run repack --in-place --no-zdb .perg.zdb -> .perg");
            assert!(!legacy_zdb.exists());
            assert!(legacy_perg.is_file());
            assert!(!is_zdb_file(&legacy_perg).expect("check stripped .perg is plain SQLite"));
            assert!(
                verify_pack(&legacy_perg)
                    .expect("verify stripped .perg")
                    .is_ok()
            );
        }

        #[test]
        fn build_video_and_maps_zdb_preserve_companion_stems_and_verify() {
            use pergamon_build::maps::build_minimal_pmtiles_v3_header;
            use pergamon_core::pack::zdb::is_zdb_file;

            let scratch = Scratch::new("video_maps_zdb_e2e");

            // 1. Video pack built directly to <name>.perg.zdb --zdb.
            let video_src = scratch.0.join("video-src");
            fs::create_dir_all(&video_src).expect("create video src dir");
            fs::write(video_src.join("knot-tying.mp4"), b"fake-mp4-video-payload")
                .expect("write video");
            fs::write(
                video_src.join("knot-tying.vtt"),
                "WEBVTT\n\n00:00:00.000 --> 00:00:04.000\nTie a bowline knot securely.\n",
            )
            .expect("write vtt");

            let video_zdb = scratch.0.join("field-videos.perg.zdb");
            let video_cli = Cli::try_parse_from([
                "pergamon",
                "build",
                "video",
                "--input",
                video_src.to_str().expect("utf8 video src"),
                "--output",
                video_zdb.to_str().expect("utf8 video out"),
                "--pack-id",
                "field-videos",
                "--title",
                "Field Videos",
                "--no-dict",
                "--zdb",
            ])
            .expect("parse build video --zdb");
            run(video_cli).expect("run build video --zdb");

            assert!(video_zdb.is_file());
            assert!(is_zdb_file(&video_zdb).expect("video output is zdb"));
            assert!(
                !scratch.0.join("field-videos.perg").exists(),
                "staging .perg must be cleaned up"
            );
            assert!(
                scratch.0.join("field-videos.media").is_dir(),
                "companion .media directory must use final pack stem"
            );
            let video_report = verify_pack(&video_zdb).expect("verify video .perg.zdb");
            assert!(
                video_report.is_ok(),
                "video verify errors: {:?}",
                video_report.errors
            );
            assert_eq!(video_report.media_files_checked, 1);

            // 2. Maps pack built directly to <name>.perg.zdb --zdb.
            let maps_src = scratch.0.join("maps-src");
            fs::create_dir_all(&maps_src).expect("create maps src dir");
            let pmtiles =
                build_minimal_pmtiles_v3_header(0, 10, -10.0, -10.0, 10.0, 10.0, 5, 0.0, 0.0);
            fs::write(maps_src.join("region.pmtiles"), pmtiles).expect("write pmtiles");
            fs::write(
                maps_src.join("places.csv"),
                "name,lat,lon,country,elevation_m,summary\nRefuge Pass,46.8182,8.2275,CH,1850,High mountain shelter.\n",
            )
            .expect("write places csv");

            let maps_zdb = scratch.0.join("alpine-maps.perg.zdb");
            let maps_cli = Cli::try_parse_from([
                "pergamon",
                "build",
                "maps",
                "--input",
                maps_src.to_str().expect("utf8 maps src"),
                "--output",
                maps_zdb.to_str().expect("utf8 maps out"),
                "--pack-id",
                "alpine-maps",
                "--title",
                "Alpine Maps",
                "--no-dict",
                "--zdb",
            ])
            .expect("parse build maps --zdb");
            run(maps_cli).expect("run build maps --zdb");

            assert!(maps_zdb.is_file());
            assert!(is_zdb_file(&maps_zdb).expect("maps output is zdb"));
            assert!(
                !scratch.0.join("alpine-maps.perg").exists(),
                "staging .perg must be cleaned up"
            );
            assert!(
                scratch.0.join("alpine-maps.perg-map").is_file(),
                "companion .perg-map must use final pack stem"
            );
            let maps_report = verify_pack(&maps_zdb).expect("verify maps .perg.zdb");
            assert!(
                maps_report.is_ok(),
                "maps verify errors: {:?}",
                maps_report.errors
            );
        }

        #[test]
        fn default_build_auto_optimizes_in_place_and_no_zdb_stays_plain_sqlite() {
            let scratch = Scratch::new("auto_opt_build");
            let input_dir = scratch.0.join("src");
            fs::create_dir_all(&input_dir).expect("create input dir");

            for idx in 0..8 {
                fs::write(
                    input_dir.join(format!("chapter-{idx:02}.md")),
                    format!(
                        "# Field Chapter {idx}\n\n\
                         Boiling water for one full minute eliminates waterborne pathogens, \
                         bacteria, and protozoa reliably across altitudes. Keep clean containers \
                         sealed and labeled for emergency water storage and triage use.\n"
                    ),
                )
                .expect("write chapter markdown");
            }

            // 1. Default build (no --zdb, no --no-zdb): auto-optimizes in place keeping .perg filename.
            let auto_perg = scratch.0.join("auto-guide.perg");
            let build_auto = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                auto_perg.to_str().expect("utf8 auto output"),
                "--pack-id",
                "auto-guide",
                "--title",
                "Auto Optimized Guide",
                "--no-dict",
            ])
            .expect("parse default build");
            run(build_auto).expect("run default build");

            assert!(auto_perg.is_file(), "auto-optimized .perg should exist");
            assert!(
                !scratch.0.join("auto-guide.perg.zdb").exists(),
                "default build must keep .perg filename without creating .perg.zdb"
            );
            assert!(
                is_zdb_file(&auto_perg).expect("check auto-optimized .perg magic"),
                "compressible .perg should be auto-wrapped in ZDB in place"
            );
            let report = verify_pack(&auto_perg).expect("verify auto-optimized .perg");
            assert!(report.is_ok(), "verify errors: {:?}", report.errors);

            let reader = PackReader::open(&auto_perg, 1024, 4).expect("open auto-optimized .perg");
            assert_eq!(reader.meta().pack_id, "auto-guide");
            assert_eq!(reader.meta().document_count, 8);
            let hits = reader.search_fts("protozoa", 10).expect("search fts");
            assert_eq!(hits.len(), 8);
            drop(reader);

            // 2. Build with --no-zdb emits a plain SQLite .perg file.
            let plain_perg = scratch.0.join("plain-guide.perg");
            let build_plain = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                plain_perg.to_str().expect("utf8 plain output"),
                "--pack-id",
                "plain-guide",
                "--title",
                "Plain SQLite Guide",
                "--no-dict",
                "--no-zdb",
            ])
            .expect("parse build --no-zdb");
            run(build_plain).expect("run build --no-zdb");

            assert!(plain_perg.is_file(), "plain .perg should exist");
            assert!(
                !is_zdb_file(&plain_perg).expect("check plain .perg magic"),
                "--no-zdb must produce a plain SQLite .perg"
            );
            let header = fs::read(&plain_perg).expect("read plain .perg");
            assert!(header.starts_with(b"SQLite format 3\0"));
            assert!(
                verify_pack(&plain_perg)
                    .expect("verify plain .perg")
                    .is_ok()
            );
            assert!(
                fs::metadata(&auto_perg).expect("auto size").len()
                    < fs::metadata(&plain_perg).expect("plain size").len(),
                "auto-optimized .perg should be smaller than plain SQLite .perg"
            );

            // 3. --no-zdb with a .zdb output path is rejected.
            let bad_zdb = scratch.0.join("bad.perg.zdb");
            let build_bad = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                bad_zdb.to_str().expect("utf8 bad output"),
                "--pack-id",
                "bad-guide",
                "--title",
                "Bad Guide",
                "--no-zdb",
            ])
            .expect("parse build --no-zdb with .zdb output");
            assert!(run(build_bad).is_err());
            assert!(!bad_zdb.exists());
        }

        #[test]
        fn repack_in_place_keeps_perg_filename_and_auto_optimizes() {
            let scratch = Scratch::new("repack_auto_opt");
            let input_dir = scratch.0.join("src");
            fs::create_dir_all(&input_dir).expect("create input dir");

            for idx in 0..6 {
                fs::write(
                    input_dir.join(format!("manual-{idx:02}.md")),
                    format!(
                        "# Field Manual {idx}\n\n\
                         Solar photovoltaic arrays charge off-grid lithium iron phosphate battery \
                         banks during daylight hours. Inspect fuse ratings, wire gauge, and \
                         grounding rods regularly for reliable power distribution.\n"
                    ),
                )
                .expect("write manual markdown");
            }

            let pack_path = scratch.0.join("pack.perg");
            let build_cli = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                pack_path.to_str().expect("utf8 output"),
                "--pack-id",
                "repack-auto-pack",
                "--title",
                "Repack Auto Pack",
                "--no-dict",
                "--no-zdb",
            ])
            .expect("parse build --no-zdb");
            run(build_cli).expect("build plain SQLite pack");
            assert!(!is_zdb_file(&pack_path).expect("initial pack is plain SQLite"));

            // Repack in place with compact profile and no --zdb/--no-zdb flag: keeps .perg and auto-optimizes.
            let repack_cli = Cli::try_parse_from([
                "pergamon",
                "repack",
                "--input",
                pack_path.to_str().expect("utf8 pack"),
                "--in-place",
                "--profile",
                "compact",
            ])
            .expect("parse repack --in-place --profile compact");
            run(repack_cli).expect("run repack --in-place --profile compact");

            assert!(pack_path.is_file(), "repack --in-place must keep pack.perg");
            assert!(
                !scratch.0.join("pack.perg.zdb").exists(),
                "repack --in-place must not rename pack.perg to pack.perg.zdb"
            );
            assert!(
                is_zdb_file(&pack_path).expect("check auto-optimized repacked .perg"),
                "default repack --in-place should auto-optimize compressible .perg in place"
            );
            let report = verify_pack(&pack_path).expect("verify repacked .perg");
            assert!(report.is_ok(), "verify errors: {:?}", report.errors);

            let reader = PackReader::open(&pack_path, 1024, 4).expect("open repacked .perg");
            assert_eq!(reader.meta().pack_id, "repack-auto-pack");
            assert_eq!(reader.meta().document_count, 6);
            let hits = reader.search_fts("photovoltaic", 10).expect("search fts");
            assert_eq!(hits.len(), 6);
        }

        #[test]
        fn export_sqlite_works_on_zdb_and_plain_perg_and_rejects_invalid_inputs() {
            let scratch = Scratch::new("export_sqlite_e2e");
            let input_dir = scratch.0.join("src");
            fs::create_dir_all(&input_dir).expect("create input dir");

            for idx in 0..4 {
                fs::write(
                    input_dir.join(format!("note-{idx:02}.md")),
                    format!(
                        "# Medical Note {idx}\n\n\
                         Sterilize instruments thoroughly before wound irrigation and apply clean \
                         pressure dressings to control arterial or venous bleeding.\n"
                    ),
                )
                .expect("write medical note");
            }

            // Build one auto-optimized (ZDB-wrapped) .perg and one plain SQLite --no-zdb .perg.
            let zdb_perg = scratch.0.join("auto.perg");
            let build_zdb = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                zdb_perg.to_str().expect("utf8 zdb perg"),
                "--pack-id",
                "export-zdb",
                "--title",
                "Export ZDB Pack",
                "--no-dict",
            ])
            .expect("parse auto build");
            run(build_zdb).expect("run auto build");
            assert!(is_zdb_file(&zdb_perg).expect("auto.perg must be ZDB-wrapped"));

            let plain_perg = scratch.0.join("plain.perg");
            let build_plain = Cli::try_parse_from([
                "pergamon",
                "build",
                "folder",
                "--input",
                input_dir.to_str().expect("utf8 input"),
                "--output",
                plain_perg.to_str().expect("utf8 plain perg"),
                "--pack-id",
                "export-plain",
                "--title",
                "Export Plain Pack",
                "--no-dict",
                "--no-zdb",
            ])
            .expect("parse plain build");
            run(build_plain).expect("run plain build");
            assert!(!is_zdb_file(&plain_perg).expect("plain.perg must be plain SQLite"));

            // 1. export-sqlite on ZDB-wrapped .perg.
            let out_from_zdb = scratch.0.join("from-zdb.sqlite");
            let export_zdb_cli = Cli::try_parse_from([
                "pergamon",
                "export-sqlite",
                "--input",
                zdb_perg.to_str().expect("utf8 zdb perg"),
                "--output",
                out_from_zdb.to_str().expect("utf8 out from zdb"),
            ])
            .expect("parse export-sqlite for zdb");
            run(export_zdb_cli).expect("run export-sqlite for zdb");

            assert!(out_from_zdb.is_file());
            assert!(!is_zdb_file(&out_from_zdb).expect("exported file must not be ZDB"));
            assert!(
                fs::read(&out_from_zdb)
                    .expect("read exported sqlite")
                    .starts_with(b"SQLite format 3\0")
            );
            let conn =
                pack_schema::open_readonly(&out_from_zdb, 512).expect("open exported sqlite db");
            let doc_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
                .expect("query documents count");
            let pack_id: String = conn
                .query_row(
                    "SELECT value FROM pack_meta WHERE key = 'pack_id'",
                    [],
                    |r| r.get(0),
                )
                .expect("query pack_id");
            assert_eq!(doc_count, 4);
            assert_eq!(pack_id, "export-zdb");
            drop(conn);
            assert!(
                verify_pack(&out_from_zdb)
                    .expect("verify exported sqlite")
                    .is_ok()
            );

            // 2. export-sqlite on plain SQLite (--no-zdb) .perg.
            let out_from_plain = scratch.0.join("from-plain.sqlite");
            let export_plain_cli = Cli::try_parse_from([
                "pergamon",
                "export-sqlite",
                "--input",
                plain_perg.to_str().expect("utf8 plain perg"),
                "--output",
                out_from_plain.to_str().expect("utf8 out from plain"),
            ])
            .expect("parse export-sqlite for plain");
            run(export_plain_cli).expect("run export-sqlite for plain");

            assert!(out_from_plain.is_file());
            assert!(!is_zdb_file(&out_from_plain).expect("exported plain must not be ZDB"));
            assert_eq!(
                fs::read(&plain_perg).expect("read plain perg"),
                fs::read(&out_from_plain).expect("read exported plain sqlite"),
                "plain .perg export should copy exact SQLite bytes"
            );
            let conn_plain =
                pack_schema::open_readonly(&out_from_plain, 512).expect("open exported plain db");
            let plain_count: i64 = conn_plain
                .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
                .expect("query plain documents count");
            assert_eq!(plain_count, 4);
            drop(conn_plain);

            // 3. Rejects input == output without corrupting the input file.
            let same_err = run_export_sqlite(ExportSqliteArgs {
                input: plain_perg.clone(),
                output: plain_perg.clone(),
            })
            .expect_err("export-sqlite must reject input == output");
            assert!(same_err.to_string().contains("same file"));
            assert!(
                verify_pack(&plain_perg)
                    .expect("input must stay intact")
                    .is_ok()
            );

            // 4. Rejects invalid / non-.perg input without creating output.
            let garbage = scratch.0.join("garbage.perg");
            let garbage_out = scratch.0.join("garbage.sqlite");
            fs::write(&garbage, b"not a sqlite or perg file").expect("write garbage");
            assert!(
                run_export_sqlite(ExportSqliteArgs {
                    input: garbage,
                    output: garbage_out.clone(),
                })
                .is_err()
            );
            assert!(!garbage_out.exists());

            // 5. Rejects directory as --output.
            assert!(
                run_export_sqlite(ExportSqliteArgs {
                    input: plain_perg,
                    output: scratch.0.clone(),
                })
                .is_err()
            );
        }
    }

    #[test]
    fn config_show_redacts_admin_token_while_preserving_other_fields() {
        let mut cfg = Config {
            profile: HardwareProfile::Pi4,
            ..Config::default()
        };
        cfg.server.bind = "127.0.0.1".to_owned();
        cfg.server.port = 9091;
        cfg.server.admin_token = Some("super-secret-admin-token-98765".to_owned());
        cfg.storage.packs_dir = PathBuf::from("/mnt/pergamon/packs");

        let rendered = format_resolved_config(&cfg).expect("format resolved config");
        assert!(
            !rendered.contains("super-secret-admin-token-98765"),
            "admin_token secret must never appear in config show output:\n{rendered}"
        );
        assert!(
            rendered.contains("admin_token = \"<redacted>\""),
            "expected redacted placeholder in output:\n{rendered}"
        );
        assert!(rendered.contains("# Effective hardware profile: pi4"));
        assert!(rendered.contains("bind = \"127.0.0.1\""));
        assert!(rendered.contains("port = 9091"));
        assert!(rendered.contains("/mnt/pergamon/packs"));

        // When no admin_token is configured, no placeholder should be emitted.
        cfg.server.admin_token = None;
        let rendered_no_secret =
            format_resolved_config(&cfg).expect("format resolved config without token");
        assert!(!rendered_no_secret.contains("admin_token"));
    }

    #[test]
    fn parses_build_vec_defaults_and_flags() {
        let cli = Cli::try_parse_from([
            "pergamon",
            "build-vec",
            "--pack",
            "/mnt/packs/survival.perg",
            "--endpoint",
            "http://127.0.0.1:11434",
            "--model",
            "bge-small-en-v1.5",
        ])
        .expect("parse build-vec defaults");

        match cli.command {
            Commands::BuildVec(args) => {
                assert_eq!(args.pack, PathBuf::from("/mnt/packs/survival.perg"));
                assert_eq!(args.output, None);
                assert_eq!(args.endpoint, "http://127.0.0.1:11434");
                assert_eq!(args.model, "bge-small-en-v1.5");
                assert_eq!(args.chunk_words, 180);
                assert_eq!(args.batch_size, 16);
            }
            other => panic!("expected BuildVec, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "pergamon",
            "build-vec",
            "--pack",
            "/mnt/packs/survival.perg",
            "--output",
            "/tmp/custom.perg-vec",
            "--endpoint",
            "http://127.0.0.1:8081",
            "--model",
            "nomic-embed-text",
            "--chunk-words",
            "120",
            "--batch-size",
            "8",
        ])
        .expect("parse build-vec all flags");

        match cli.command {
            Commands::BuildVec(args) => {
                assert_eq!(args.output, Some(PathBuf::from("/tmp/custom.perg-vec")));
                assert_eq!(args.chunk_words, 120);
                assert_eq!(args.batch_size, 8);
            }
            other => panic!("expected BuildVec, got {other:?}"),
        }
    }

    #[test]
    fn default_vec_output_path_handles_perg_and_other_extensions() {
        assert_eq!(
            default_vec_output_path(Path::new("/mnt/packs/medical.perg")),
            PathBuf::from("/mnt/packs/medical.perg-vec")
        );
        assert_eq!(
            default_vec_output_path(Path::new("/mnt/packs/en.wiki.perg")),
            PathBuf::from("/mnt/packs/en.wiki.perg-vec")
        );
        assert_eq!(
            default_vec_output_path(Path::new("/mnt/packs/custom.archive")),
            PathBuf::from("/mnt/packs/custom.archive.perg-vec")
        );
        assert_eq!(
            default_vec_output_path(Path::new("/mnt/packs/noext")),
            PathBuf::from("/mnt/packs/noext.perg-vec")
        );
        assert_eq!(
            default_vec_output_path(Path::new("/tmp/my.dir/pack")),
            PathBuf::from("/tmp/my.dir/pack.perg-vec")
        );
        assert_eq!(
            default_vec_output_path(Path::new("/tmp/my.dir/foo.PERG")),
            PathBuf::from("/tmp/my.dir/foo.perg-vec")
        );
        assert_eq!(
            default_vec_output_path(Path::new("/mnt/packs/medical.perg.zdb")),
            PathBuf::from("/mnt/packs/medical.perg-vec")
        );
        assert_eq!(
            default_vec_output_path(Path::new("/tmp/my.dir/foo.PERG.ZDB")),
            PathBuf::from("/tmp/my.dir/foo.perg-vec")
        );
    }

    #[test]
    fn chunk_text_respects_word_and_char_caps() {
        assert!(chunk_text("   \n\t  ", 10).is_empty());

        let words: Vec<String> = (1..=25).map(|i| format!("word{i}")).collect();
        let chunks = chunk_text(&words.join(" "), 10);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].split_whitespace().count(), 10);
        assert_eq!(chunks[1].split_whitespace().count(), 10);
        assert_eq!(chunks[2].split_whitespace().count(), 5);

        let giant_token = "x".repeat(10_000);
        let capped = chunk_text(&format!("prefix {giant_token} suffix"), 10);
        assert!(!capped.is_empty());
        for c in &capped {
            assert!(c.chars().count() <= MAX_VEC_CHUNK_CHARS);
            for tok in c.split_whitespace() {
                assert!(tok.chars().count() <= MAX_VEC_TOKEN_CHARS);
            }
        }

        let emoji_token = "🔥".repeat(200);
        let cjk_token = "中文".repeat(200);
        let utf8_chunks = chunk_text(&format!("{emoji_token} {cjk_token}"), 10);
        assert!(!utf8_chunks.is_empty());
        for c in &utf8_chunks {
            assert!(c.chars().count() <= MAX_VEC_CHUNK_CHARS);
            for tok in c.split_whitespace() {
                assert_eq!(tok.chars().count(), MAX_VEC_TOKEN_CHARS);
            }
        }
    }

    #[test]
    fn validate_embedding_vec_rejects_bad_dims_and_non_finite() {
        assert!(validate_embedding_vec(1, 0, &[], None).is_err());
        assert!(validate_embedding_vec(1, 0, &vec![0.1; MAX_DIM + 1], None).is_err());
        assert!(validate_embedding_vec(1, 0, &[0.1, 0.2, 0.3], Some(4)).is_err());
        assert!(validate_embedding_vec(1, 0, &[0.1, f32::NAN, 0.3], Some(3)).is_err());
        assert!(validate_embedding_vec(1, 0, &[0.1, f32::INFINITY, 0.3], Some(3)).is_err());
        assert!(validate_embedding_vec(1, 0, &[0.1, f32::NEG_INFINITY, 0.3], Some(3)).is_err());
        let zero_err = validate_embedding_vec(1, 0, &[0.0, 0.0, 0.0, 0.0], Some(4))
            .expect_err("all-zero vector must be rejected");
        assert!(zero_err.to_string().contains("zero norm"));
        let subnormal_err =
            validate_embedding_vec(1, 0, &[f32::MIN_POSITIVE * 1e-10, 0.0, 0.0, 0.0], Some(4))
                .expect_err("subnormal-to-zero vector must be rejected");
        assert!(subnormal_err.to_string().contains("zero norm"));
        assert_eq!(
            validate_embedding_vec(1, 0, &[0.1, -0.2, 0.3, 0.0], Some(4)).expect("valid vec"),
            4
        );
    }

    mod build_vec_e2e_tests {
        use super::super::*;
        use pergamon_core::pack::types::{ContentFormat, DocType, DocumentInput, PackMetaInput};
        use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
        use std::fs;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Mutex;

        static E2E_COUNTER: AtomicU64 = AtomicU64::new(0);

        struct Scratch(PathBuf);

        impl Scratch {
            fn new(name: &str) -> Self {
                let seq = E2E_COUNTER.fetch_add(1, Ordering::Relaxed);
                let dir = std::env::temp_dir().join(format!(
                    "pergamon_cli_build_vec_{name}_{}_{seq}",
                    std::process::id()
                ));
                fs::create_dir_all(&dir).expect("create scratch dir");
                Self(dir)
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn build_sample_pack(path: &Path) {
            let meta = PackMetaInput {
                pack_id: "vec-e2e-pack".to_owned(),
                title: "Vector E2E Pack".to_owned(),
                description: "Fixture pack for build-vec end-to-end testing".to_owned(),
                source_url: "https://example.org/vec-e2e".to_owned(),
                license: "CC0-1.0".to_owned(),
                language: "en".to_owned(),
                media_tier: MediaTier::Text,
                created_at: "2026-12-13T00:00:00Z".to_owned(),
            };
            let config = SolidBlockConfig {
                train_dict: false,
                ..SolidBlockConfig::default()
            };
            let mut writer = PackWriter::create(path, meta, config).expect("create pack");

            writer.add_document(DocumentInput {
                slug: "water-purification".to_owned(),
                parent_slug: None,
                doc_type: DocType::Article,
                title: "Water Purification".to_owned(),
                subtitle: None,
                author: None,
                published_year: None,
                language: "en".to_owned(),
                summary: Some("Boiling and filtering water.".to_owned()),
                content_format: ContentFormat::Html,
                body: b"<article><h1>Water Purification</h1><script>evil()</script><p>Boil murky water vigorously and pass through a ceramic filter before drinking.</p></article>".to_vec(),
                plain_text: "Water Purification Boil murky water vigorously and pass through a ceramic filter before drinking.".to_owned(),
                toc_json: None,
                metadata_json: None,
                word_count: 14,
                taxonomy: vec!["water".to_owned()],
            });

            // Long enough to split into 2 chunks when --chunk-words 12 is used.
            writer.add_document(DocumentInput {
                slug: "solar-battery-sizing".to_owned(),
                parent_slug: None,
                doc_type: DocType::Manual,
                title: "Solar Battery Sizing".to_owned(),
                subtitle: None,
                author: None,
                published_year: None,
                language: "en".to_owned(),
                summary: Some("Off-grid photovoltaic storage.".to_owned()),
                content_format: ContentFormat::Markdown,
                body: b"Solar photovoltaic arrays charge off-grid lithium iron phosphate battery banks during daylight hours. Calculate daily watt-hour load carefully and size the charge controller for peak solar current.".to_vec(),
                plain_text: "Solar photovoltaic arrays charge off-grid lithium iron phosphate battery banks during daylight hours. Calculate daily watt-hour load carefully and size the charge controller for peak solar current.".to_owned(),
                toc_json: None,
                metadata_json: None,
                word_count: 27,
                taxonomy: vec!["energy/solar-wind".to_owned()],
            });

            writer.add_document(DocumentInput {
                slug: "emergency-splinting".to_owned(),
                parent_slug: None,
                doc_type: DocType::Article,
                title: "Emergency Splinting".to_owned(),
                subtitle: None,
                author: None,
                published_year: None,
                language: "en".to_owned(),
                summary: Some("Immobilizing fractures.".to_owned()),
                content_format: ContentFormat::Html,
                body: b"<article><p>Pad the rigid splint well and immobilize the fracture above and below the injured joint.</p></article>".to_vec(),
                plain_text: "Emergency Splinting Pad the rigid splint well and immobilize the fracture above and below the injured joint.".to_owned(),
                toc_json: None,
                metadata_json: None,
                word_count: 18,
                taxonomy: vec!["medicine".to_owned()],
            });

            writer.finish().expect("finish pack");
        }

        fn parse_json_string(bytes: &[u8], start: usize) -> Option<(String, usize)> {
            if bytes.get(start) != Some(&b'"') {
                return None;
            }
            let mut out = String::new();
            let mut i = start + 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => return Some((out, i + 1)),
                    b'\\' => {
                        i += 1;
                        let esc = *bytes.get(i)?;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            _ => out.push(esc as char),
                        }
                        i += 1;
                    }
                    _ => {
                        let rest = std::str::from_utf8(&bytes[i..]).ok()?;
                        let ch = rest.chars().next()?;
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            None
        }

        fn parse_embeddings_request(body: &str) -> (String, Vec<String>) {
            let bytes = body.as_bytes();
            let model_key = body.find("\"model\":").expect("model field in request");
            let mut pos = model_key + "\"model\":".len();
            while bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
                pos += 1;
            }
            let (model, _) = parse_json_string(bytes, pos).expect("parse model string");

            let input_key = body.find("\"input\":").expect("input field in request");
            let mut ipos = input_key + "\"input\":".len();
            while bytes.get(ipos).is_some_and(u8::is_ascii_whitespace) {
                ipos += 1;
            }
            assert_eq!(bytes.get(ipos), Some(&b'['), "expected input JSON array");
            ipos += 1;

            let mut inputs = Vec::new();
            loop {
                while bytes
                    .get(ipos)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b',')
                {
                    ipos += 1;
                }
                if bytes.get(ipos) == Some(&b']') {
                    break;
                }
                let (s, next) = parse_json_string(bytes, ipos).expect("parse input item");
                inputs.push(s);
                ipos = next;
            }

            (model, inputs)
        }

        async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String, String) {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut tmp).await.expect("read request");
                assert!(n > 0, "unexpected EOF while reading HTTP headers");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
            };
            let head_str = std::str::from_utf8(&buf[..header_end]).expect("utf8 headers");
            let mut lines = head_str.lines();
            let req_line = lines.next().expect("request line");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().expect("method").to_owned();
            let path = parts.next().expect("path").to_owned();

            let mut content_len = 0usize;
            for line in lines {
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().expect("parse content-length");
                }
            }

            let body_start = header_end + 4;
            while buf.len() < body_start + content_len {
                let n = stream.read(&mut tmp).await.expect("read body");
                assert!(n > 0, "unexpected EOF while reading HTTP body");
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = String::from_utf8(buf[body_start..body_start + content_len].to_vec())
                .expect("utf8");
            (method, path, body)
        }

        fn deterministic_vector_for_chunk(text: &str) -> [f32; 4] {
            let lower = text.to_ascii_lowercase();
            if lower.contains("solar")
                || lower.contains("battery")
                || lower.contains("photovoltaic")
            {
                [0.95, 0.05, 0.0, 0.0]
            } else if lower.contains("water") || lower.contains("boil") || lower.contains("filter")
            {
                [0.05, 0.95, 0.0, 0.0]
            } else if lower.contains("splint")
                || lower.contains("fracture")
                || lower.contains("joint")
            {
                [0.0, 0.0, 0.95, 0.05]
            } else {
                [0.0, 0.0, 0.05, 0.95]
            }
        }

        #[tokio::test]
        async fn build_vec_end_to_end_against_mock_embeddings_server() {
            let scratch = Scratch::new("success");
            let pack_path = scratch.0.join("field-manual.perg");
            build_sample_pack(&pack_path);

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock embeddings server");
            let addr = listener.local_addr().expect("mock addr");

            let observed_requests =
                Arc::new(Mutex::new(Vec::<(String, String, String, usize)>::new()));
            let observed_bg = Arc::clone(&observed_requests);

            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let (method, path, body) = read_http_request(&mut stream).await;
                    let (model, inputs) = parse_embeddings_request(&body);
                    observed_bg.lock().await.push((
                        method.clone(),
                        path.clone(),
                        model.clone(),
                        inputs.len(),
                    ));

                    let mut data_items = Vec::with_capacity(inputs.len());
                    for (idx, chunk) in inputs.iter().enumerate() {
                        assert!(
                            !chunk.contains("evil()"),
                            "script tag contents must be stripped before embedding: {chunk}"
                        );
                        let v = deterministic_vector_for_chunk(chunk);
                        data_items.push(format!(
                            r#"{{"index":{idx},"embedding":[{},{},{},{}]}}"#,
                            v[0], v[1], v[2], v[3]
                        ));
                    }
                    let resp_body = format!(
                        r#"{{"object":"list","model":"{model}","data":[{}]}}"#,
                        data_items.join(",")
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("write response");
                    let _ = stream.shutdown().await;
                }
            });

            let args = BuildVecArgs {
                pack: pack_path.clone(),
                output: None,
                endpoint: format!("http://{addr}"),
                model: "bge-small-en-v1.5".to_owned(),
                chunk_words: 12,
                batch_size: 2,
            };

            let report = build_vec_sidecar(&args)
                .await
                .expect("build-vec should succeed end-to-end");
            server.abort();

            let expected_output = pack_path.with_extension("perg-vec");
            assert_eq!(report.output_path, expected_output);
            assert_eq!(report.pack_id, "vec-e2e-pack");
            assert_eq!(report.model, "bge-small-en-v1.5");
            assert_eq!(report.dim, 4);
            assert_eq!(report.docs_indexed, 3);
            assert!(
                report.chunks_written >= 5,
                "expected multi-chunk splitting across 3 docs, got {}",
                report.chunks_written
            );

            let reqs = observed_requests.lock().await;
            assert!(
                reqs.len() >= 3,
                "expected multiple batched HTTP requests with batch_size=2, got {}",
                reqs.len()
            );
            for (method, path, model, batch_len) in reqs.iter() {
                assert_eq!(method, "POST");
                assert_eq!(path, "/v1/embeddings");
                assert_eq!(model, "bge-small-en-v1.5");
                assert!(*batch_len >= 1 && *batch_len <= 2);
            }

            let sidecar = VecSidecarReader::open(&expected_output).expect("open built .perg-vec");
            assert!(sidecar.matches_model("bge-small-en-v1.5"));
            assert!(sidecar.matches_model("BGE-SMALL-EN-V1.5.gguf"));
            assert!(sidecar.matches_model("bge-small-en-v1.5:latest"));
            assert_eq!(sidecar.dim(), 4);
            assert_eq!(sidecar.len(), report.chunks_written);

            let pack_reader = PackReader::open(&pack_path, 1024, 4).expect("open pack");
            let solar_doc = pack_reader
                .get_document_by_slug("solar-battery-sizing")
                .expect("solar doc");
            let water_doc = pack_reader
                .get_document_by_slug("water-purification")
                .expect("water doc");
            let splint_doc = pack_reader
                .get_document_by_slug("emergency-splinting")
                .expect("splint doc");

            let solar_hits = sidecar.search(&[0.98, 0.02, 0.0, 0.0], 1);
            assert_eq!(solar_hits.len(), 1);
            assert_eq!(solar_hits[0].doc_id, solar_doc.doc_id);

            let water_hits = sidecar.search(&[0.02, 0.98, 0.0, 0.0], 1);
            assert_eq!(water_hits.len(), 1);
            assert_eq!(water_hits[0].doc_id, water_doc.doc_id);

            let splint_hits = sidecar.search(&[0.0, 0.0, 0.98, 0.02], 1);
            assert_eq!(splint_hits.len(), 1);
            assert_eq!(splint_hits[0].doc_id, splint_doc.doc_id);
        }

        #[tokio::test]
        async fn build_vec_rejects_invalid_flags_and_dimension_mismatch() {
            let scratch = Scratch::new("errors");
            let pack_path = scratch.0.join("sample.perg");
            build_sample_pack(&pack_path);

            let bad_chunk = BuildVecArgs {
                pack: pack_path.clone(),
                output: None,
                endpoint: "http://127.0.0.1:11434".to_owned(),
                model: "bge-small-en-v1.5".to_owned(),
                chunk_words: 0,
                batch_size: 16,
            };
            assert!(build_vec_sidecar(&bad_chunk).await.is_err());

            let bad_batch = BuildVecArgs {
                chunk_words: 180,
                batch_size: 0,
                ..bad_chunk.clone()
            };
            assert!(build_vec_sidecar(&bad_batch).await.is_err());

            let bad_scheme = BuildVecArgs {
                chunk_words: 180,
                batch_size: 16,
                endpoint: "https://127.0.0.1:11434".to_owned(),
                ..bad_chunk.clone()
            };
            let scheme_err = build_vec_sidecar(&bad_scheme)
                .await
                .expect_err("non-http endpoint must fail Config::validate");
            assert!(scheme_err.to_string().contains("http://"));

            // Spin up a server whose second batch returns mismatched vector dimensions.
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
            let addr = listener.local_addr().expect("addr");
            let batch_counter = Arc::new(AtomicUsize::new(0));
            let batch_bg = Arc::clone(&batch_counter);
            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let (_method, _path, body) = read_http_request(&mut stream).await;
                    let (model, inputs) = parse_embeddings_request(&body);
                    let call_num = batch_bg.fetch_add(1, Ordering::Relaxed);
                    let vec_json = if call_num == 0 {
                        "[1.0, 0.0, 0.0, 0.0]"
                    } else {
                        "[1.0, 0.0]"
                    };
                    let items: Vec<String> = (0..inputs.len())
                        .map(|idx| format!(r#"{{"index":{idx},"embedding":{vec_json}}}"#))
                        .collect();
                    let resp_body = format!(
                        r#"{{"object":"list","model":"{model}","data":[{}]}}"#,
                        items.join(",")
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });

            let out_path = scratch.0.join("should-not-exist.perg-vec");
            let mismatch_args = BuildVecArgs {
                pack: pack_path,
                output: Some(out_path.clone()),
                endpoint: format!("http://{addr}"),
                model: "bge-small-en-v1.5".to_owned(),
                chunk_words: 12,
                batch_size: 1,
            };

            let err = build_vec_sidecar(&mismatch_args)
                .await
                .expect_err("dimension mismatch must fail");
            server.abort();
            assert!(
                err.to_string().contains("dimension mismatch"),
                "unexpected error: {err}"
            );
            assert!(
                !out_path.exists(),
                "failed build-vec must not leave partial .perg-vec on disk"
            );
        }

        #[tokio::test]
        async fn build_vec_rejects_empty_pack_dir_output_model_mismatch_and_zero_norm() {
            let scratch = Scratch::new("edge_cases");

            // 1. Upfront validation rejects empty normalized --model, >u16::MAX --model, and dir --output.
            let sample_pack = scratch.0.join("sample.perg");
            build_sample_pack(&sample_pack);
            let out_dir = scratch.0.join("existing-dir");
            fs::create_dir_all(&out_dir).expect("create output dir");

            let bad_norm_model = BuildVecArgs {
                pack: sample_pack.clone(),
                output: None,
                endpoint: "http://127.0.0.1:11434".to_owned(),
                model: ".gguf".to_owned(),
                chunk_words: 180,
                batch_size: 16,
            };
            let err = build_vec_sidecar(&bad_norm_model)
                .await
                .expect_err("empty normalized model must fail");
            assert!(err.to_string().contains("normalized model identifier"));

            let huge_model = BuildVecArgs {
                model: "a".repeat(usize::from(u16::MAX) + 1),
                ..bad_norm_model.clone()
            };
            let err = build_vec_sidecar(&huge_model)
                .await
                .expect_err("oversized model must fail");
            assert!(err.to_string().contains("exceeds maximum length"));

            let dir_output = BuildVecArgs {
                model: "bge-small-en-v1.5".to_owned(),
                output: Some(out_dir),
                ..bad_norm_model.clone()
            };
            let err = build_vec_sidecar(&dir_output)
                .await
                .expect_err("directory --output must fail upfront");
            assert!(err.to_string().contains("is a directory"));

            // 2. Empty pack (0 docs) fails cleanly without writing a sidecar.
            let empty_pack = scratch.0.join("empty.perg");
            let meta = PackMetaInput {
                pack_id: "empty-pack".to_owned(),
                title: "Empty Pack".to_owned(),
                description: String::new(),
                source_url: String::new(),
                license: "CC0-1.0".to_owned(),
                language: "en".to_owned(),
                media_tier: MediaTier::Text,
                created_at: "2026-12-13T00:00:00Z".to_owned(),
            };
            let writer = PackWriter::create(
                &empty_pack,
                meta,
                SolidBlockConfig {
                    train_dict: false,
                    ..SolidBlockConfig::default()
                },
            )
            .expect("create empty pack");
            writer.finish().expect("finish empty pack");

            let empty_out = scratch.0.join("empty.perg-vec");
            let empty_args = BuildVecArgs {
                pack: empty_pack,
                output: Some(empty_out.clone()),
                endpoint: "http://127.0.0.1:11434".to_owned(),
                model: "bge-small-en-v1.5".to_owned(),
                chunk_words: 180,
                batch_size: 16,
            };
            let err = build_vec_sidecar(&empty_args)
                .await
                .expect_err("empty pack must fail");
            assert!(err.to_string().contains("no indexable text chunks"));
            assert!(!empty_out.exists());

            // 3. Server returning a mismatched "model" field fails immediately.
            let listener_model = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
            let addr_model = listener_model.local_addr().expect("addr");
            let server_model = tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener_model.accept().await {
                    let (_m, _p, body) = read_http_request(&mut stream).await;
                    let (_req_model, inputs) = parse_embeddings_request(&body);
                    let items: Vec<String> = (0..inputs.len())
                        .map(|idx| format!(r#"{{"index":{idx},"embedding":[1.0, 0.0, 0.0, 0.0]}}"#))
                        .collect();
                    let resp_body = format!(
                        r#"{{"object":"list","model":"totally-different-model","data":[{}]}}"#,
                        items.join(",")
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });

            let mismatch_out = scratch.0.join("model-mismatch.perg-vec");
            let mismatch_args = BuildVecArgs {
                pack: sample_pack.clone(),
                output: Some(mismatch_out.clone()),
                endpoint: format!("http://{addr_model}"),
                model: "bge-small-en-v1.5".to_owned(),
                chunk_words: 180,
                batch_size: 16,
            };
            let err = build_vec_sidecar(&mismatch_args)
                .await
                .expect_err("mismatched server model must fail");
            server_model.abort();
            assert!(
                err.to_string().contains("does not match requested --model"),
                "unexpected error: {err}"
            );
            assert!(!mismatch_out.exists());

            // 4. Server returning a zero-norm vector fails cleanly without writing a sidecar.
            let listener_zero = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
            let addr_zero = listener_zero.local_addr().expect("addr");
            let server_zero = tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener_zero.accept().await {
                    let (_m, _p, body) = read_http_request(&mut stream).await;
                    let (req_model, inputs) = parse_embeddings_request(&body);
                    let items: Vec<String> = (0..inputs.len())
                        .map(|idx| format!(r#"{{"index":{idx},"embedding":[0.0, 0.0, 0.0, 0.0]}}"#))
                        .collect();
                    let resp_body = format!(
                        r#"{{"object":"list","model":"{req_model}","data":[{}]}}"#,
                        items.join(",")
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });

            let zero_out = scratch.0.join("zero-norm.perg-vec");
            let zero_args = BuildVecArgs {
                pack: sample_pack,
                output: Some(zero_out.clone()),
                endpoint: format!("http://{addr_zero}"),
                model: "bge-small-en-v1.5".to_owned(),
                chunk_words: 180,
                batch_size: 16,
            };
            let err = build_vec_sidecar(&zero_args)
                .await
                .expect_err("zero-norm vector must fail");
            server_zero.abort();
            assert!(
                err.to_string().contains("zero norm"),
                "unexpected error: {err}"
            );
            assert!(!zero_out.exists());
        }
    }

    #[test]
    fn parses_auto_profile_keeper_plan_and_index_mode_flags() {
        let serve_cli =
            Cli::try_parse_from(["pergamon", "serve", "--profile", "auto"]).expect("parse serve");
        match serve_cli.command {
            Commands::Serve(args) => {
                assert_eq!(args.overrides.profile, Some(HardwareProfile::Auto));
            }
            other => panic!("expected Serve, got {other:?}"),
        }

        let cfg_cli = Cli::try_parse_from([
            "pergamon",
            "config",
            "show",
            "--profile",
            "auto",
            "--format",
            "env",
        ])
        .expect("parse config show --profile auto --format env");
        match cfg_cli.command {
            Commands::Config {
                action: ConfigAction::Show(args),
            } => {
                assert_eq!(args.overrides.profile, Some(HardwareProfile::Auto));
                assert_eq!(args.format, ConfigShowFormat::Env);
            }
            other => panic!("expected Config::Show, got {other:?}"),
        }

        let kp_cli = Cli::try_parse_from([
            "pergamon",
            "keeper-plan",
            "--models",
            "/tmp/x",
            "--profile",
            "auto",
            "--mem-mib",
            "16384",
            "--format",
            "env",
        ])
        .expect("parse keeper-plan");
        match kp_cli.command {
            Commands::KeeperPlan(args) => {
                assert_eq!(args.models, PathBuf::from("/tmp/x"));
                assert_eq!(args.profile, HardwareProfile::Auto);
                assert_eq!(args.mem_mib, Some(16384));
                assert_eq!(args.format, KeeperPlanFormat::Env);
            }
            other => panic!("expected KeeperPlan, got {other:?}"),
        }

        let build_cli = Cli::try_parse_from([
            "pergamon",
            "build",
            "folder",
            "--input",
            "/tmp/src",
            "--output",
            "/tmp/out.perg",
            "--pack-id",
            "kw-pack",
            "--title",
            "KW Pack",
            "--index-mode",
            "keywords",
        ])
        .expect("parse build folder --index-mode keywords");
        match build_cli.command {
            Commands::Build {
                source: BuildSource::Folder(args),
            } => {
                assert_eq!(args.index_mode, IndexMode::Keywords);
                let cfg = args.resolve_solid_block_config().expect("resolve config");
                assert_eq!(cfg.index_mode, IndexMode::Keywords);
            }
            other => panic!("expected Build::Folder, got {other:?}"),
        }

        let repack_cli = Cli::try_parse_from([
            "pergamon",
            "repack",
            "--input",
            "/tmp/in.perg",
            "--output",
            "/tmp/out.perg",
            "--index-mode",
            "metadata",
        ])
        .expect("parse repack --index-mode metadata");
        match repack_cli.command {
            Commands::Repack(args) => {
                assert_eq!(args.index_mode, IndexMode::Metadata);
            }
            other => panic!("expected Repack, got {other:?}"),
        }
    }

    #[test]
    fn config_show_formats_toml_comments_and_env() {
        let mut cfg = Config {
            profile: HardwareProfile::Auto,
            ..Config::default()
        };
        let hw = pergamon_core::config::DetectedHardware {
            mem_total_mib: 4096,
            cpu_count: 4,
        };
        let res = cfg
            .resolve_auto_profile_with(Some(hw))
            .expect("auto resolves");
        assert_eq!(res.resolved_profile, HardwareProfile::Pi4);

        let toml_out = format_config_output(&cfg, ConfigShowFormat::Toml).expect("toml output");
        assert!(toml_out.contains("# resolved_profile = pi4\n"));
        assert!(toml_out.contains("# memory_high = 192M\n"));
        assert!(toml_out.contains("# memory_max = 256M\n"));
        assert!(toml_out.contains("# effective_worker_threads = 4\n"));

        let env_out = format_config_output(&cfg, ConfigShowFormat::Env).expect("env output");
        assert_eq!(
            env_out,
            "PERGAMON_PROFILE=pi4\nPERGAMON_MEMORY_HIGH=192M\nPERGAMON_MEMORY_MAX=256M\nPERGAMON_WORKER_THREADS=4\n"
        );
    }

    #[test]
    fn keeper_plan_resolves_budgets_and_formats_text_env_json() {
        let mut dir_path = std::env::temp_dir();
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        dir_path.push(format!(
            "pergamon-cli-keeper-plan-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir_path).expect("create temp models dir");

        let mut gguf = Vec::with_capacity(24);
        gguf.extend_from_slice(b"GGUF");
        gguf.extend_from_slice(&3u32.to_le_bytes());
        gguf.extend_from_slice(&16u64.to_le_bytes());
        gguf.extend_from_slice(&4u64.to_le_bytes());
        std::fs::write(dir_path.join("qwen2.5-1.5b-q4.gguf"), &gguf).expect("write chat gguf");
        std::fs::write(
            dir_path.join("qwen2.5-1.5b-q4.toml"),
            r#"
name = "Qwen 2.5 1.5B"
tier = "tier2"
role = "chat"
ram_mb = 1600
recommended_flags = "llama-server -m 'qwen2.5-1.5b-q4.gguf' -c 4096 -t 4"
"#,
        )
        .expect("write chat manifest");

        // 2048 MiB -> Pi4 profile, RAM budget 512 MiB -> Tier 0 (insufficient RAM)
        let args_2048 = KeeperPlanArgs {
            models: dir_path.clone(),
            profile: HardwareProfile::Auto,
            mem_mib: Some(2048),
            format: KeeperPlanFormat::Env,
        };
        let (prof_2048, plan_2048) = compute_keeper_plan(&args_2048).expect("plan 2048");
        assert_eq!(prof_2048, HardwareProfile::Pi4);
        assert_eq!(plan_2048.tier, KeeperTier::Tier0);
        let env_2048 = format_keeper_plan(prof_2048, &plan_2048, KeeperPlanFormat::Env);
        assert!(env_2048.contains("KEEPER_TIER=tier0\n"));
        assert!(env_2048.contains("KEEPER_CHAT_MODEL=\n"));
        assert!(env_2048.contains("KEEPER_CHAT_FLAGS=\n"));

        // 8192 MiB -> Pi5 profile, RAM budget 6656 MiB -> Tier 2
        let args_8192 = KeeperPlanArgs {
            models: dir_path.clone(),
            profile: HardwareProfile::Auto,
            mem_mib: Some(8192),
            format: KeeperPlanFormat::Text,
        };
        let (prof_8192, plan_8192) = compute_keeper_plan(&args_8192).expect("plan 8192");
        assert_eq!(prof_8192, HardwareProfile::Pi5);
        assert_eq!(plan_8192.tier, KeeperTier::Tier2);
        let text_8192 = format_keeper_plan(prof_8192, &plan_8192, KeeperPlanFormat::Text);
        assert!(text_8192.contains("Effective tier: tier2\n"));
        assert!(text_8192.contains("Chat model: qwen2.5-1.5b-q4.gguf\n"));

        // 16384 MiB -> Desktop profile, still capped at Tier 2 by compact model
        let args_16384 = KeeperPlanArgs {
            models: dir_path.clone(),
            profile: HardwareProfile::Auto,
            mem_mib: Some(16384),
            format: KeeperPlanFormat::Json,
        };
        let (prof_16384, plan_16384) = compute_keeper_plan(&args_16384).expect("plan 16384");
        assert_eq!(prof_16384, HardwareProfile::Desktop);
        assert_eq!(plan_16384.tier, KeeperTier::Tier2);
        let env_16384 = format_keeper_plan(prof_16384, &plan_16384, KeeperPlanFormat::Env);
        assert!(env_16384.contains("KEEPER_TIER=tier2\n"));
        assert!(env_16384.contains("KEEPER_CHAT_MODEL=qwen2.5-1.5b-q4.gguf\n"));
        assert!(
            env_16384.contains(
                "KEEPER_CHAT_FLAGS=llama-server -m 'qwen2.5-1.5b-q4.gguf' -c 4096 -t 4\n"
            )
        );
        let json_16384 = format_keeper_plan(prof_16384, &plan_16384, KeeperPlanFormat::Json);
        assert!(json_16384.contains("\"tier\": \"tier2\""));
        assert!(json_16384.contains("\"filename\": \"qwen2.5-1.5b-q4.gguf\""));

        let _ = std::fs::remove_dir_all(&dir_path);
    }

    #[test]
    fn build_folder_and_repack_accept_index_mode_keywords_and_metadata() {
        let mut dir_path = std::env::temp_dir();
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        dir_path.push(format!(
            "pergamon-cli-index-mode-{}-{unique}",
            std::process::id()
        ));
        let src_dir = dir_path.join("src");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        std::fs::write(
            src_dir.join("water-filter.md"),
            "# Water Filter\n\nBoil water for one minute to purify drinking water.\n",
        )
        .expect("write markdown doc");

        let built_perg = dir_path.join("built.perg");
        let repacked_perg = dir_path.join("repacked.perg");

        build_pack(BuildSource::Folder(BuildCommonArgs {
            input: src_dir,
            output: built_perg.clone(),
            pack_id: "index-mode-test".to_owned(),
            title: "Index Mode Test".to_owned(),
            description: String::new(),
            source_url: String::new(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            compression_profile: CompressionProfile::Fast,
            fts_detail: None,
            index_mode: IndexMode::Keywords,
            zdb: false,
            no_zdb: true,
            level: None,
            no_dict: false,
            taxonomy: Vec::new(),
            max_documents: None,
        }))
        .expect("build folder with --index-mode keywords");
        assert!(built_perg.is_file());
        assert!(verify_pack(&built_perg).expect("verify built").is_ok());

        run_repack(RepackArgs {
            input: built_perg,
            target: RepackTargetArgs {
                output: Some(repacked_perg.clone()),
                in_place: false,
            },
            profile: CompressionProfile::Fast,
            fts_detail: None,
            index_mode: IndexMode::Metadata,
            zdb: false,
            no_zdb: true,
            zdb_level: DEFAULT_ZDB_LEVEL,
            zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
        })
        .expect("repack with --index-mode metadata");
        assert!(repacked_perg.is_file());
        assert!(
            verify_pack(&repacked_perg)
                .expect("verify repacked")
                .is_ok()
        );

        let _ = std::fs::remove_dir_all(&dir_path);
    }
}
