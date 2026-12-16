//! Privileged helper invocation wrapper (Windows UAC / macOS admin / Linux `pkexec`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::drives;
use crate::flasher::{self, FlashRequest, PartitionPlan};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Serialized payload passed to `pergamon-imager-helper`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperRequest {
    pub drive_id: String,
    pub drive_capacity_bytes: u64,
    pub os_image_path: String,
    pub plan: PartitionPlan,
    #[serde(default)]
    pub expected_blake3: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Structured result returned by `pergamon-imager-helper`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperResult {
    pub success: bool,
    pub pergamon_mount_path: Option<String>,
    pub message: String,
}

/// Errors returned while invoking the privileged disk-flashing helper.
#[derive(Debug, Error)]
pub enum HelperError {
    #[error("privileged helper is not supported on this platform")]
    NotImplemented,
    #[error("elevation was cancelled by the user")]
    ElevationCancelled,
    #[error("privileged helper binary not found: {0}")]
    HelperNotFound(String),
    #[error("target drive rejected before elevation: {0}")]
    UnsafeTarget(String),
    #[error("failed to serialize or persist helper request: {0}")]
    Serialization(String),
    #[error("helper failed: {0}")]
    ExecutionFailed(String),
}

/// RAII guard for a private temporary file (`0600` on Unix) cleaned up on drop.
#[derive(Debug)]
pub struct TempPrivateFile {
    path: PathBuf,
}

impl TempPrivateFile {
    /// Path to the private temporary file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPrivateFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Helper binary filename for the current platform.
pub fn helper_binary_name() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "pergamon-imager-helper.exe"
    }
    #[cfg(not(target_os = "windows"))]
    {
        "pergamon-imager-helper"
    }
}

/// Locate the sibling `pergamon-imager-helper` binary next to the current executable,
/// falling back to standard Linux polkit-authorized installation paths.
pub fn resolve_helper_binary_path() -> Result<PathBuf, HelperError> {
    let bin_name = helper_binary_name();
    let mut searched = Vec::new();

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        searched.push(sibling.clone());
        if sibling.is_file() {
            return Ok(sibling);
        }
        // Only check `dir.parent()` when running inside Cargo's `deps/` test harness.
        if dir.file_name() == Some(std::ffi::OsStr::new("deps"))
            && let Some(parent_dir) = dir.parent()
        {
            let parent_candidate = parent_dir.join(bin_name);
            searched.push(parent_candidate.clone());
            if parent_candidate.is_file() {
                return Ok(parent_candidate);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for system_path in [
            "/usr/libexec/pergamon-imager-helper",
            "/usr/bin/pergamon-imager-helper",
        ] {
            let p = PathBuf::from(system_path);
            searched.push(p.clone());
            if p.is_file() {
                return Ok(p);
            }
        }
    }

    let tried = searched
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(HelperError::HelperNotFound(format!(
        "could not locate '{bin_name}' (searched: {tried})"
    )))
}

/// Serialize `request` to a newly created private temporary JSON file (`0600` on Unix).
pub fn write_private_request_file(request: &HelperRequest) -> Result<TempPrivateFile, HelperError> {
    let payload = serde_json::to_vec_pretty(request)
        .map_err(|e| HelperError::Serialization(e.to_string()))?;
    create_private_temp_file("request", &payload)
}

/// Create an empty private temporary file (`0600` on Unix) for receiving JSON output.
pub fn create_private_output_file() -> Result<TempPrivateFile, HelperError> {
    create_private_temp_file("result", &[])
}

fn create_private_temp_file(kind: &str, contents: &[u8]) -> Result<TempPrivateFile, HelperError> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temp_dir = std::env::temp_dir();

    for _ in 0..32 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = temp_dir.join(format!("pergamon-imager-{kind}-{pid}-{nanos}-{seq}.json"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        match opts.open(&path) {
            Ok(mut file) => {
                if !contents.is_empty() {
                    file.write_all(contents)
                        .map_err(|e| HelperError::Serialization(e.to_string()))?;
                    file.flush()
                        .map_err(|e| HelperError::Serialization(e.to_string()))?;
                }
                return Ok(TempPrivateFile { path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(HelperError::Serialization(e.to_string())),
        }
    }

    Err(HelperError::Serialization(
        "failed to allocate unique private temporary file".to_string(),
    ))
}

/// Strictly escape an arbitrary string for POSIX `sh` using single quotes (`'` -> `'\''`).
pub fn shell_escape_single_quotes(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            escaped.push_str("'\\''");
        } else {
            escaped.push(ch);
        }
    }
    escaped.push('\'');
    escaped
}

/// Escape a string for embedding inside an AppleScript double-quoted string literal.
fn applescript_escape_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Build the `osascript` snippet used on macOS for administrator elevation without
/// unescaped shell interpolation.
pub fn build_macos_osascript_command(
    helper_path: &Path,
    request_path: &Path,
    dry_run: bool,
) -> String {
    let helper_esc = shell_escape_single_quotes(&helper_path.to_string_lossy());
    let req_esc = shell_escape_single_quotes(&request_path.to_string_lossy());
    let shell_cmd = if dry_run {
        format!("{helper_esc} --request {req_esc} --dry-run")
    } else {
        format!("{helper_esc} --request {req_esc}")
    };
    let as_str = applescript_escape_string(&shell_cmd);
    format!("do shell script \"{as_str}\" with administrator privileges")
}

/// Escape a string for a PowerShell single-quoted literal (`'` -> `''`).
pub fn powershell_escape_single_quotes(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Quote a single argument according to Windows CRT `CommandLineToArgvW` rules
/// (always wrapped in `"..."`, escaping `"` and preceding/trailing backslashes).
pub fn quote_windows_argv(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Double all preceding backslashes, then escape the double quote.
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    // Double any trailing backslashes so they do not escape the closing quote.
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Build the PowerShell `Start-Process -Verb RunAs -Wait` command used on Windows.
///
/// Quotes each argument per `CommandLineToArgvW` into a single PowerShell single-quoted
/// `-ArgumentList` string so paths containing spaces (e.g. `C:\Users\Jane Doe\...`)
/// are never split by PowerShell's array-joining behavior.
pub fn build_windows_elevated_powershell_command(
    helper_path: &Path,
    request_path: &Path,
    output_path: &Path,
    dry_run: bool,
) -> String {
    let helper_lit = powershell_escape_single_quotes(&helper_path.to_string_lossy());
    let req_str = request_path.to_string_lossy();
    let out_str = output_path.to_string_lossy();

    let mut args = vec![
        quote_windows_argv("--request"),
        quote_windows_argv(&req_str),
        quote_windows_argv("--output"),
        quote_windows_argv(&out_str),
    ];
    if dry_run {
        args.push(quote_windows_argv("--dry-run"));
    }
    let arg_list_lit = powershell_escape_single_quotes(&args.join(" "));
    format!(
        "$p = Start-Process -FilePath {helper_lit} -ArgumentList {arg_list_lit} -Verb RunAs -Wait -PassThru; exit $p.ExitCode"
    )
}

/// Execute a validated `HelperRequest` directly inside the helper process.
///
/// Performs independent defense-in-depth validation of the target device path,
/// recomputes and cross-checks the Option A partition plan, verifies the OS image
/// BLAKE3 digest, and executes the flash plan (or dry-run check).
pub fn execute_helper_request(request: &HelperRequest, cli_dry_run: bool) -> HelperResult {
    let dry_run = cli_dry_run || request.dry_run;

    // 1. Independent target device validation (never trust caller).
    let resolved_drive = match drives::validate_target_device_path(&request.drive_id) {
        Ok(d) => d,
        Err(err) => {
            return HelperResult {
                success: false,
                pergamon_mount_path: None,
                message: format!("target device rejected: {err}"),
            };
        }
    };

    // 2. Independently recompute Option A plan and verify request.plan matches.
    let expected_plan =
        match flasher::compute_option_a_plan(&resolved_drive, request.drive_capacity_bytes) {
            Ok(p) => p,
            Err(err) => {
                return HelperResult {
                    success: false,
                    pergamon_mount_path: None,
                    message: format!("invalid Option A partition plan: {err}"),
                };
            }
        };

    if request.plan.drive_capacity_bytes != expected_plan.drive_capacity_bytes
        || request.plan.perg_data_bytes != expected_plan.perg_data_bytes
        || request.plan.pergamon_bytes != expected_plan.pergamon_bytes
        || request.plan.partitions != expected_plan.partitions
    {
        return HelperResult {
            success: false,
            pergamon_mount_path: None,
            message: "submitted partition plan does not match canonical Option A layout"
                .to_string(),
        };
    }

    // 3. Require an explicit non-empty BLAKE3 digest so the privileged helper never flashes
    //    an unverified OS image.
    let expected_blake3 = match request
        .expected_blake3
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(hex) => hex.to_string(),
        None => {
            return HelperResult {
                success: false,
                pergamon_mount_path: None,
                message: "refusing to flash without a required expected_blake3 digest".to_string(),
            };
        }
    };

    // 4. Verify image + execute (or dry-run) via flasher.
    let flash_req = FlashRequest {
        drive_id: resolved_drive,
        drive_capacity_bytes: request.drive_capacity_bytes,
        os_image_path: request.os_image_path.clone(),
        expected_blake3: Some(expected_blake3),
    };

    match flasher::execute_flash_plan(&flash_req, dry_run) {
        Ok(outcome) => {
            let msg = if outcome.dry_run {
                format!(
                    "dry-run validated {} ({} steps planned)",
                    outcome.drive_id,
                    outcome.planned_steps.len()
                )
            } else {
                format!(
                    "flashed {} and mounted PERGAMON at {}",
                    outcome.drive_id,
                    outcome
                        .pergamon_mount_path
                        .as_deref()
                        .unwrap_or("<unmounted>")
                )
            };
            HelperResult {
                success: true,
                pergamon_mount_path: outcome.pergamon_mount_path,
                message: msg,
            }
        }
        Err(err) => HelperResult {
            success: false,
            pergamon_mount_path: None,
            message: err.to_string(),
        },
    }
}

/// Invoke `pergamon-imager-helper` with OS privilege elevation to write the Live OS
/// image, create the Option A GPT partitions, and mount `PERGAMON`.
pub async fn invoke_privileged_flash(request: &HelperRequest) -> Result<HelperResult, HelperError> {
    // Fail fast before showing an OS elevation prompt if the target drive is unsafe.
    drives::validate_target_device_path(&request.drive_id)
        .map_err(|e| HelperError::UnsafeTarget(e.to_string()))?;

    let helper_path = resolve_helper_binary_path()?;
    let request_file = write_private_request_file(request)?;

    #[cfg(target_os = "linux")]
    {
        invoke_linux_pkexec(&helper_path, request_file.path(), request.dry_run).await
    }

    #[cfg(target_os = "macos")]
    {
        invoke_macos_osascript(&helper_path, request_file.path(), request.dry_run).await
    }

    #[cfg(target_os = "windows")]
    {
        let output_file = create_private_output_file()?;
        invoke_windows_runas(
            &helper_path,
            request_file.path(),
            output_file.path(),
            request.dry_run,
        )
        .await
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (helper_path, request_file);
        Err(HelperError::NotImplemented)
    }
}

#[cfg(target_os = "linux")]
async fn invoke_linux_pkexec(
    helper_path: &Path,
    request_path: &Path,
    dry_run: bool,
) -> Result<HelperResult, HelperError> {
    let mut cmd = tokio::process::Command::new("pkexec");
    cmd.arg(helper_path).arg("--request").arg(request_path);
    if dry_run {
        cmd.arg("--dry-run");
    }

    let output = cmd
        .output()
        .await
        .map_err(|e| HelperError::ExecutionFailed(format!("failed to spawn pkexec: {e}")))?;

    // PolicyKit exit codes 126 (dialog dismissed) and 127 (not authorized).
    if matches!(output.status.code(), Some(126 | 127)) {
        return Err(HelperError::ElevationCancelled);
    }

    parse_helper_command_output(&output.stdout, &output.stderr, output.status.success())
}

#[cfg(target_os = "macos")]
async fn invoke_macos_osascript(
    helper_path: &Path,
    request_path: &Path,
    dry_run: bool,
) -> Result<HelperResult, HelperError> {
    let script = build_macos_osascript_command(helper_path, request_path, dry_run);
    let output = tokio::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .await
        .map_err(|e| HelperError::ExecutionFailed(format!("failed to spawn osascript: {e}")))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success()
        && (stderr.contains("-128") || stderr.to_ascii_lowercase().contains("user canceled"))
    {
        return Err(HelperError::ElevationCancelled);
    }

    parse_helper_command_output(&output.stdout, &output.stderr, output.status.success())
}

#[cfg(target_os = "windows")]
async fn invoke_windows_runas(
    helper_path: &Path,
    request_path: &Path,
    output_path: &Path,
    dry_run: bool,
) -> Result<HelperResult, HelperError> {
    let ps_cmd =
        build_windows_elevated_powershell_command(helper_path, request_path, output_path, dry_run);
    let output = tokio::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .output()
        .await
        .map_err(|e| HelperError::ExecutionFailed(format!("failed to spawn powershell: {e}")))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success()
        && (stderr.to_ascii_lowercase().contains("canceled by the user") || stderr.contains("1223"))
    {
        return Err(HelperError::ElevationCancelled);
    }

    let result_bytes = fs::read(output_path).unwrap_or_default();
    parse_helper_command_output(&result_bytes, &output.stderr, output.status.success())
}

fn parse_helper_command_output(
    stdout: &[u8],
    stderr: &[u8],
    exited_ok: bool,
) -> Result<HelperResult, HelperError> {
    let stdout_str = String::from_utf8_lossy(stdout);
    let trimmed = stdout_str.trim();

    if !trimmed.is_empty()
        && let Ok(parsed) = serde_json::from_str::<HelperResult>(trimmed)
    {
        if parsed.success && exited_ok {
            return Ok(parsed);
        }
        return Err(HelperError::ExecutionFailed(parsed.message));
    }

    let stderr_str = String::from_utf8_lossy(stderr);
    Err(HelperError::ExecutionFailed(format!(
        "helper exited unsuccessfully without valid JSON response: {}",
        if !stderr_str.trim().is_empty() {
            stderr_str.trim()
        } else {
            trimmed
        }
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flasher::compute_option_a_plan;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn helper_request_serialization_roundtrip_and_private_file_permissions() {
        let plan = compute_option_a_plan("/dev/sdb", 256 * GB).expect("option A plan");
        let req = HelperRequest {
            drive_id: "/dev/sdb".to_string(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: "/tmp/pergamon-live.img.zst".to_string(),
            plan,
            expected_blake3: Some("0".repeat(64)),
            dry_run: true,
        };

        let json = serde_json::to_string(&req).expect("serialize HelperRequest");
        let decoded: HelperRequest =
            serde_json::from_str(&json).expect("deserialize HelperRequest");
        assert_eq!(decoded, req);

        // Verify private temp file creation, 0600 permissions on Unix, and cleanup on drop.
        let path_copy;
        {
            let tmp = write_private_request_file(&req).expect("write private request file");
            path_copy = tmp.path().to_path_buf();
            assert!(path_copy.is_file());

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&path_copy)
                    .expect("stat temp file")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "temp request file must have 0600 permissions");
            }

            let raw = fs::read_to_string(&path_copy).expect("read temp request file");
            let from_disk: HelperRequest =
                serde_json::from_str(&raw).expect("parse temp request file");
            assert_eq!(from_disk, req);
        }
        assert!(
            !path_copy.exists(),
            "temp request file must be removed when dropped"
        );
    }

    #[test]
    fn shell_and_elevation_escaping_prevents_injection() {
        assert_eq!(
            shell_escape_single_quotes("/tmp/a'b; rm -rf /"),
            "'/tmp/a'\\''b; rm -rf /'"
        );

        let osascript = build_macos_osascript_command(
            Path::new("/Applications/Pergamon Imager.app/Contents/MacOS/pergamon-imager-helper"),
            Path::new("/tmp/req'$(whoami).json"),
            true,
        );
        assert!(osascript.starts_with("do shell script \""));
        assert!(osascript.ends_with("\" with administrator privileges"));
        // Inside AppleScript double quotes, `'\''` is escaped as `'\\''`.
        assert!(osascript.contains("'\\\\''"));
        assert!(osascript.contains("--dry-run"));

        assert_eq!(
            quote_windows_argv(r"C:\Users\Jane Doe\AppData\Local\Temp\req.json"),
            r#""C:\Users\Jane Doe\AppData\Local\Temp\req.json""#
        );
        assert_eq!(quote_windows_argv(r#"a"b\"#), r#""a\"b\\""#);

        let ps = build_windows_elevated_powershell_command(
            Path::new(r"C:\Program Files\Pergamon\pergamon-imager-helper.exe"),
            Path::new(r"C:\Users\Jane Doe\AppData\Local\Temp\req'1.json"),
            Path::new(r"C:\Users\Jane Doe\AppData\Local\Temp\out 1.json"),
            true,
        );
        assert!(ps.contains("Start-Process"));
        assert!(ps.contains("-Verb RunAs"));
        assert!(!ps.contains("-ArgumentList @("));
        assert!(
            ps.contains(
                r#"-ArgumentList '"--request" "C:\Users\Jane Doe\AppData\Local\Temp\req''1.json" "--output" "C:\Users\Jane Doe\AppData\Local\Temp\out 1.json" "--dry-run"'"#
            ),
            "unexpected PowerShell command: {ps}"
        );
    }

    #[test]
    fn dry_run_helper_execution_rejects_system_disk_and_accepts_valid_target() {
        let tmp_img =
            std::env::temp_dir().join(format!("pergamon-helper-dryrun-{}.img", std::process::id()));
        let payload = b"helper-dryrun-image-bytes";
        fs::write(&tmp_img, payload).expect("write temp image");
        let digest = blake3::hash(payload).to_hex().to_string();

        // 1. Reject an actual protected system disk from this host (or fallback `/dev/sda1`).
        let protected = drives::collect_protected_system_disks();
        let system_disk = protected
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| "/dev/sda1".to_string());

        let bad_plan = compute_option_a_plan(&system_disk, 256 * GB).expect("plan");
        let bad_req = HelperRequest {
            drive_id: system_disk.clone(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: tmp_img.to_string_lossy().to_string(),
            plan: bad_plan,
            expected_blake3: Some(digest.clone()),
            dry_run: true,
        };

        let bad_result = execute_helper_request(&bad_req, true);
        assert!(
            !bad_result.success,
            "helper must reject protected system disk '{system_disk}': {bad_result:?}"
        );

        // 2. Reject a tampered partition plan where PERG-DATA size was altered.
        let mut tampered_plan = compute_option_a_plan("/dev/sdzz", 256 * GB).expect("plan");
        tampered_plan.perg_data_bytes = 1024;
        let tampered_req = HelperRequest {
            drive_id: "/dev/sdzz".to_string(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: tmp_img.to_string_lossy().to_string(),
            plan: tampered_plan,
            expected_blake3: Some(digest.clone()),
            dry_run: true,
        };
        let tampered_res = execute_helper_request(&tampered_req, true);
        assert!(!tampered_res.success);

        // 3. Missing or blank expected_blake3 MUST be rejected by the privileged helper.
        let unverified_req = HelperRequest {
            drive_id: "/dev/sdzz".to_string(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: tmp_img.to_string_lossy().to_string(),
            plan: compute_option_a_plan("/dev/sdzz", 256 * GB).expect("plan"),
            expected_blake3: None,
            dry_run: true,
        };
        let unverified_res = execute_helper_request(&unverified_req, true);
        assert!(
            !unverified_res.success,
            "helper must refuse to flash without expected_blake3"
        );
        let blank_blake3_req = HelperRequest {
            expected_blake3: Some("   ".to_string()),
            ..unverified_req
        };
        assert!(!execute_helper_request(&blank_blake3_req, true).success);

        // 4. Valid synthetic whole-disk path + valid plan + valid BLAKE3 succeeds in dry-run.
        let good_plan = compute_option_a_plan("/dev/sdzz", 256 * GB).expect("plan");
        let good_req = HelperRequest {
            drive_id: "/dev/sdzz".to_string(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: tmp_img.to_string_lossy().to_string(),
            plan: good_plan,
            expected_blake3: Some(digest),
            dry_run: true,
        };
        let good_res = execute_helper_request(&good_req, true);
        assert!(good_res.success, "expected dry-run success: {good_res:?}");

        let _ = fs::remove_file(&tmp_img);
    }
}
