//! `pergamon-get` — Resumable HTTP/WebSeed + BitTorrent Ark manifest downloader (PGM-605).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use pergamon_core::downloader::{
    ArkManifest, DownloadOptions, DownloadStatus, FileDownloadOutcome, VerifyStatus,
    download_manifest_verified, verify_manifest_with_key,
};
use pergamon_core::publish::verifying_key_from_hex;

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

    /// 64-character hex Ed25519 verifying key enforcing manifest signature verification before any network call.
    #[arg(long, value_name = "HEX")]
    public_key: Option<String>,

    /// Target mount directory written into <dest>/pergamon.toml (e.g. /mnt/pergamon); defaults to portable relative paths.
    #[arg(long, value_name = "DIR")]
    target_mount: Option<PathBuf>,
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
    if let Some(mount) = cli.target_mount.as_deref()
        && (mount.as_os_str().is_empty() || mount.to_str().is_some_and(|s| s.trim().is_empty()))
    {
        return Err("invalid --target-mount: path must not be empty".into());
    }

    let expected_public_key = cli.public_key.as_deref().map(str::trim);
    if let Some(pk_hex) = expected_public_key {
        verifying_key_from_hex(pk_hex).map_err(|err| {
            format!("invalid --public-key (expected 64-character hex Ed25519 verifying key): {err}")
        })?;
    }

    let manifest = ArkManifest::from_file(&cli.manifest)?;
    manifest.validate()?;
    manifest.verify_signature(expected_public_key)?;

    println!(
        "Pergamon Ark manifest: profile={}, files={}, dest={}",
        manifest.profile,
        manifest.files.len(),
        cli.dest.display()
    );

    if cli.verify_only {
        let outcomes = verify_manifest_with_key(&manifest, &cli.dest, expected_public_key)?;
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

    let report = download_manifest_verified(
        &manifest,
        &opts,
        expected_public_key,
        cli.target_mount.as_deref(),
        print_file_outcome,
    )?;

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
    use pergamon_core::config::Config;
    use pergamon_core::downloader::{hash_file_blake3, sign_ark_manifest};
    use pergamon_core::publish::{generate_signing_keypair, signing_key_from_hex};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pergamon_get_test_{name}_{}_{seq}",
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

    struct MockHttpServer {
        url: String,
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn start(payload: Vec<u8>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http server");
            listener
                .set_nonblocking(true)
                .expect("set nonblocking listener");
            let addr = listener.local_addr().expect("mock addr");
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let hits_bg = Arc::clone(&hits);
            let stop_bg = Arc::clone(&stop);

            let handle = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            hits_bg.fetch_add(1, Ordering::SeqCst);
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 2048];
                            let _ = stream.read(&mut buf);
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&payload);
                            let _ = stream.flush();
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                url: format!("http://{addr}/packs/sample.perg"),
                hits,
                stop,
                handle: Some(handle),
            }
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn render_manifest_toml(
        url: &str,
        size_bytes: u64,
        blake3: &str,
        public_key: Option<&str>,
        signature: Option<&str>,
    ) -> String {
        let mut out = String::from("manifest_version = 1\nprofile = \"pi4\"\n");
        if let Some(pk) = public_key {
            out.push_str(&format!("catalog_public_key = \"{pk}\"\n"));
        }
        if let Some(sig) = signature {
            out.push_str(&format!("catalog_signature = \"{sig}\"\n"));
        }
        out.push_str(&format!(
            "\n[[files]]\nid = \"sample-pack\"\nkind = \"pack\"\nfilename = \"sample.perg\"\nsize_bytes = {size_bytes}\nblake3 = \"{blake3}\"\nurls = [\"{url}\"]\n"
        ));
        out
    }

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
        assert_eq!(cli.public_key, None);
        assert_eq!(cli.target_mount, None);
    }

    #[test]
    fn cli_parses_all_optional_flags() {
        let pk_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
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
            "--public-key",
            pk_hex,
            "--target-mount",
            "/mnt/pergamon",
        ])
        .expect("parse all flags");

        assert_eq!(cli.manifest, PathBuf::from("/tmp/ark-manifest.toml"));
        assert_eq!(cli.dest, PathBuf::from("/mnt/ark"));
        assert_eq!(cli.timeout, 120);
        assert!(cli.no_config);
        assert!(cli.verify_only);
        assert!(cli.prefer_torrent);
        assert_eq!(cli.public_key.as_deref(), Some(pk_hex));
        assert_eq!(cli.target_mount, Some(PathBuf::from("/mnt/pergamon")));
    }

    #[test]
    fn cli_rejects_missing_required_flags() {
        assert!(Cli::try_parse_from(["pergamon-get", "--manifest", "ark.toml"]).is_err());
        assert!(Cli::try_parse_from(["pergamon-get", "--dest", "/mnt/ark"]).is_err());
    }

    #[test]
    fn rejects_invalid_public_key_hex_cleanly() {
        let scratch = Scratch::new("bad_pk");
        let manifest_path = scratch.0.join("ark-manifest.toml");
        fs::write(&manifest_path, "manifest_version = 1\nprofile = \"pi4\"\n")
            .expect("write minimal manifest");

        let cli = Cli {
            manifest: manifest_path,
            dest: scratch.0.join("dest"),
            timeout: 10,
            no_config: false,
            verify_only: false,
            prefer_torrent: false,
            public_key: Some("not-valid-hex".to_owned()),
            target_mount: None,
        };

        let err = run(&cli).expect_err("malformed --public-key must fail");
        assert!(
            err.to_string().contains("--public-key"),
            "expected helpful --public-key error, got: {err}"
        );
    }

    #[test]
    fn rejects_unsigned_and_tampered_manifests_before_any_network_call() {
        let scratch = Scratch::new("reject_sig");
        let payload = b"pergamon-signed-pack-payload".to_vec();
        let payload_file = scratch.0.join("payload.bin");
        fs::write(&payload_file, &payload).expect("write payload");
        let blake3 = hash_file_blake3(&payload_file).expect("hash payload");

        let server = MockHttpServer::start(payload.clone());
        let kp = generate_signing_keypair();
        let signing_key = signing_key_from_hex(&kp.signing_key_hex).expect("parse signing key");

        // 1. Unsigned manifest with --public-key supplied -> rejected before network.
        let unsigned_path = scratch.0.join("unsigned.toml");
        fs::write(
            &unsigned_path,
            render_manifest_toml(&server.url, payload.len() as u64, &blake3, None, None),
        )
        .expect("write unsigned manifest");

        let cli_unsigned = Cli {
            manifest: unsigned_path.clone(),
            dest: scratch.0.join("dest-unsigned"),
            timeout: 10,
            no_config: false,
            verify_only: false,
            prefer_torrent: false,
            public_key: Some(kp.verifying_key_hex.clone()),
            target_mount: None,
        };
        let err = run(&cli_unsigned).expect_err("unsigned manifest must be rejected");
        assert!(
            err.to_string().contains("catalog_signature"),
            "unexpected error: {err}"
        );
        assert_eq!(
            server.hits(),
            0,
            "unsigned manifest must be rejected before any network request"
        );

        // 2. Signed manifest tampered after signing -> rejected with and without --public-key.
        let base_toml =
            render_manifest_toml(&server.url, payload.len() as u64, &blake3, None, None);
        let mut manifest = ArkManifest::from_toml_str(&base_toml).expect("parse base manifest");
        sign_ark_manifest(&mut manifest, &signing_key);

        let tampered_toml = render_manifest_toml(
            &server.url,
            (payload.len() as u64) + 1,
            &blake3,
            manifest.catalog_public_key.as_deref(),
            manifest.catalog_signature.as_deref(),
        );
        let tampered_path = scratch.0.join("tampered.toml");
        fs::write(&tampered_path, tampered_toml).expect("write tampered manifest");

        let cli_tampered_with_key = Cli {
            manifest: tampered_path.clone(),
            dest: scratch.0.join("dest-tampered-1"),
            timeout: 10,
            no_config: false,
            verify_only: false,
            prefer_torrent: false,
            public_key: Some(kp.verifying_key_hex.clone()),
            target_mount: None,
        };
        let err = run(&cli_tampered_with_key).expect_err("tampered manifest must fail");
        assert!(
            err.to_string().contains("signature verification failed"),
            "unexpected error: {err}"
        );
        assert_eq!(
            server.hits(),
            0,
            "tampered manifest must be rejected before any network request"
        );

        // Even when --public-key is omitted, a present catalog_signature is still verified!
        let cli_tampered_without_key = Cli {
            manifest: tampered_path.clone(),
            dest: scratch.0.join("dest-tampered-2"),
            timeout: 10,
            no_config: false,
            verify_only: false,
            prefer_torrent: false,
            public_key: None,
            target_mount: None,
        };
        assert!(
            run(&cli_tampered_without_key).is_err(),
            "tampered signed manifest must fail even without --public-key"
        );
        assert_eq!(server.hits(), 0);

        // --verify-only must also reject tampered manifests when --public-key is supplied.
        let cli_verify_tampered = Cli {
            manifest: tampered_path,
            dest: scratch.0.join("dest-tampered-3"),
            timeout: 10,
            no_config: false,
            verify_only: true,
            prefer_torrent: false,
            public_key: Some(kp.verifying_key_hex),
            target_mount: None,
        };
        assert!(run(&cli_verify_tampered).is_err());
    }

    #[test]
    fn signed_manifest_succeeds_and_writes_target_mount_or_portable_config() {
        let scratch = Scratch::new("signed_ok");
        let payload = b"verified-pergamon-ark-pack-bytes-1234567890".to_vec();
        let payload_file = scratch.0.join("payload.bin");
        fs::write(&payload_file, &payload).expect("write payload");
        let blake3 = hash_file_blake3(&payload_file).expect("hash payload");

        let server = MockHttpServer::start(payload.clone());
        let kp = generate_signing_keypair();
        let signing_key = signing_key_from_hex(&kp.signing_key_hex).expect("parse signing key");

        let base_toml =
            render_manifest_toml(&server.url, payload.len() as u64, &blake3, None, None);
        let mut manifest = ArkManifest::from_toml_str(&base_toml).expect("parse base manifest");
        sign_ark_manifest(&mut manifest, &signing_key);

        let signed_toml = render_manifest_toml(
            &server.url,
            payload.len() as u64,
            &blake3,
            manifest.catalog_public_key.as_deref(),
            manifest.catalog_signature.as_deref(),
        );
        let manifest_path = scratch.0.join("signed-ark.toml");
        fs::write(&manifest_path, signed_toml).expect("write signed manifest");

        // 1. With --public-key and --target-mount /mnt/pergamon.
        let dest_mounted = scratch.0.join("dest-mounted");
        let cli_mounted = Cli {
            manifest: manifest_path.clone(),
            dest: dest_mounted.clone(),
            timeout: 10,
            no_config: false,
            verify_only: false,
            prefer_torrent: false,
            public_key: Some(kp.verifying_key_hex.clone()),
            target_mount: Some(PathBuf::from("/mnt/pergamon")),
        };
        assert!(
            run(&cli_mounted).expect("signed download with --target-mount should succeed"),
            "expected Ok(true)"
        );
        assert_eq!(
            fs::read(dest_mounted.join("packs/sample.perg")).expect("read downloaded pack"),
            payload
        );
        let cfg_mounted =
            Config::from_file(&dest_mounted.join("pergamon.toml")).expect("parse mounted config");
        assert_eq!(
            cfg_mounted.storage.packs_dir,
            PathBuf::from("/mnt/pergamon/packs")
        );
        assert_eq!(
            cfg_mounted.storage.data_dir,
            PathBuf::from("/mnt/pergamon/data")
        );
        assert_eq!(
            cfg_mounted.storage.models_dir,
            PathBuf::from("/mnt/pergamon/models")
        );

        // --verify-only with matching --public-key confirms files on disk.
        let cli_verify = Cli {
            manifest: manifest_path.clone(),
            dest: dest_mounted,
            timeout: 10,
            no_config: false,
            verify_only: true,
            prefer_torrent: false,
            public_key: Some(kp.verifying_key_hex.clone()),
            target_mount: None,
        };
        assert!(
            run(&cli_verify).expect("verify-only with valid public key should succeed"),
            "expected all files verified"
        );

        // 2. With --public-key and omitted --target-mount -> portable ./packs, ./data, ./models.
        let dest_portable = scratch.0.join("dest-portable");
        let cli_portable = Cli {
            manifest: manifest_path,
            dest: dest_portable.clone(),
            timeout: 10,
            no_config: false,
            verify_only: false,
            prefer_torrent: false,
            public_key: Some(kp.verifying_key_hex),
            target_mount: None,
        };
        assert!(
            run(&cli_portable).expect("signed download without --target-mount should succeed"),
            "expected Ok(true)"
        );
        let cfg_portable =
            Config::from_file(&dest_portable.join("pergamon.toml")).expect("parse portable config");
        assert_eq!(cfg_portable.storage.packs_dir, PathBuf::from("./packs"));
        assert_eq!(cfg_portable.storage.data_dir, PathBuf::from("./data"));
        assert_eq!(cfg_portable.storage.models_dir, PathBuf::from("./models"));
        assert!(server.hits() >= 2);
    }

    #[test]
    fn rejects_empty_and_whitespace_target_mount_before_network() {
        let scratch = Scratch::new("empty_mount");
        let payload = b"mount-check-payload".to_vec();
        let payload_file = scratch.0.join("payload.bin");
        fs::write(&payload_file, &payload).expect("write payload");
        let blake3 = hash_file_blake3(&payload_file).expect("hash payload");

        let server = MockHttpServer::start(payload.clone());
        let manifest_path = scratch.0.join("ark.toml");
        fs::write(
            &manifest_path,
            render_manifest_toml(&server.url, payload.len() as u64, &blake3, None, None),
        )
        .expect("write manifest");

        for bad_mount in ["", "   ", "\t\n"] {
            let cli = Cli {
                manifest: manifest_path.clone(),
                dest: scratch.0.join("dest"),
                timeout: 10,
                no_config: false,
                verify_only: false,
                prefer_torrent: false,
                public_key: None,
                target_mount: Some(PathBuf::from(bad_mount)),
            };
            let err = run(&cli).expect_err("empty/whitespace --target-mount must fail");
            assert_eq!(
                err.to_string(),
                "invalid --target-mount: path must not be empty"
            );
        }
        assert_eq!(
            server.hits(),
            0,
            "invalid --target-mount must fail before any network request"
        );
    }

    #[test]
    fn rejects_manifest_signed_by_different_key_before_network() {
        let scratch = Scratch::new("wrong_key");
        let payload = b"signed-by-key-a-payload".to_vec();
        let payload_file = scratch.0.join("payload.bin");
        fs::write(&payload_file, &payload).expect("write payload");
        let blake3 = hash_file_blake3(&payload_file).expect("hash payload");

        let server = MockHttpServer::start(payload.clone());
        let key_a = generate_signing_keypair();
        let key_b = generate_signing_keypair();
        let signing_key_a =
            signing_key_from_hex(&key_a.signing_key_hex).expect("parse signing key A");

        let base_toml =
            render_manifest_toml(&server.url, payload.len() as u64, &blake3, None, None);
        let mut manifest = ArkManifest::from_toml_str(&base_toml).expect("parse base manifest");
        sign_ark_manifest(&mut manifest, &signing_key_a);

        let signed_toml = render_manifest_toml(
            &server.url,
            payload.len() as u64,
            &blake3,
            manifest.catalog_public_key.as_deref(),
            manifest.catalog_signature.as_deref(),
        );
        let manifest_path = scratch.0.join("signed-by-a.toml");
        fs::write(&manifest_path, signed_toml).expect("write signed manifest");

        let cli = Cli {
            manifest: manifest_path,
            dest: scratch.0.join("dest"),
            timeout: 10,
            no_config: false,
            verify_only: false,
            prefer_torrent: false,
            public_key: Some(key_b.verifying_key_hex),
            target_mount: None,
        };
        let err = run(&cli).expect_err("manifest signed by key A must fail against key B");
        assert!(
            err.to_string()
                .contains("does not match expected trusted public key"),
            "unexpected error: {err}"
        );
        assert_eq!(
            server.hits(),
            0,
            "wrong signing key must be rejected before any network request"
        );
    }
}
