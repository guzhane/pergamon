# Pergamon Live USB Builder (`deploy/live/`)

Lean, reproducible Debian 12 (Bookworm) Live USB builder and runtime overlay for
Pergamon (`docs/LIVE_USB.md`).

## Contents

- `packages.list` — Minimal Debian 12 `minbase` package list (kernel, signed
  shim/GRUB, `cage` + `cog`, minimal GStreamer, `avahi-daemon`, `sqlite3`,
  `zstd`, `xz-utils`). Excludes Wi-Fi AP/non-free firmware, `openssh-server`,
  `network-manager`, and `chromium`.
- `build-live-image.sh` — Builds the 4-partition GPT disk image (`BIOS-BOOT`,
  `PERG-EFI`, `PERG-SYS`, `PERGAMON`) compressed to
  `pergamon-live-<version>-x86_64.img.zst` (`< 450 MiB`).
- `build-llama-server.sh` — Reproducible CMake build script for portable CPU-only
  `llama-server` (`GGML_NATIVE=OFF`, `GGML_AVX2=OFF`, `GGML_AVX512=OFF`,
  `GGML_FMA=OFF`, `GGML_F16C=OFF`).
- `overlay/` — Runtime files installed into the live rootfs:
  - `etc/systemd/network/20-wired.network` — Passive wired Ethernet DHCP + mDNS.
  - `etc/systemd/system/pergamon-data-mount.service` — `fsck -p` and mount
    `LABEL=PERGAMON` at `/mnt/pergamon`, ensuring `data/` ownership (`950:950`).
  - `etc/systemd/system/pergamon-first-boot.service` &
    `usr/local/libexec/pergamon/first-boot.sh` — Generates per-stick
    `admin_token` into `/mnt/pergamon/data/live/pergamon.toml` on first boot.
  - `etc/systemd/system/pergamon-keeper.service` &
    `usr/local/libexec/pergamon/keeper-start.sh` — Starts `llama-server` using
    `pergamon keeper-plan`, or exits `0` cleanly when dormant (`tier0`).
  - `usr/lib/systemd/system-generators/pergamon-memory-generator` — Generates
    `pergamon.service.d/10-memory.conf` with `MemoryHigh`/`MemoryMax` matching
    detected `MemTotal`.
- `test_live_config.sh` — Offline validation suite (no root, no network).

## Quick Check (Offline)

```bash
bash deploy/live/test_live_config.sh
```
