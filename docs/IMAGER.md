# Pergamon Imager — Specification

> **Status**: Approved design. Tracked in [ROADMAP.md](../ROADMAP.md) under **Section 10 — Cross-Platform Pergamon Imager** (`PGM-1001`–`PGM-1008`).

## 1. Summary

**Pergamon Imager** is a lightweight, native-feeling desktop utility (Windows, macOS, Linux) built with **Tauri v2** and the existing Rust `pergamon-core` workspace. It replaces the manual `.toml` manifest + terminal workflow for everyday users with a single 3-step experience modeled after Raspberry Pi Imager:

1. **Choose your vault** (256 GB, 512 GB, or 1 TB preset, with an optional *Customize* sheet for region, language, and packs).
2. **Choose your USB drive** (auto-detected removable USB drives only; internal/system disks are hidden and blocked).
3. **Create & verify** (flashes the bootable Live OS, formats the cross-platform `PERGAMON` partition, streams and resumes all selected packs directly onto the stick, and verifies every file with BLAKE3).

No `.toml` files, no terminal commands, no raw `/dev/sdb` device paths, and no 150+ GB of free space required on the user's laptop SSD.

## 2. Goals

- **Zero-jargon everyday UX**: anyone who can install a desktop app and plug in a USB stick can create a bootable, verified Pergamon vault.
- **Native-looking utility feel**: compact fixed-size window (~720×520), OS-native titlebar, system fonts (`-apple-system` / `Segoe UI` / system sans), OS light/dark theme adaptation, no web chrome or browser quirks.
- **Cross-platform parity**: Windows 10/11 (`x86_64`), macOS (`arm64` + `x86_64` universal), and Linux (`x86_64` AppImage / `.deb`).
- **Direct-to-USB streaming**: downloads write directly to the mounted `PERGAMON` (`exFAT`) partition via `.part` files, so a laptop with only 10–20 GB free can still build a 512 GB or 1 TB USB stick.
- **Resilient multi-hour downloads**: full pause/resume across restarts or Wi-Fi drops, automatic mirror failover, and skip-already-verified logic when re-plugging an existing stick.
- **Storage-agnostic distribution**: works seamlessly with fast HTTPS mirrors (e.g., Cloudflare R2, Hugging Face, community mirrors), `archive.org` fallback, and optional BitTorrent + WebSeed P2P acceleration.
- **Strict safety**: impossible to overwrite the host's internal/system drive; privilege elevation is scoped strictly to the short raw-disk flash step.

## 3. Non-Goals

- **Not a raw corpus builder**: the Imager downloads pre-built `.perg` packs, `.perg-map` files, `.gguf` models, and `pergamon-live.img.zst`. Building `.perg` packs from raw Wikipedia/ZIM dumps remains in `pergamon-build` / `scripts/corpus_pipeline.py`.
- **Not a general-purpose ISO flasher**: only flashes signed Pergamon Live OS images and Pergamon vaults.
- **No browser-based USB flashing**: WebUSB/WebSerial cannot safely partition and format arbitrary mass-storage drives across Windows/macOS/Linux. The website serves as a preview/planner that hands off to the Imager.

## 4. Architecture

### 4.1 Repository Layout

```text
apps/pergamon-imager/
├── src-tauri/          # Rust backend (Tauri v2), links crates/pergamon-core
│   ├── Cargo.toml
│   ├── tauri.conf.json
│   └── src/
│       ├── main.rs
│       ├── commands.rs     # IPC commands exposed to the UI
│       ├── catalog.rs      # Catalog fetch/cache + Vault Code encode/decode
│       ├── drives.rs       # Cross-platform removable USB enumeration & safety guards
│       ├── flasher.rs      # Option A 5-partition GPT + OS image write + exFAT format
│       ├── helper.rs       # Privileged helper invocation (UAC / macOS admin / pkexec)
│       ├── download.rs     # Direct-to-USB resumable HTTPS + optional BitTorrent manager
│       └── clone.rs        # Offline stick-to-stick cloning
└── ui/                 # Lean vanilla HTML/CSS/JS native-style utility frontend
    ├── index.html
    ├── styles.css
    └── app.js
```

### 4.2 Privilege Separation Model

The Tauri UI and Rust download engine always run **unprivileged** as the normal desktop user. Elevation is requested **only** for the short (~30–60 second) raw-disk step that writes the ~450 MiB Live OS image, updates the GPT table, and formats `PERGAMON`:

| Platform | Raw Device Path | Elevation Mechanism | Disk Unmount / Format |
| --- | --- | --- | --- |
| **Windows** | `\\.\PhysicalDriveN` | Dedicated helper binary with UAC manifest (`requireAdministrator`) | `FSCTL_LOCK_VOLUME` / `FSCTL_DISMOUNT_VOLUME` + native `exFAT` format + rescan |
| **macOS** | `/dev/rdiskN` | Privileged helper via Authorization Services / `osascript` admin prompt | `diskutil unmountDisk` + raw write + `newfs_exfat` + `diskutil mount` |
| **Linux** | `/dev/sdX` / `/dev/nvmeXnY` | `pkexec` (polkit) invoking `pergamon-imager-helper` | `umount` + raw write + `mkfs.exfat` + `udisksctl mount` (or user mount) |

Once `PERGAMON` (`exFAT`) is mounted by the host OS, the elevated helper exits. All 150–700 GiB of pack downloads and BLAKE3 verification run unprivileged via normal filesystem I/O.

## 5. Disk Layout (Option A)

The Imager flashes the 5-partition GPT layout specified in [docs/LIVE_USB.md](./LIVE_USB.md#5-disk-layout):

1. **BIOS boot** (`1 MiB`) — written from `pergamon-live.img.zst`
2. **`PERG-EFI`** (`FAT32`, `512 MiB`) — written from `pergamon-live.img.zst`
3. **`PERG-SYS`** (`ext4`, `2 GiB`, read-only squashfs) — written from `pergamon-live.img.zst`
4. **`PERGAMON`** (`exFAT`, remainder minus `PERG-DATA`) — Microsoft Basic Data GUID (`EBD0A0A2-B9E5-4433-87C0-68B6B72699C7`); holds `packs/`, `models/`, `bin/`, `README.txt`
5. **`PERG-DATA`** (unformatted at flash time, formatted `ext4` on first boot by the Live OS) — Linux Filesystem GUID (`0FC63DAF-8483-4772-8E79-3D69D8477DE4`), sized proportionally:
   - Drive `< 384 GB` (256 GB class): `8 GiB`
   - Drive `< 768 GB` (512 GB class): `16 GiB`
   - Drive `>= 768 GB` (1 TB+ class): `32 GiB`

Because Partition 5 uses the Linux Filesystem GUID, Windows and macOS do not assign it a drive letter or show a *"Format this disk?"* dialog.

## 6. User Experience & Screen Flow

### 6.1 Native Utility Design Rules
- Fixed compact window (`720×520`, minimum `680×480`), native window controls and titlebar.
- System font stack, OS-adaptive light/dark palette, no selectable UI chrome, no browser context menu, no web scrollbars.
- Plain-English copy everywhere: hide `.toml`, `/dev/sdb`, and raw BLAKE3 hex digests behind an optional *Details* disclosure.

### 6.2 Primary 3-Step Flow

1. **Step 1 — Choose Vault**
   - Three preset cards: **256 GB Core**, **512 GB With Photos**, **1 TB With Video** (live size estimate + headroom indicator).
   - **Customize…** modal/sheet: Region (offline maps), Language(s), Knowledge Packs (10 pillars), and Keeper AI tier.
   - **Vault Code / Deep Link**: accepts `pergamon://vault/<code-or-query>` from the website or a pasted short Vault Code (e.g. `256G-NA-EN-ALL`) to pre-populate selections.
   - Secondary footer actions: **Clone an existing stick (Offline)** and **Update packs on existing stick**.

2. **Step 2 — Choose USB Drive**
   - Live-refreshing list of removable USB drives (e.g. `SanDisk Extreme Pro · 256 GB · USB 3.0`).
   - Internal/boot/system drives are never listed and are rejected by the helper even if passed directly.
   - Inline capacity warning if the selected drive is smaller than the chosen build + `PERG-DATA` + headroom.
   - Clear destructive confirmation dialog showing the drive's exact model name and capacity before flashing begins.

3. **Step 3 — Create & Verify**
   - Unified progress view with clear phases:
     1. *Preparing boot system* (download & verify `pergamon-live.img.zst`, cached locally for reuse)
     2. *Flashing bootable USB* (one OS admin prompt → writes OS + formats `PERGAMON`)
     3. *Downloading & verifying packs* (overall progress, current pack name, speed, ETA, **Pause / Resume** button, optional **Use P2P (BitTorrent)** toggle)
     4. *Complete — Safe to eject* (eject button + short plain-English "How to boot your vault" instructions)

### 6.3 Secondary Flows
- **Resume / Add Packs to an Existing Stick**: if a plugged-in drive already has a valid `PERGAMON` partition, the Imager offers to *Resume incomplete download* or *Add/Update packs* without re-flashing or erasing the stick.
- **Offline Stick Cloning**: duplicates an existing Pergamon stick onto a second blank USB drive with zero internet access (copies OS partitions + `packs/`, `models/`, `bin/`, `README.txt`, and leaves `PERG-DATA` fresh unless the user opts to copy personal notes).

## 7. Download & Verification Engine

Built directly on `crates/pergamon-core/src/downloader.rs`:

- **Direct-to-USB `.part` staging**: each pack downloads to `<PERGAMON>/packs/<filename>.part` using HTTP/1.1 `Range` resume, streams through a 64 KiB BLAKE3 verifier, and atomically renames to `<filename>` only after the digest matches.
- **Multi-mirror failover (HTTPS default)**: tries fast CDN/object-storage mirrors (e.g. Cloudflare R2, Hugging Face, community mirrors) first, falling back automatically to `archive.org` if a mirror fails or rate-limits. HTTPS works on 100% of networks with no firewall or ISP friction.
- **Optional BitTorrent + WebSeed P2P**: opt-in toggle (*"Use peer-to-peer (BitTorrent) for faster downloads"*) powered by an embedded Rust BitTorrent client (e.g. `librqbit`) or bundled `aria2c` sidecar. WebSeeds ensure downloads proceed even with 0 peers.
- **Signed Catalogs & OS Images**: the remote catalog and `pergamon-live.img.zst` digest are verified against the pinned Pergamon Ed25519 release public key before any bytes are written to disk.

## 8. Website Handoff (`web/`, `/plan`)

When launched, the **Plan your vault** configurator (`/plan`, backed by `web/src/data/catalog.json`) becomes a browser-based **planner** that hands off cleanly to the Imager:
- **Primary CTA**: *"Download Pergamon Imager"* (auto-detects OS: Windows / macOS / Linux) + a one-click **"Open in Pergamon Imager"** (`pergamon://` deep link) and copyable **Vault Code** carrying the user's exact selections.
- **Advanced / CLI disclosure**: keeps `vault-manifest.toml` and `pergamon-get` / `pergamon-flash` available for Linux power users and headless servers.

## 9. Packaging, Signing & Release Automation

- **Windows**: NSIS `.exe` installer (and `.msi`) built on `windows-latest`; Authenticode signing when certificate secret is configured.
- **macOS**: Universal `.dmg` (`aarch64` + `x86_64`) built on `macos-latest`; Developer ID signing + notarization when Apple secrets are configured.
- **Linux**: `.AppImage` and `.deb` (`x86_64`) built on `ubuntu-latest`, shipping the polkit `.policy` file for `pergamon-imager-helper`.
- **Auto-update**: optional signed update check against GitHub Releases (never blocks offline cloning or local use).

## 10. Open Questions

1. **BitTorrent engine choice**: evaluate pure-Rust `librqbit` vs. bundling `aria2c` sidecar for WebSeed (BEP 19) reliability and binary size (`PGM-1005`).
2. **Windows `exFAT` formatting**: decide between invoking Windows `format.com` / `FormatEx` (via `fmifs.dll`) vs. a pure-Rust `exFAT` formatter for zero-locale-dependency reliability (`PGM-1003`).
3. **Code signing certificates**: Windows SmartScreen and macOS Gatekeeper show scary warnings for unsigned installers that hurt everyday-user trust; plan for OV/EV signing or SignPath.io (free for AGPL/OSS projects) + Apple Developer notarization before public launch (`PGM-1008`).

## 11. Tickets

Tracked in [ROADMAP.md](../ROADMAP.md) under **Section 10 — Cross-Platform Pergamon Imager** (`PGM-1001`–`PGM-1008`).
