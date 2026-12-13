//! Pergamon CLI entrypoint.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use pergamon_build::builder::{BuildOptions, BuildStats};
use pergamon_build::folder::build_folder_pack;
use pergamon_build::gutenberg::build_gutenberg_pack;
use pergamon_build::manuals::build_manuals_pack;
use pergamon_build::maps::build_maps_pack;
use pergamon_build::stackexchange::build_stackexchange_pack;
use pergamon_build::video::build_video_pack;
use pergamon_build::wikipedia::build_wikipedia_pack;
use pergamon_core::config::{Config, HardwareProfile};
use pergamon_core::library::LibraryDb;
use pergamon_core::library::sync::{ExportOptions, default_source_node, peek_delta_blake3_hex};
use pergamon_core::pack::cold::{ColdCodec, pack_cold, unpack_cold};
use pergamon_core::pack::types::{MediaTier, PackMetaInput};
use pergamon_core::pack::verify::verify_pack;
use pergamon_core::pack::writer::SolidBlockConfig;
use pergamon_core::publish::{
    DEFAULT_PIECE_LENGTH, PublishOptions, generate_signing_keypair, publish_directory,
    signing_key_from_hex,
};
use tracing_subscriber::EnvFilter;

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

    /// Zstd compression level.
    #[arg(long, default_value_t = 19, value_name = "LEVEL")]
    level: i32,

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

    /// Hardware profile preset (pi-zero, pi3, pi4, pi5, desktop).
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

#[derive(Subcommand, Debug)]
enum ConfigAction {
    /// Print the resolved configuration as TOML.
    Show(ConfigOverrideArgs),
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

fn print_resolved_config(cfg: &Config) -> Result<(), Box<dyn std::error::Error>> {
    println!("# Effective hardware profile: {}", cfg.profile);
    println!(
        "# Effective worker_threads={}, sqlite_cache_kb={}, block_lru_mb={}, max_open_packs={}, keeper_tier={}",
        cfg.effective_worker_threads(),
        cfg.effective_sqlite_cache_kb(),
        cfg.effective_block_lru_mb(),
        cfg.effective_max_open_packs(),
        cfg.effective_keeper_tier(),
    );
    print!("{}", cfg.to_toml_pretty()?);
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
        if entry_path.is_file() && entry_path.extension().is_some_and(|ext| ext == "perg") {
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

fn build_pack(source: BuildSource) -> Result<(), Box<dyn std::error::Error>> {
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
    };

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
        solid_block: SolidBlockConfig {
            compression_level: args.level,
            train_dict: !args.no_dict,
            ..SolidBlockConfig::default()
        },
        media_tier: args.media_tier,
        default_taxonomy: args.taxonomy,
        max_documents: args.max_documents,
    };

    let stats: BuildStats = match kind {
        SourceKind::Folder => build_folder_pack(&args.input, &args.output, meta, options)?,
        SourceKind::Gutenberg => build_gutenberg_pack(&args.input, &args.output, meta, options)?,
        SourceKind::Wikipedia => build_wikipedia_pack(&args.input, &args.output, meta, options)?,
        SourceKind::Manuals => build_manuals_pack(&args.input, &args.output, meta, options)?,
        SourceKind::Stackexchange => {
            build_stackexchange_pack(&args.input, &args.output, meta, options)?
        }
        SourceKind::Video => build_video_pack(&args.input, &args.output, meta, options)?,
        SourceKind::Maps => build_maps_pack(&args.input, &args.output, meta, options)?,
    };

    let root: String = stats.meta.root_hash.chars().take(16).collect();
    println!(
        "Built {} (pack_id={}, docs={}, blobs={} stored / {} dropped, skipped={})",
        args.output.display(),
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

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Serve(args) => {
            let cfg = args.overrides.load_and_validate()?;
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
            ConfigAction::Show(overrides) => {
                let cfg = overrides.load_and_validate()?;
                print_resolved_config(&cfg)?;
            }
        },
        Commands::Verify { path } => verify_path(&path)?,
        Commands::Build { source } => build_pack(source)?,
        Commands::Sync { action } => run_sync(action)?,
        Commands::Publish(args) => run_publish(args)?,
        Commands::PackCold(args) => run_pack_cold(args)?,
        Commands::UnpackCold(args) => run_unpack_cold(args)?,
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
                action: ConfigAction::Show(overrides),
            } => {
                assert_eq!(overrides.profile, Some(HardwareProfile::PiZero));
                assert_eq!(overrides.config, None);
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
                assert_eq!(args.level, 19);
                assert!(!args.no_dict);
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
                assert_eq!(args.level, 9);
                assert!(args.no_dict);
                assert_eq!(args.taxonomy, vec!["medical", "water"]);
                assert_eq!(args.max_documents, Some(42));
            }
            other => panic!("expected Build::Folder, got {other:?}"),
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
    }
}
