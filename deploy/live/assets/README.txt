PERGAMON LIVE USB — README
==========================

This drive contains a complete, self-contained Pergamon offline library:
a bootable x86_64 Linux system, multi-architecture static binaries, `.perg`
knowledge packs, and Library Keeper models.

All three operating modes use the same `PERGAMON` data partition.

------------------------------------------------------------------------
MODE A: Boot an x86_64 PC directly from the stick
------------------------------------------------------------------------
1. Plug the stick into an x86_64 PC (USB 3.0 recommended; minimum 2 GB RAM).
2. Open the firmware boot menu (usually F12, F11, F8, Esc, or Del at power-on)
   and select this USB drive.
   - Supports both UEFI (including Secure Boot via Debian's signed shim + GRUB)
     and Legacy BIOS (hybrid GPT with BIOS-BOOT partition).
3. The system boots into a read-only SquashFS OS and opens a full-screen
   local kiosk at http://127.0.0.1:8080 automatically.
4. If an Ethernet cable is connected, the stick also advertises the library
   passively on the local network via mDNS at:
     http://pergamon.local:8080

------------------------------------------------------------------------
MODE B: Plug into a Raspberry Pi appliance
------------------------------------------------------------------------
1. On a Raspberry Pi configured with `deploy/appliance/setup-appliance.sh`,
   simply plug in this USB drive.
2. The Pi automatically mounts the `LABEL=PERGAMON` partition at
   `/mnt/pergamon` and serves `packs/`, `models/`, and `data/`.
3. Pi Ark Hotspot and Pi-specific `/etc/pergamon/pergamon.toml` settings
   continue to work unchanged (`data/live/` is ignored by the Pi).

------------------------------------------------------------------------
MODE C: Run from any Linux host (`./bin/run.sh`)
------------------------------------------------------------------------
1. Mount this drive's `PERGAMON` partition on any Linux host (x86_64,
   aarch64/arm64, or armv7l/armhf).
2. Run:
     ./bin/run.sh
3. `bin/run.sh` automatically detects your CPU architecture, picks the matching
   static binary in `bin/<target>/pergamon`, and starts:
     pergamon serve --profile auto --packs <stick>/packs --data <data_dir>
4. Unprivileged user fallback:
   The stick's `data/` directory is owned by the appliance `pergamon` user.
   If `data/` is writable (e.g. matching UID or `sudo`), `bin/run.sh` uses
   `<stick>/data`. If you are an ordinary unprivileged user and `<stick>/data`
   is not writable, `bin/run.sh` automatically falls back to:
     ${XDG_DATA_HOME:-$HOME/.local/share}/pergamon
   and prints which data directory was selected. Packs are world-readable, so
   browsing and searching never require root privileges.

------------------------------------------------------------------------
50-YEAR RECOVERY (without Pergamon OS)
------------------------------------------------------------------------
The OS will age faster than the data. Your `.perg` packs and `data/` remain
standard, open formats:
- Use `pergamon export-sqlite` (via Mode C `./bin/<target>/pergamon export-sqlite`)
  to extract pack contents into standard SQLite databases.
- Standard tools `sqlite3`, `zstd`, and `xz` can also inspect `data/library.db`
  and decompress `.perg` / SquashFS archives directly on any future system.

------------------------------------------------------------------------
SECURE BOOT TROUBLESHOOTING
------------------------------------------------------------------------
Mode A uses Debian's signed shim, GRUB, and kernel for Secure Boot. Because
a Live USB's boot chain is frozen at flash time, a future motherboard firmware
update could revoke the signing key or SBAT generation on an older stick.

If a machine refuses to boot with a Secure Boot / security violation error:
1. Enter the PC's UEFI/BIOS setup (usually F2, F10, or Del at power-on).
2. Disable "Secure Boot" under the Security or Boot tab.
3. Save and exit, then boot from the USB drive again.
