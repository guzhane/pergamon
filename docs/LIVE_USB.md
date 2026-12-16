# Pergamon Live USB — Specification

> **Status**: Approved design. Tracked in [ROADMAP.md](../ROADMAP.md) under **Section 9 — Pergamon Live USB** (`PGM-901`–`PGM-908`).

## 1. Summary

A Pergamon Live USB is a single thumb drive (reference size: 256 GB) that holds a lean bootable operating system, the Pergamon binaries, the Library Keeper runtime and models, and the full corpus. Flashing one stick gives you everything: plug it into a PC, boot, and the library opens straight into a full-screen local kiosk—while also serving any other device on the local Ethernet/LAN via mDNS—with no internet, no installation, and no prior setup.

The Live USB is a **packaging layer over the existing project**, not a fork. The server, the `.perg` format, the corpus pipeline, and the Pi appliance scripts stay as they are. The same stick must keep working in all three ways:

| Mode | How | Status |
| --- | --- | --- |
| **A. Boot it** | Boot an x86_64 PC from the stick; local kiosk and passive LAN server start automatically | New (`PGM-901`–`PGM-908`) |
| **B. Plug into a Pi** | A Pi set up with `deploy/appliance/setup-appliance.sh` mounts `LABEL=PERGAMON` (including optional Pi Ark Hotspot) | Works today; must keep working unchanged |
| **C. Run from a host** | Mount the stick on any running Linux machine and run the bundled static binary | Works today by hand; this spec adds `bin/run.sh` |

## 2. Goals

- **Flash and go**: one stick, zero setup steps after flashing, zero internet at any point after the stick is built.
- **Boot on commodity x86_64 PCs**, UEFI (including Secure Boot) and legacy BIOS.
- **Lean OS footprint**: stripped Debian `minbase` + `cage` + `cog` (WPE WebKit), targeting `< 450 MiB` compressed and a `2 GiB` A/B system partition.
- **Survive abuse**: the stick can be pulled or lose power at any moment without corrupting the system or the corpus.
- **Stay recoverable**: the corpus is readable without the bundled OS (modes B and C), because the OS will age faster than the data.
- **One layout, one pipeline**: the data partition is identical to the drive the Pi appliance already expects.

## 3. Non-goals

- **Not Tails.** No Tor, no amnesia, no anonymity guarantees. The stick persists notes, uploads, and wiki edits by default.
- **No Wi-Fi AP hotspot or non-free Wi-Fi firmware on the Live USB.** Booted PCs already have a local screen and keyboard, and x86 Wi-Fi AP drivers/regulatory domains are fragile. Ethernet + Avahi serves the LAN passively; Mode B Raspberry Pi deployments keep their existing Wi-Fi Ark Hotspot unchanged.
- **No Pi direct USB boot in v1.** Raspberry Pi 4/5 stays Mode B (plugging the stick into a Pi with its own SD card) for Phases 1–3.
- **Not "any device".** Apple Silicon Macs, phones, tablets, and most Chromebooks cannot boot it. They are served as *clients* over Ethernet/LAN (or via a Mode B Pi hotspot).
- **Not a general-purpose desktop.** The booted system runs Pergamon and nothing else.
- **No Windows or macOS host binaries** in this spec. Mode C is Linux-only until those release targets exist.
- **No downloadable 256 GB image.** The OS image is small (`< 450 MiB`); the corpus is built or fetched onto the stick by `pergamon-flash`.

## 4. Supported Hardware

| Device | Boot the stick? | Notes |
| --- | --- | --- |
| x86_64 PC, UEFI | Yes (Phase 1) | Secure Boot via Debian's signed shim, GRUB, and kernel; see [Open Questions](#10-open-questions) |
| x86_64 PC, legacy BIOS | Yes (Phase 1) | Hybrid GPT with a 1 MiB BIOS boot partition |
| Raspberry Pi with its own OS card | Mode B | Unchanged from today (`LABEL=PERGAMON`) |
| Apple Silicon, phones, tablets | No | Clients only |

**Minimum booted spec**: 2 GB RAM, 64-bit x86 CPU. Whether the Keeper runs is decided by the RAM rule in [Section 6.2](#62-keeper-tier-selection); with the compact bundle that works out to roughly 3.5–4 GB.

## 5. Disk Layout

GPT, five partitions (Option A — cross-platform corpus + journaled data):

| # | Label | GPT Type GUID | Filesystem | Size | Mount | Contents |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | — | BIOS boot (`21686148-...`) | none | 1 MiB | — | GRUB core image for legacy BIOS boot from GPT |
| 2 | `PERG-EFI` | EFI System (`C12A7328-...`) | FAT32 | 512 MiB | `/boot/efi` | Bootloader, and a kernel plus initramfs per installed OS image |
| 3 | `PERG-SYS` | Linux filesystem (`0FC63DAF-...`) | ext4, mounted read-only | 2 GiB | — | `live/filesystem.squashfs` (the OS), with room for a second image during A/B updates |
| 4 | `PERGAMON` | Microsoft Basic Data (`EBD0A0A2-...`) | exFAT | Remainder minus `PERG-DATA` | `/mnt/pergamon` | `packs/`, `models/`, `bin/`, `README.txt` |
| 5 | `PERG-DATA` | Linux filesystem (`0FC63DAF-...`) | ext4 | Proportional (`8 GiB` on 256 GB, `16 GiB` on 512 GB, `32 GiB` on 1 TB+) | `/mnt/pergamon/data` | `library.db` (SQLite WAL), Field Notes wiki, uploads, `live/pergamon.toml` |

### Why split `PERGAMON` (exFAT) and `PERG-DATA` (ext4)

Everyday users flash sticks from **Windows and macOS** using Pergamon Imager ([docs/IMAGER.md](./IMAGER.md)). Windows and macOS cannot natively mount `ext4`, and streaming 150–700 GiB of `.perg` files into a userspace `ext4` writer without OS filesystem support makes download resume fragile and prevents users from seeing `README.txt` or packs when plugging the stick into a desktop.

Splitting the data area gives the best of both worlds:

- **`PERGAMON` (`exFAT`)**: natively readable and writable on Windows, macOS, and Linux (kernel `exfat` driver, mounted with `uid=pergamon,gid=pergamon,umask=022`). The Imager writes and resumes 150–700 GiB of `.perg` packs and `.gguf` models directly to the mounted USB drive using normal OS file I/O, requiring zero host SSD scratch space. Plugging the stick into Windows or macOS shows a clean drive with `README.txt` and `packs/`.
- **`PERG-DATA` (`ext4`)**: holds all mutable state (`library.db` in SQLite WAL mode, Field Notes wiki, user uploads, and `live/pergamon.toml`), keeping full ext4 journaling, power-loss safety, and Unix permissions (`0640 root:pergamon` for `admin_token`). Because its GPT type GUID is `Linux filesystem` (`0FC63DAF-8483-4772-8E79-3D69D8477DE4`), Windows and macOS silently ignore it without showing a *"Format this disk?"* popup.
- **No `mkfs.ext4` required on Windows/macOS**: the Imager creates Partition 5 with the Linux Filesystem GUID and leaves it unformatted (or zeroed header). On first boot, the Live OS (or Pi mount hook) detects an unformatted `PERG-DATA` partition and runs `mkfs.ext4 -L PERG-DATA` automatically before mounting it at `/mnt/pergamon/data`.
- **Backwards compatibility (Mode B & legacy sticks)**: `setup-appliance.sh` and the Live OS mount `LABEL=PERGAMON` at `/mnt/pergamon` (auto-detecting `exfat` with `uid`/`gid` mount options or legacy `ext4`), and mount `LABEL=PERG-DATA` at `/mnt/pergamon/data` whenever present. Legacy single-partition `ext4` sticks without `PERG-DATA` continue to work unchanged.

### Additions to the `PERGAMON` partition

- `bin/<target>/pergamon`, `pergamon-get`, and `llama-server` for `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, and `armv7-unknown-linux-musleabihf` (no `llama-server` for armv7).
- `bin/run.sh`: detects the host architecture and starts `pergamon serve --profile auto --packs ../packs --data <data dir>` (mode C). An ordinary host user cannot write the service-owned `data/`, so the launcher uses `data/` when it is writable (run with `sudo`, or matching UID) and otherwise falls back to a data directory in the user's home, printing which one it chose. Packs are world-readable, so reading never needs privileges.
- `README.txt`: plain-text instructions for all three modes, for `pergamon export-sqlite` recovery, and for disabling Secure Boot if a future firmware revokes the stick's frozen signed boot chain. Readable without any Pergamon software.

### Ownership across modes

The stick moves between systems, so file ownership on `data/` must agree everywhere or notes written in one mode become read-only in another. Requirements:

- The `pergamon` user has one pinned UID/GID, used by the live image and by `setup-appliance.sh` for new installs.
- Both the live image and the Pi unit re-own `data/` **recursively on every mount**, not only the top-level directories (today's `ExecStartPre` re-owns only `packs/`, `data/`, and `models/` themselves). This also repairs sticks used with an older Pi install on a different UID.

### Root filesystem

The OS is a read-only squashfs with a tmpfs overlay. Nothing on the system partition is written at runtime, so pulling the stick cannot corrupt the OS. All writable state lives under `/mnt/pergamon/data`, where `library.db` already runs in WAL mode.

## 6. Boot-Time Behaviour

Target: library reachable within 60 seconds of the bootloader handing off, on a USB 3.0 port.

1. Bootloader starts the kernel with the squashfs root and tmpfs overlay.
2. `PERGAMON` is checked (`fsck -p` / `fsck.exfat -a`) and mounted at `/mnt/pergamon`. If Partition 5 (`PERG-DATA`) is present and unformatted, it is initialized once with `mkfs.ext4 -L PERG-DATA`; it is then checked (`fsck -p`) and mounted at `/mnt/pergamon/data`.
3. Ownership fix-up on `data/` (every boot), then the **first-boot service** (once per stick, see [6.4](#64-first-boot)).
4. `pergamon.service` starts with `--profile auto` (Phase 1 ships a fixed `--profile pi4` until `PGM-904` lands).
5. `pergamon-keeper.service` starts `llama-server` if a tier above 0 was selected.
6. Local kiosk (`cage` + `cog`) starts on the display pointing at `http://127.0.0.1:8080`; Ethernet DHCP + Avahi (`http://pergamon.local:8080`) runs passively in the background when a cable is connected.

### 6.1 Hardware profile auto-selection

Today `pergamon serve` defaults to `pi3` (`HardwareProfile::default()` in `crates/pergamon-core/src/config.rs`) and has no hardware detection. Add `--profile auto`:

| Detected RAM (`MemTotal`) | Profile |
| --- | --- |
| < 768 MiB | `pi-zero` |
| < 2 GiB | `pi3` |
| < 6 GiB | `pi4` |
| < 12 GiB | `pi5` |
| ≥ 12 GiB | `desktop` |

Worker threads are additionally capped at the detected CPU count. `auto` is opt-in; the default stays `pi3` so existing deployments do not change. The resolved profile is logged at startup and shown by `pergamon config show`.

The stock unit hard-codes `MemoryMax=128M`, which would throttle the larger profiles. The live image ships a generator that writes a systemd drop-in at boot with `MemoryHigh`/`MemoryMax` matching the resolved profile (the values already listed in the unit's comments).

### 6.2 Keeper tier selection

The tier is the **lowest** of three limits:

1. The profile's default tier (`default_keeper_tier()`).
2. What fits in RAM: the model's `ram_mb` must fit in `MemTotal` minus a fixed 1.5 GiB reservation for the kernel, the tmpfs overlay, `cog` (WPE WebKit), and the server. The compact model (`ram_mb=1600`) therefore needs about 3.5–4 GB. The reservation is a starting value to be tuned by measurement.
3. What is actually present in `models/`. The `256gb` preset ships only the compact bundle (Qwen2.5-1.5B plus BGE embeddings, tier 2), so a `desktop` profile that would default to tier 3 falls back to tier 2.

If nothing fits, the Keeper stays disabled and its UI stays hidden, which is the existing behaviour when the sidecar is absent. `llama-server` runs CPU-only and is built for a portable baseline instruction set (no AVX2/AVX-512 requirement), so older CPUs do not crash with illegal-instruction errors; GPU acceleration is out of scope.

### 6.3 Networking

- **Local kiosk first**: the booted PC serves itself locally over loopback (`127.0.0.1:8080`) with zero network hardware required.
- **Passive Ethernet / LAN**: `systemd-networkd` runs DHCP on wired Ethernet interfaces (`en*`/`eth*`) when plugged into a router or switch; `avahi-daemon` advertises `http://pergamon.local:8080` so other devices on the LAN can connect.
- **No Wi-Fi hotspot or non-free Wi-Fi firmware**: `hostapd`, `dnsmasq`, `iw`, `network-manager`, and non-free Wi-Fi firmware blobs are omitted from the Live USB image. Existing Raspberry Pi appliances (`setup-appliance.sh --hotspot`) retain full Ark Hotspot support unchanged.

### 6.4 First boot

State that must be unique per stick is generated on first boot and stored on the data partition, never baked into the image:

- `admin_token` (random 32 hex), written to `data/live/pergamon.toml` with `0640 root:pergamon`. A token in the image would be the same secret on every stick ever flashed.
- The image's `/etc/pergamon/pergamon.toml` is a symlink to `/mnt/pergamon/data/live/pergamon.toml`, so the stock unit's `--config /etc/pergamon/pergamon.toml` works unchanged. A Pi in mode B keeps using its own `/etc/pergamon/pergamon.toml` and ignores `data/live/`.
- Machine ID is regenerated each boot in the tmpfs overlay. No SSH server is installed.

## 7. Image Build

A new `deploy/live/` directory builds the OS image.

- **Base**: Stripped Debian stable with `live-build` (`minbase` variant, `--apt-recommends false`, `/usr/share/doc`, `/usr/share/man`, and unused locales stripped, compressed with Zstd-22 or XZ squashfs). The appliance scripts are written against Debian 12 (Bookworm); pick the current stable release at implementation time and re-test the kiosk script against it.
- **Packages are baked at build time.** `setup-appliance.sh` installs with `apt-get` during setup, which requires internet. The live image installs a lean kiosk/appliance set (`cage`, `cog` + WPE WebKit, minimal GStreamer plugins for AV1/H.264 video, `avahi-daemon`, `sqlite3`, `zstd`, `xz-utils`, and stock KMS/modesetting display drivers) in the build, and boot performs configuration only. Swapping `chromium` for `cog` avoids ~400–600 MB of browser/Mesa bloat and lowers RAM use on 2–4 GB machines; `kiosk-launch.sh` prefers `cog` when installed and keeps `chromium` as a fallback for existing Pi installs.
- **No third copy of the scripts.** `cloud-init.yaml` already inlines copies of `kiosk-launch.sh` and `ark-hotspot-fallback.sh`. The live build installs the standalone files from `deploy/appliance/` directly. Refactor `setup-appliance.sh` into three separable stages: (1) package install, (2) static configuration (users, units, script install), (3) per-device configuration (admin token, optional Pi hotspot config, `pergamon.toml`). On a Pi all three run at setup, as today. The live build runs only stage 2, with packages supplied by `live-build`; stage 3 runs on the stick at first boot, so no secret is baked into the image.
- **Kernel**: the distro's stock signed kernel. No custom kernel, so the Secure Boot chain stays intact.
- **Reproducibility**: pin the Debian snapshot date so two builds of the same tag produce the same package set.
- **Release artifact**: `pergamon-live-<version>-x86_64.img.zst`, target under **450 MiB**, published by `release.yml` with a BLAKE3 digest and Ed25519 signature alongside the existing tarballs.

## 8. Flashing and Updating

### 8.1 `pergamon-flash`

A script (later a subcommand) that turns a blank stick into a Live USB:

1. Refuse to run without an explicit device path and a typed confirmation of the device's model and size. Never auto-pick a device; never accept the disk holding the running root filesystem.
2. Write the GPT, the OS image to partitions 1–3, and create `PERGAMON` on the remainder.
3. Copy the per-architecture binaries and `README.txt`.
4. Populate the corpus by one of: running `download_corpus.sh --preset 256gb --dest <mount> --scratch <host dir>` (with `--country` / `--lang` passed through), or copying packs from an existing `PERGAMON` drive. The pipeline's scratch and raw cache default to `<dest>/.scratch`, and single raw sources exceed 100 GiB (the Khan Academy ZIM is ~168 GiB), so the flasher must always place `--scratch` on the host's disk, check that disk's free space first, and never stage raw dumps on the stick.
5. Run `pergamon verify` over the result.

### 8.2 Cloning

`pergamon-flash --clone-from <booted-or-mounted stick>` duplicates a stick with no internet, so one stick can seed others. The clone gets a fresh `admin_token` and, by default, an empty `data/` (user notes are copied only with `--with-data`).

### 8.3 Updating

- **OS**: write the new squashfs next to the old one on `PERG-SYS` and its kernel and initramfs next to the old ones on `PERG-EFI`, switch the bootloader entry, and keep the previous squashfs with its matching kernel and initramfs as a fallback entry. `PERGAMON` is never touched.
- **Packs**: unchanged from today (`pergamon-get`, `.perg-delta` sneakernet sync).
- An update is never required. A stick must keep working indefinitely on the version it was flashed with.

## 9. Size Budget

A "256 GB" stick holds about 238 GiB.

| Item | Budget |
| --- | --- |
| BIOS boot + `PERG-EFI` | 0.5 GiB |
| `PERG-SYS` (two lean x86_64 OS images) | 2 GiB |
| Binaries and `llama-server`, three architectures | 0.5 GiB |
| `PERG-DATA` (`ext4` partition for `data/`: notes, uploads, wiki, `live/pergamon.toml`) | 8 GiB |
| exFAT / ext4 filesystem overhead | ~1 GiB |
| **Available on `PERGAMON` for the preset output (packs and models)** | **~226 GiB** |
| `--preset 256gb` output, including the Part 8 compact Keeper models (~1.1 GiB) | **To be measured (`PGM-907`)** |

No measured total for the `256gb` preset exists in the repo. Measuring it is gated by `PGM-907`; if it exceeds ~226 GiB the preset must be trimmed, not the reservations.

### 9.1 Hybrid Indexing for Higher Corpus Density

On text-heavy `.perg` packs, the FTS5 inverted index accounts for roughly **25–40%** of total pack size even under `detail=column`. To pack substantially more content (e.g., illustrated Wikipedia, a second language, or additional video/reference corpora) into the ~229 GiB budget without sacrificing recall where exact terms matter, `pergamon build` and `pergamon repack` support a per-pack `--index-mode` flag (`PGM-906`):

| Mode | What is indexed in FTS5 | Target Packs | Expected Savings |
| --- | --- | --- | --- |
| `full` *(default)* | Full document body (`detail=column` or `full`) | Medicine, Survival/Craft Manuals, iFixit, Engineering, Computing/Man pages/RFCs (Parts 1–4) | Baseline — preserves exact recall for dosages, part numbers, error codes, and Keeper RAG citations |
| `keywords` | Title, redirects, categories, `h2`/`h3` headings, bolded terms/infobox values, metadata, and top-K high-IDF keywords extracted at build time (pure Rust, no LLM) | Wikipedia (Part 7), Wikibooks/Wikiversity, Culture/History Q&A | ~25–35% smaller packs; ~95% lookup recall at ~10% of the index size |
| `metadata` | Title, author/source, tags, chapter headings, and top-K theme keywords | Project Gutenberg 75k books (Part 6), bulk literature | ~30–40% smaller packs |

## 10. Open Questions

These are unverified and must be resolved by experiment during the phase that depends on them:

1. **Secure Boot**: confirm that a `live-build` image using Debian's signed shim, GRUB, and kernel boots with Secure Boot enabled on typical laptops, with no custom-signed components. A stick's boot chain is frozen at flash time and may be revoked by later firmware updates, so disabling Secure Boot must remain a documented fallback. (`PGM-901`)
2. **`cog` / WPE WebKit compatibility**: verify that PMTiles Canvas maps, SSE Keeper streaming, and AV1/H.264 instructional video playback (via minimal GStreamer plugins) all work reliably in `cog` inside `cage` on Debian stable without pulling in full desktop/GPU stacks. (`PGM-901`)
3. **Legacy BIOS mechanics**: confirm the GRUB BIOS-boot-partition approach in [Section 5](#5-disk-layout) boots on real pre-UEFI machines and coexists with the signed UEFI path on one stick. (`PGM-901`)
4. **Flash endurance**: `library.db` WAL writes and uploads land on consumer flash. Decide whether `data/` needs write-reduction measures (`noatime`, larger WAL checkpoints) beyond what exists. (`PGM-903`)
5. **Recursive `chown` cost**: re-owning `data/` on every mount is cheap for notes but may be slow with many uploads; measure, and switch to a marker-file check if needed. (`PGM-903`)
6. **USB 2.0 ports**: measure boot time and search latency on USB 2.0, where the 60-second target may not hold. (`PGM-901`)

## 11. Deferred / Future Ideas

- **Pi 4 / 5 direct USB boot from the same stick**: sharing the ESP with Pi firmware and adding an `aarch64` squashfs to `PERG-SYS` (would likely bump `PERG-SYS` to 3 GiB). Deferred; Pi remains supported via Mode B.
- **UI "deep scan this pack" fallback**: sequential solid-block grep in `pergamon-server` when a `keywords` or `metadata` search returns zero hits. Deferred beyond `PGM-906`.

## 12. Tickets

Tracked in [ROADMAP.md](../ROADMAP.md) under **Section 9 — Pergamon Live USB** (`PGM-901`–`PGM-908`).
