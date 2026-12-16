//! Privileged disk-flashing helper binary for Pergamon Imager.
//!
//! Invoked via OS elevation (Windows UAC, macOS admin prompt, Linux `pkexec`)
//! strictly for the short raw-disk flash + GPT + exFAT formatting step.
//!
//! Independently re-validates target device safety, Option A partition layout,
//! and OS image BLAKE3 integrity before touching any block device.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pergamon_imager_lib::helper::{HelperRequest, HelperResult, execute_helper_request};

static OUTPUT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, PartialEq, Eq)]
struct CliArgs {
    show_version: bool,
    request_path: Option<PathBuf>,
    output_path: Option<PathBuf>,
    dry_run: bool,
}

fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parsed = CliArgs::default();
    let mut iter = args.into_iter();
    // Skip argv[0].
    let _ = iter.next();

    while let Some(arg) = iter.next() {
        let a = arg.as_ref();
        match a {
            "--version" | "-V" => {
                parsed.show_version = true;
            }
            "--dry-run" => {
                parsed.dry_run = true;
            }
            "--request" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--request requires a JSON file path".to_string())?;
                parsed.request_path = Some(PathBuf::from(val.as_ref()));
            }
            "--output" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--output requires a file path".to_string())?;
                parsed.output_path = Some(PathBuf::from(val.as_ref()));
            }
            other if other.starts_with("--request=") => {
                parsed.request_path = Some(PathBuf::from(&other["--request=".len()..]));
            }
            other if other.starts_with("--output=") => {
                parsed.output_path = Some(PathBuf::from(&other["--output=".len()..]));
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    Ok(parsed)
}

/// Validate that `--output` resides inside `std::env::temp_dir()`, contains no parent-dir
/// traversal, and is not a symlink (or directory). Returns the canonical parent + filename.
fn validate_output_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("--output path must not be empty".to_string());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "--output path '{}' must not contain '..' traversal",
            path.display()
        ));
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| format!("--output path '{}' must include a filename", path.display()))?;
    let parent = path.parent().ok_or_else(|| {
        format!(
            "--output path '{}' must have a parent directory",
            path.display()
        )
    })?;

    let temp_root = fs::canonicalize(std::env::temp_dir())
        .map_err(|e| format!("failed to resolve system temp directory: {e}"))?;
    let canonical_parent = fs::canonicalize(parent).map_err(|e| {
        format!(
            "--output parent directory '{}' is invalid: {e}",
            parent.display()
        )
    })?;

    if !canonical_parent.starts_with(&temp_root) {
        return Err(format!(
            "--output path '{}' must reside inside temp directory '{}'",
            path.display(),
            temp_root.display()
        ));
    }

    let safe_target = canonical_parent.join(file_name);
    match fs::symlink_metadata(&safe_target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to write --output to symlink '{}'",
                    safe_target.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "--output path '{}' exists and is not a regular file",
                    safe_target.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "failed to inspect --output path '{}': {e}",
                safe_target.display()
            ));
        }
    }

    Ok(safe_target)
}

/// Write `payload` to a validated `--output` path without ever following a symlink:
/// creates a unique sibling temp file with `create_new(true)` (mode `0600` on Unix),
/// re-checks that the target is not a symlink, and atomically renames into place.
fn write_output_safely(path: &Path, payload: &str) -> Result<(), String> {
    let safe_target = validate_output_path(path)?;
    let parent = safe_target
        .parent()
        .ok_or_else(|| "validated output path missing parent".to_string())?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());

    let mut staged_path = None;
    for _ in 0..32 {
        let seq = OUTPUT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".pergamon-out-{pid}-{nanos}-{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(mut f) => {
                if let Err(e) = f
                    .write_all(payload.as_bytes())
                    .and_then(|()| f.flush())
                    .and_then(|()| f.sync_all())
                {
                    let _ = fs::remove_file(&candidate);
                    return Err(format!("failed to write staged output file: {e}"));
                }
                staged_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed to create staged output file: {e}")),
        }
    }

    let staged = staged_path.ok_or_else(|| "could not allocate staged output file".to_string())?;

    // Re-check target is not a symlink before renaming into place.
    if let Ok(meta) = fs::symlink_metadata(&safe_target)
        && meta.file_type().is_symlink()
    {
        let _ = fs::remove_file(&staged);
        return Err(format!(
            "refusing to write --output to symlink '{}'",
            safe_target.display()
        ));
    }

    if let Err(e) = fs::rename(&staged, &safe_target) {
        let _ = fs::remove_file(&staged);
        return Err(format!(
            "failed to move output into '{}': {e}",
            safe_target.display()
        ));
    }

    Ok(())
}

fn emit_result(result: &HelperResult, output_path: Option<&PathBuf>) {
    let json = serde_json::to_string(result).unwrap_or_else(|_| {
        r#"{"success":false,"pergamon_mount_path":null,"message":"failed to serialize result"}"#
            .to_string()
    });
    println!("{json}");
    if let Some(path) = output_path
        && let Err(err) = write_output_safely(path, &format!("{json}\n"))
    {
        eprintln!("pergamon-imager-helper: {err}");
    }
}

fn run_cli(cli: &CliArgs) -> (HelperResult, ExitCode) {
    if let Some(ref out_path) = cli.output_path
        && let Err(err) = validate_output_path(out_path)
    {
        return (
            HelperResult {
                success: false,
                pergamon_mount_path: None,
                message: err,
            },
            ExitCode::from(2),
        );
    }

    let Some(ref req_path) = cli.request_path else {
        return (
            HelperResult {
                success: false,
                pergamon_mount_path: None,
                message: "missing required --request <json-file> argument".to_string(),
            },
            ExitCode::from(2),
        );
    };

    let raw = match fs::read_to_string(req_path) {
        Ok(s) => s,
        Err(e) => {
            return (
                HelperResult {
                    success: false,
                    pergamon_mount_path: None,
                    message: format!("failed to read request file '{}': {e}", req_path.display()),
                },
                ExitCode::from(1),
            );
        }
    };

    let request: HelperRequest = match serde_json::from_str(&raw) {
        Ok(r) => r,
        Err(e) => {
            return (
                HelperResult {
                    success: false,
                    pergamon_mount_path: None,
                    message: format!("invalid HelperRequest JSON: {e}"),
                },
                ExitCode::from(1),
            );
        }
    };

    let result = execute_helper_request(&request, cli.dry_run);
    let code = if result.success {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    };
    (result, code)
}

fn main() -> ExitCode {
    let cli = match parse_args(std::env::args()) {
        Ok(c) => c,
        Err(err) => {
            let res = HelperResult {
                success: false,
                pergamon_mount_path: None,
                message: err.clone(),
            };
            emit_result(&res, None);
            eprintln!("pergamon-imager-helper: {err}");
            return ExitCode::from(2);
        }
    };

    if cli.show_version {
        println!("pergamon-imager-helper {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let (result, code) = run_cli(&cli);
    // Only write `--output` if it passes safety validation (checked inside `emit_result`).
    emit_result(&result, cli.output_path.as_ref());
    if !result.success {
        eprintln!("pergamon-imager-helper: {}", result.message);
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergamon_imager_lib::drives;
    use pergamon_imager_lib::flasher::compute_option_a_plan;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn parse_cli_flags() {
        let parsed = parse_args([
            "pergamon-imager-helper",
            "--request",
            "/tmp/req.json",
            "--output=/tmp/out.json",
            "--dry-run",
        ])
        .expect("parse args");
        assert_eq!(parsed.request_path, Some(PathBuf::from("/tmp/req.json")));
        assert_eq!(parsed.output_path, Some(PathBuf::from("/tmp/out.json")));
        assert!(parsed.dry_run);
        assert!(!parsed.show_version);

        assert!(parse_args(["pergamon-imager-helper", "--bogus"]).is_err());
    }

    #[test]
    fn output_path_rejects_outside_temp_dir_and_symlinks() {
        // Path outside temp_dir must be rejected.
        assert!(validate_output_path(Path::new("/etc/pergamon-test-out.json")).is_err());
        assert!(validate_output_path(&std::env::temp_dir().join("../etc/out.json")).is_err());

        // Symlink inside temp_dir must be rejected.
        #[cfg(unix)]
        {
            let pid = std::process::id();
            let real_target = std::env::temp_dir().join(format!("pergamon-real-{pid}.json"));
            let link_path = std::env::temp_dir().join(format!("pergamon-link-{pid}.json"));
            fs::write(&real_target, "original").expect("write target");
            let _ = fs::remove_file(&link_path);
            std::os::unix::fs::symlink(&real_target, &link_path).expect("create symlink");

            assert!(validate_output_path(&link_path).is_err());
            assert!(write_output_safely(&link_path, "overwritten").is_err());
            assert_eq!(
                fs::read_to_string(&real_target).unwrap(),
                "original",
                "symlink target must never be overwritten"
            );

            let _ = fs::remove_file(&link_path);
            let _ = fs::remove_file(&real_target);
        }
    }

    #[test]
    fn helper_binary_dry_run_rejects_system_disk_and_accepts_valid_request() {
        let pid = std::process::id();
        let img_path = std::env::temp_dir().join(format!("pergamon-bin-img-{pid}.img"));
        let req_path = std::env::temp_dir().join(format!("pergamon-bin-req-{pid}.json"));
        let out_path = std::env::temp_dir().join(format!("pergamon-bin-out-{pid}.json"));

        let data = b"pergamon-helper-bin-test";
        fs::write(&img_path, data).expect("write image");
        let digest = blake3::hash(data).to_hex().to_string();

        // 1. System disk (or partition fallback) MUST be rejected.
        let protected = drives::collect_protected_system_disks();
        let sys_disk = protected
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| "/dev/nvme0n1p1".to_string());
        let bad_req = HelperRequest {
            drive_id: sys_disk.clone(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: img_path.to_string_lossy().to_string(),
            plan: compute_option_a_plan(&sys_disk, 256 * GB).expect("plan"),
            expected_blake3: Some(digest.clone()),
            dry_run: true,
        };
        fs::write(&req_path, serde_json::to_vec(&bad_req).unwrap()).expect("write bad req");

        let cli = CliArgs {
            show_version: false,
            request_path: Some(req_path.clone()),
            output_path: Some(out_path.clone()),
            dry_run: true,
        };
        let (bad_res, bad_code) = run_cli(&cli);
        assert!(!bad_res.success);
        assert_eq!(bad_code, ExitCode::from(1));

        // 2. Valid synthetic drive path + matching plan + matching BLAKE3 succeeds in dry-run.
        let good_req = HelperRequest {
            drive_id: "/dev/sdzz".to_string(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: img_path.to_string_lossy().to_string(),
            plan: compute_option_a_plan("/dev/sdzz", 256 * GB).expect("plan"),
            expected_blake3: Some(digest),
            dry_run: true,
        };
        fs::write(&req_path, serde_json::to_vec(&good_req).unwrap()).expect("write good req");
        let (good_res, good_code) = run_cli(&cli);
        assert!(good_res.success, "expected dry-run pass: {good_res:?}");
        assert_eq!(good_code, ExitCode::SUCCESS);

        emit_result(&good_res, Some(&out_path));
        let written: HelperResult =
            serde_json::from_str(&fs::read_to_string(&out_path).unwrap()).unwrap();
        assert_eq!(written, good_res);

        let _ = fs::remove_file(&img_path);
        let _ = fs::remove_file(&req_path);
        let _ = fs::remove_file(&out_path);
    }
}
