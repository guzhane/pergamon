//! Pergamon CLI entrypoint.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use pergamon_core::config::{Config, HardwareProfile};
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
        Commands::Verify { path } => {
            println!(
                "pergamon verify ({}): .perg verification is not implemented yet (scheduled for Section 1).",
                path.display()
            );
        }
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
}
