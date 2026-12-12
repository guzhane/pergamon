//! Pergamon CLI entrypoint.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use pergamon_core::config::{Config, HardwareProfile};
use pergamon_core::pack::verify::verify_pack;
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
    Build,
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
            println!(
                "pergamon serve: HTTP server is not implemented yet (scheduled for Section 3). \
                 Resolved bind={}:{}, profile={}.",
                cfg.server.bind, cfg.server.port, cfg.profile
            );
        }
        Commands::Config { action } => match action {
            ConfigAction::Show(overrides) => {
                let cfg = overrides.load_and_validate()?;
                print_resolved_config(&cfg)?;
            }
        },
        Commands::Verify { path } => verify_path(&path)?,
        Commands::Build => {
            println!(
                "pergamon build: pack builder is not implemented yet (scheduled for Section 2)."
            );
        }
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
    fn parses_verify_and_build_stubs() {
        let verify =
            Cli::try_parse_from(["pergamon", "verify", "medical.perg"]).expect("parse verify");
        assert!(matches!(verify.command, Commands::Verify { .. }));

        let build = Cli::try_parse_from(["pergamon", "build"]).expect("parse build");
        assert!(matches!(build.command, Commands::Build));
    }

    #[test]
    fn rejects_unknown_profile() {
        let res = Cli::try_parse_from(["pergamon", "config", "show", "--profile", "pi99"]);
        assert!(res.is_err());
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
    }
}
