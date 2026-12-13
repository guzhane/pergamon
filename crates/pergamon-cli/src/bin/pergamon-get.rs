//! `pergamon-get` — Resumable HTTP/WebSeed + BitTorrent Ark manifest downloader (PGM-605).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use pergamon_core::downloader::{
    ArkManifest, DownloadOptions, DownloadStatus, FileDownloadOutcome, VerifyStatus,
    download_manifest_with_hook, verify_manifest,
};

#[derive(Parser, Debug, PartialEq, Eq)]
#[command(
    name = "pergamon-get",
    version,
    about = "Resumable HTTP/WebSeed & BitTorrent downloader for Pergamon ark-manifest.toml bundles"
)]
struct Cli {
    /// Path to the ark-manifest.toml file.
    #[arg(long, value_name = "FILE")]
    manifest: PathBuf,

    /// Destination drive or directory root (packs/, data/, models/, pergamon.toml).
    #[arg(long, value_name = "DIR")]
    dest: PathBuf,

    /// Per-request network timeout in seconds.
    #[arg(long, value_name = "SECS", default_value_t = 60)]
    timeout: u64,

    /// Skip generating <dest>/pergamon.toml after downloading.
    #[arg(long)]
    no_config: bool,

    /// Verify existing files on --dest against manifest BLAKE3 hashes without downloading.
    #[arg(long)]
    verify_only: bool,

    /// Try local BitTorrent CLI (aria2c) when torrent/magnet URLs are present before HTTP WebSeed fallback.
    #[arg(long)]
    prefer_torrent: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("pergamon-get error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<bool, Box<dyn std::error::Error>> {
    let manifest = ArkManifest::from_file(&cli.manifest)?;
    manifest.validate()?;

    println!(
        "Pergamon Ark manifest: profile={}, files={}, dest={}",
        manifest.profile,
        manifest.files.len(),
        cli.dest.display()
    );

    if cli.verify_only {
        let outcomes = verify_manifest(&manifest, &cli.dest)?;
        let mut all_ok = true;
        let mut verified = 0usize;
        let mut missing = 0usize;
        let mut corrupted = 0usize;

        for outcome in &outcomes {
            match &outcome.status {
                VerifyStatus::Verified { blake3_hex } => {
                    verified += 1;
                    println!(
                        "  [Already Verified] {} -> {} (BLAKE3 {} OK)",
                        outcome.id,
                        outcome.dest_path.display(),
                        short_hash(blake3_hex)
                    );
                }
                VerifyStatus::Missing => {
                    all_ok = false;
                    missing += 1;
                    println!(
                        "  [Missing]          {} -> {}",
                        outcome.id,
                        outcome.dest_path.display()
                    );
                }
                VerifyStatus::Corrupted { expected, actual } => {
                    all_ok = false;
                    corrupted += 1;
                    println!(
                        "  [Corrupted]        {} -> {} (expected {}, got {})",
                        outcome.id,
                        outcome.dest_path.display(),
                        short_hash(expected),
                        short_hash(actual)
                    );
                }
            }
        }

        println!(
            "Verification summary: {verified} verified, {missing} missing, {corrupted} corrupted."
        );
        return Ok(all_ok);
    }

    let opts = DownloadOptions {
        dest_dir: cli.dest.clone(),
        timeout_secs: cli.timeout,
        write_config: !cli.no_config,
        prefer_torrent_cmd: cli.prefer_torrent,
    };

    let report = download_manifest_with_hook(&manifest, &opts, print_file_outcome)?;

    let total_downloaded: u64 = report.outcomes.iter().map(|o| o.bytes_downloaded).sum();
    println!(
        "Completed {} file(s) ({} downloaded this session).",
        report.outcomes.len(),
        format_bytes(total_downloaded)
    );

    if let Some(config_path) = report.config_written {
        println!("Generated config: {}", config_path.display());
    }

    Ok(true)
}

fn print_file_outcome(outcome: &FileDownloadOutcome) {
    let hash_short = short_hash(&outcome.blake3_hex);
    match outcome.status {
        DownloadStatus::AlreadyVerified => {
            println!(
                "  [Already Verified] {} -> {} (BLAKE3 {hash_short} OK)",
                outcome.id,
                outcome.dest_path.display()
            );
        }
        DownloadStatus::Resumed => {
            println!(
                "  [Resumed]          {} -> {} (+{}, BLAKE3 {hash_short} OK)",
                outcome.id,
                outcome.dest_path.display(),
                format_bytes(outcome.bytes_downloaded)
            );
        }
        DownloadStatus::Downloaded => {
            println!(
                "  [Downloaded]       {} -> {} ({}, BLAKE3 {hash_short} OK)",
                outcome.id,
                outcome.dest_path.display(),
                format_bytes(outcome.bytes_downloaded)
            );
        }
    }
}

fn short_hash(hex: &str) -> &str {
    hex.get(..12).unwrap_or(hex)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_required_args_with_defaults() {
        let cli = Cli::try_parse_from([
            "pergamon-get",
            "--manifest",
            "ark-manifest.toml",
            "--dest",
            "/mnt/pergamon-drive",
        ])
        .expect("parse required args");

        assert_eq!(cli.manifest, PathBuf::from("ark-manifest.toml"));
        assert_eq!(cli.dest, PathBuf::from("/mnt/pergamon-drive"));
        assert_eq!(cli.timeout, 60);
        assert!(!cli.no_config);
        assert!(!cli.verify_only);
        assert!(!cli.prefer_torrent);
    }

    #[test]
    fn cli_parses_all_optional_flags() {
        let cli = Cli::try_parse_from([
            "pergamon-get",
            "--manifest",
            "/tmp/ark-manifest.toml",
            "--dest",
            "/mnt/ark",
            "--timeout",
            "120",
            "--no-config",
            "--verify-only",
            "--prefer-torrent",
        ])
        .expect("parse all flags");

        assert_eq!(cli.manifest, PathBuf::from("/tmp/ark-manifest.toml"));
        assert_eq!(cli.dest, PathBuf::from("/mnt/ark"));
        assert_eq!(cli.timeout, 120);
        assert!(cli.no_config);
        assert!(cli.verify_only);
        assert!(cli.prefer_torrent);
    }

    #[test]
    fn cli_rejects_missing_required_flags() {
        assert!(Cli::try_parse_from(["pergamon-get", "--manifest", "ark.toml"]).is_err());
        assert!(Cli::try_parse_from(["pergamon-get", "--dest", "/mnt/ark"]).is_err());
    }
}
