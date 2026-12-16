# Pergamon Imager — Packaging, Signing & Release Guide

This guide covers building **Pergamon Imager** (`pergamon-imager`) and its privileged flashing helper (`pergamon-imager-helper`) locally on Linux, macOS, and Windows, installing the Linux PolicyKit policy, and configuring optional code-signing and release-signing secrets for [`.github/workflows/imager-release.yml`](../../../.github/workflows/imager-release.yml).

> **No Node.js required:** The UI in [`apps/pergamon-imager/ui`](../ui) is pure vanilla HTML/CSS/JS bundled directly by Tauri v2 (`frontendDist: "../ui"`).

---

## 1. Local Build Prerequisites

All platforms require:

- **Rust stable toolchain** (`rustup` with `rustfmt` and `clippy`)
- **Tauri CLI v2**:
  ```bash
  cargo install tauri-cli --version "^2" --locked
  # or with cargo-binstall:
  cargo binstall -y --locked "tauri-cli@^2"
  ```

### Linux (Ubuntu 22.04 / Debian)

Install the Tauri v2 GTK/WebKitGTK development libraries and AppImage/packaging tools:

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  libwebkit2gtk-4.1-dev \
  libgtk-3-dev \
  libayatana-appindicator3-dev \
  librsvg2-dev \
  patchelf \
  libfuse2 \
  file \
  wget
```

### macOS (Apple Silicon & Intel Universal)

Install Xcode Command Line Tools and both macOS Rust targets:

```bash
xcode-select --install
rustup target add aarch64-apple-darwin x86_64-apple-darwin
```

### Windows (`x86_64-pc-windows-msvc`)

- **Visual Studio 2022 Build Tools** (or Visual Studio) with the *Desktop development with C++* workload and Windows 10/11 SDK
- **Microsoft Edge WebView2 Runtime** (pre-installed on Windows 11 and modern Windows 10)
- Optional: Windows SDK `signtool.exe` if signing binaries and installers locally

---

## 2. Building Locally

All Rust/Tauri commands are run from `apps/pergamon-imager/src-tauri`:

```bash
cd apps/pergamon-imager/src-tauri
```

Run the standard quality checks before bundling:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

To bundle `pergamon-imager-helper` as a Tauri sidecar (`externalBin`) without modifying `tauri.conf.json`, stage the built helper with Tauri's target-triple suffix and pass a temporary `--config` override JSON to `cargo tauri build`.

### Linux (`.AppImage` and `.deb`)

Set `APPIMAGE_EXTRACT_AND_RUN=1` when building inside containers or CI runners without FUSE mounts. The `--config` override bundles both `pergamon-imager-helper` and the PolicyKit policy inside the `.deb`:

```bash
cargo build --release --target x86_64-unknown-linux-gnu --bin pergamon-imager-helper

mkdir -p /tmp/pergamon-sidecars
cp target/x86_64-unknown-linux-gnu/release/pergamon-imager-helper \
  /tmp/pergamon-sidecars/pergamon-imager-helper-x86_64-unknown-linux-gnu

cat > /tmp/tauri-release-config.json <<'JSON'
{
  "bundle": {
    "externalBin": ["/tmp/pergamon-sidecars/pergamon-imager-helper"],
    "linux": {
      "deb": {
        "files": {
          "/usr/share/polkit-1/actions/org.pergamon.imager.policy": "../packaging/linux/org.pergamon.imager.policy"
        }
      }
    }
  }
}
JSON

APPIMAGE_EXTRACT_AND_RUN=1 cargo tauri build \
  --target x86_64-unknown-linux-gnu \
  --bundles appimage,deb \
  --config /tmp/tauri-release-config.json
```

Outputs:
- `target/x86_64-unknown-linux-gnu/release/bundle/appimage/*.AppImage`
- `target/x86_64-unknown-linux-gnu/release/bundle/deb/*.deb`
- `target/x86_64-unknown-linux-gnu/release/pergamon-imager-helper`

### macOS (Universal `.dmg`)

Build `pergamon-imager-helper` for both architectures, stage all three target-triple variants (`aarch64`, `x86_64`, and `lipo`-merged `universal`), and pass `--config`:

```bash
cargo build --release --target aarch64-apple-darwin --bin pergamon-imager-helper
cargo build --release --target x86_64-apple-darwin --bin pergamon-imager-helper

mkdir -p /tmp/pergamon-sidecars
cp target/aarch64-apple-darwin/release/pergamon-imager-helper \
  /tmp/pergamon-sidecars/pergamon-imager-helper-aarch64-apple-darwin
cp target/x86_64-apple-darwin/release/pergamon-imager-helper \
  /tmp/pergamon-sidecars/pergamon-imager-helper-x86_64-apple-darwin
lipo -create \
  target/aarch64-apple-darwin/release/pergamon-imager-helper \
  target/x86_64-apple-darwin/release/pergamon-imager-helper \
  -output /tmp/pergamon-sidecars/pergamon-imager-helper-universal-apple-darwin

cat > /tmp/tauri-release-config.json <<'JSON'
{
  "bundle": {
    "externalBin": ["/tmp/pergamon-sidecars/pergamon-imager-helper"]
  }
}
JSON

cargo tauri build \
  --target universal-apple-darwin \
  --bundles dmg \
  --config /tmp/tauri-release-config.json
```

Outputs:
- `target/universal-apple-darwin/release/bundle/dmg/*.dmg`
- `target/universal-apple-darwin/release/bundle/macos/Pergamon Imager.app/Contents/MacOS/pergamon-imager-helper`

### Windows (NSIS `.exe` and `.msi`)

```powershell
cargo build --release --target x86_64-pc-windows-msvc --bin pergamon-imager-helper

$sidecarDir = Join-Path $env:TEMP "pergamon-sidecars"
New-Item -ItemType Directory -Force -Path $sidecarDir | Out-Null
Copy-Item target\x86_64-pc-windows-msvc\release\pergamon-imager-helper.exe `
  (Join-Path $sidecarDir "pergamon-imager-helper-x86_64-pc-windows-msvc.exe")

$configPath = Join-Path $env:TEMP "tauri-release-config.json"
@{
  bundle = @{
    externalBin = @((Join-Path $sidecarDir "pergamon-imager-helper"))
  }
} | ConvertTo-Json -Depth 10 | Set-Content -Path $configPath -Encoding utf8

cargo tauri build `
  --target x86_64-pc-windows-msvc `
  --bundles nsis,msi `
  --config $configPath
```

Outputs:
- `target/x86_64-pc-windows-msvc/release/bundle/nsis/*.exe`
- `target/x86_64-pc-windows-msvc/release/bundle/msi/*.msi`
- `target/x86_64-pc-windows-msvc/release/pergamon-imager-helper.exe`

---

## 3. Installing the Linux PolicyKit Policy

On Linux, Pergamon Imager runs unprivileged and invokes `pergamon-imager-helper` via `pkexec` only during the raw-disk flashing step. The PolicyKit definition at [`linux/org.pergamon.imager.policy`](./linux/org.pergamon.imager.policy) authorizes two standard installation paths:

- `/usr/libexec/pergamon-imager-helper` (`org.pergamon.imager.flash`)
- `/usr/bin/pergamon-imager-helper` (`org.pergamon.imager.flash.usr-bin`)

The `.deb` package built by the release workflow installs `/usr/share/polkit-1/actions/org.pergamon.imager.policy` and `/usr/bin/pergamon-imager-helper` automatically.

When using the `.AppImage` or a local source build, install the helper and policy system-wide:

```bash
# Install the helper binary (choose /usr/libexec or /usr/bin)
sudo install -Dm755 \
  apps/pergamon-imager/src-tauri/target/x86_64-unknown-linux-gnu/release/pergamon-imager-helper \
  /usr/libexec/pergamon-imager-helper

# Install the PolicyKit policy
sudo install -Dm644 \
  apps/pergamon-imager/packaging/linux/org.pergamon.imager.policy \
  /usr/share/polkit-1/actions/org.pergamon.imager.policy
```

Verify that PolicyKit registered the action:

```bash
pkaction --action-id org.pergamon.imager.flash --verbose
```

---

## 4. Release Automation & GitHub Secrets

[`.github/workflows/imager-release.yml`](../../../.github/workflows/imager-release.yml) runs automatically on pushed tags matching `imager-v*` or `v*`, and can also be triggered manually via **Actions → Imager Release → Run workflow**:

- Leave `release_tag` empty for a dry-run build (produces workflow artifacts without publishing a GitHub Release).
- Set `release_tag` (matching `^(imager-)?v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$`, e.g. `imager-v0.1.0`) to publish the collected artifacts, checksums, and signatures to that GitHub Release pinned to the workflow commit (`target_commitish`).

Spaces in Tauri bundle filenames are normalized to `-` when staging into `dist/` so GitHub Releases preserves the exact filenames recorded in the checksum manifests.

All signing secrets are **optional**. When a secret tuple is absent or incomplete, the workflow logs a skip message and continues cleanly with unsigned builds.

### Windows Authenticode Signing

Configure these repository secrets in **Settings → Secrets and variables → Actions**:

| Secret | Description |
| --- | --- |
| `WINDOWS_CERTIFICATE` | Base64-encoded PKCS#12 (`.pfx`) code-signing certificate |
| `WINDOWS_CERTIFICATE_PASSWORD` | Password protecting the `.pfx` archive |

To encode a `.pfx` file locally:

```bash
base64 -w 0 codesign.pfx
# macOS:
base64 -i codesign.pfx | tr -d '\n'
```

When both secrets are configured, the Windows job decodes the `.pfx` before `cargo tauri build`, configures Tauri's `bundle.windows.signCommand` to invoke a temporary `signtool.exe` wrapper (SHA-256 + RFC 3161 timestamping via `http://timestamp.digicert.com`), signs both the inner binaries (`pergamon-imager.exe`, `pergamon-imager-helper.exe`) and the NSIS `.exe` / `.msi` installers, and removes all temporary signing files in a `finally` block.

### macOS Developer ID Signing & Notarization

Configure these repository secrets:

| Secret | Description |
| --- | --- |
| `APPLE_CERTIFICATE` | Base64-encoded Developer ID Application `.p12` certificate |
| `APPLE_CERTIFICATE_PASSWORD` | Password for the `.p12` archive |
| `APPLE_SIGNING_IDENTITY` | Signing identity string (e.g. `Developer ID Application: Pergamon Project (TEAMID)`) |
| `APPLE_ID` | Apple ID email used for notarization |
| `APPLE_PASSWORD` | App-specific password generated at [appleid.apple.com](https://appleid.apple.com) |
| `APPLE_TEAM_ID` | 10-character Apple Developer Team ID |

Signing (`APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`) and notarization (`APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID`) are validated as complete tuples before `cargo tauri build`:
- If the signing tuple is incomplete, all six `APPLE_*` variables are unset and the build proceeds unsigned.
- If signing is complete but the notarization tuple is incomplete, only the notarization variables are unset and the build is signed without notarization.
- When configured, Tauri v2 signs `Pergamon Imager.app` (including the bundled universal `pergamon-imager-helper`) and notarizes the universal `.dmg`. The standalone `pergamon-imager-helper-universal-apple-darwin` release asset is copied directly from the signed `.app` bundle.

### Release Checksums & Ed25519 Signing (`PERGAMON_RELEASE_SIGNING_KEY`)

The `publish` job generates `IMAGER-SHA256SUMS.txt` and `IMAGER-BLAKE3SUMS.txt` across all Imager release assets (using `IMAGER-` prefixes to avoid colliding with `SHA256SUMS.txt` / `BLAKE3SUMS.txt` from [`.github/workflows/release.yml`](../../../.github/workflows/release.yml) on shared `v*` tags), using `b3sum` with the same pure-Python BLAKE3 fallback.

| Secret | Description |
| --- | --- |
| `PERGAMON_RELEASE_SIGNING_KEY` | Ed25519 private key as either PKCS#8 PEM (`-----BEGIN PRIVATE KEY-----`) or a 64-character hex 32-byte seed |

When configured, the workflow signs `IMAGER-BLAKE3SUMS.txt` and `IMAGER-SHA256SUMS.txt` with OpenSSL (`openssl pkeyutl -sign -rawin`) and uploads `IMAGER-BLAKE3SUMS.txt.sig` and `IMAGER-SHA256SUMS.txt.sig` alongside the release assets.

To verify a release locally with OpenSSL and `b3sum`:

```bash
openssl pkeyutl -verify -pubin -inkey pergamon-release-public.pem -rawin \
  -in IMAGER-BLAKE3SUMS.txt -sigfile IMAGER-BLAKE3SUMS.txt.sig
b3sum -c IMAGER-BLAKE3SUMS.txt --ignore-missing
```
