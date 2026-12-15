#!/usr/bin/env bash
# Pergamon Live USB Image Builder (Debian 12 Bookworm)
#
# Builds a dual-boot (UEFI Secure Boot + Legacy BIOS) 4-partition GPT disk
# image compressed to pergamon-live-<version>-x86_64.img.zst (< 450 MiB).

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/../.." && pwd)"

VERSION="dev"
OUTPUT_PATH=""
DEBIAN_RELEASE="bookworm"
DEBIAN_SNAPSHOT="${DEBIAN_SNAPSHOT:-20250601T000000Z}"
SQUASHFS_COMP="zstd"
PERGAMON_BIN=""
LLAMA_SERVER_BIN=""
DRY_RUN=0

MAX_COMPRESSED_BYTES=471859200 # 450 MiB

usage() {
  cat <<'EOF'
Usage: build-live-image.sh [OPTIONS]

Options:
  --version <VER>              Release version tag (default: dev)
  --output <PATH>              Output .img.zst path (default: ./pergamon-live-<VER>-x86_64.img.zst)
  --debian-release <RELEASE>   Debian release codename (default: bookworm)
  --snapshot <TIMESTAMP>       snapshot.debian.org timestamp (default: 20250601T000000Z, "" to disable)
  --squashfs-comp <zstd|xz>    SquashFS compression algorithm (default: zstd)
  --pergamon-bin <PATH>        Path to static pergamon binary to bundle
  --llama-server-bin <PATH>    Path to portable llama-server binary to bundle
  --dry-run                    Print the exact build plan without requiring root or network
  -h, --help                   Show this help message
EOF
}

log() {
  printf '[pergamon-live-build] %s\n' "$*"
}

die() {
  printf '[pergamon-live-build] ERROR: %s\n' "$*" >&2
  exit 1
}

parse_args() {
  while (( $# > 0 )); do
    case "$1" in
      --version)
        [[ $# -ge 2 ]] || die "--version requires a value"
        VERSION="$2"
        shift 2
        ;;
      --version=*)
        VERSION="${1#*=}"
        shift
        ;;
      --output)
        [[ $# -ge 2 ]] || die "--output requires a value"
        OUTPUT_PATH="$2"
        shift 2
        ;;
      --output=*)
        OUTPUT_PATH="${1#*=}"
        shift
        ;;
      --debian-release)
        [[ $# -ge 2 ]] || die "--debian-release requires a value"
        DEBIAN_RELEASE="$2"
        shift 2
        ;;
      --debian-release=*)
        DEBIAN_RELEASE="${1#*=}"
        shift
        ;;
      --snapshot)
        [[ $# -ge 2 ]] || die "--snapshot requires a value"
        DEBIAN_SNAPSHOT="$2"
        shift 2
        ;;
      --snapshot=*)
        DEBIAN_SNAPSHOT="${1#*=}"
        shift
        ;;
      --squashfs-comp)
        [[ $# -ge 2 ]] || die "--squashfs-comp requires a value"
        SQUASHFS_COMP="$2"
        shift 2
        ;;
      --squashfs-comp=*)
        SQUASHFS_COMP="${1#*=}"
        shift
        ;;
      --pergamon-bin)
        [[ $# -ge 2 ]] || die "--pergamon-bin requires a value"
        PERGAMON_BIN="$2"
        shift 2
        ;;
      --pergamon-bin=*)
        PERGAMON_BIN="${1#*=}"
        shift
        ;;
      --llama-server-bin)
        [[ $# -ge 2 ]] || die "--llama-server-bin requires a value"
        LLAMA_SERVER_BIN="$2"
        shift 2
        ;;
      --llama-server-bin=*)
        LLAMA_SERVER_BIN="${1#*=}"
        shift
        ;;
      --dry-run)
        DRY_RUN=1
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "Unknown option: $1 (use --help for usage)"
        ;;
    esac
  done

  case "${SQUASHFS_COMP}" in
    zstd|xz) ;;
    *) die "Invalid --squashfs-comp '${SQUASHFS_COMP}': expected zstd or xz" ;;
  esac

  if [[ -z "${OUTPUT_PATH}" ]]; then
    OUTPUT_PATH="${PWD}/pergamon-live-${VERSION}-x86_64.img.zst"
  fi
}

mirror_args() {
  if [[ -n "${DEBIAN_SNAPSHOT}" ]]; then
    local snap_url="https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/"
    local sec_url="https://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}/"
    printf '%s\n' \
      "--mirror-bootstrap" "${snap_url}" \
      "--mirror-chroot" "${snap_url}" \
      "--mirror-chroot-security" "${sec_url}" \
      "--mirror-binary" "${snap_url}" \
      "--mirror-binary-security" "${sec_url}"
  fi
}

print_plan() {
  cat <<EOF
Pergamon Live USB Build Plan (dry-run)
  Version:            ${VERSION}
  Debian release:     ${DEBIAN_RELEASE} (minbase, --apt-recommends false)
  Debian snapshot:    ${DEBIAN_SNAPSHOT:-none (live mirror)}
  SquashFS comp:      ${SQUASHFS_COMP}
  Packages list:      ${SCRIPT_DIR}/packages.list
  Overlay dir:        ${SCRIPT_DIR}/overlay
  Appliance setup:    deploy/appliance/setup-appliance.sh --stage 2 --live-mode --kiosk --profile auto
  Pergamon bin:       ${PERGAMON_BIN:-<optional/unset>}
  llama-server bin:   ${LLAMA_SERVER_BIN:-<optional/unset>}
  GPT layout:
    1: 1 MiB   BIOS boot (ef02) + grub-install --target=i386-pc
    2: 512 MiB FAT32 PERG-EFI (ef00) + UEFI signed shim/GRUB + slot-a/slot-b grub.cfg
    3: 2 GiB   ext4 PERG-SYS + live/slot-a/filesystem.squashfs
    4: 64 MiB  ext4 PERGAMON placeholder (expanded by pergamon-flash)
  Output artifact:    ${OUTPUT_PATH}
  Size budget:        < ${MAX_COMPRESSED_BYTES} bytes (450 MiB)
EOF
}

write_grub_cfg() {
  local cfg_path="$1"
  cat > "${cfg_path}" <<'EOF'
set timeout=3
set default=0

set slot_a_label="Pergamon Live USB (Slot A)"
set slot_b_label="Pergamon Live USB (Slot B - Fallback)"

menuentry "${slot_a_label}" --id slot-a {
  search --no-floppy --label --set=sysroot PERG-SYS
  linux /slot-a/vmlinuz boot=live components quiet splash live-media-path=/live/slot-a persistence=read-only
  initrd /slot-a/initrd.img
}

menuentry "${slot_b_label}" --id slot-b {
  search --no-floppy --label --set=sysroot PERG-SYS
  linux /slot-b/vmlinuz boot=live components quiet splash live-media-path=/live/slot-b persistence=read-only
  initrd /slot-b/initrd.img
}
EOF
}

write_chroot_hook() {
  local hook_path="$1"
  cat > "${hook_path}" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

# Strip documentation, man pages, and unused locales to stay under 450 MiB.
rm -rf /usr/share/doc/* /usr/share/man/* /usr/share/info/* /usr/share/groff/*
find /usr/share/locale -mindepth 1 -maxdepth 1 ! -name 'en*' ! -name 'C.UTF-8' -exec rm -rf {} + || true
rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/*.deb

# Configure Pergamon appliance in live mode (stage 2 only: zero internet, zero secrets).
if [[ -x /opt/pergamon-src/deploy/appliance/setup-appliance.sh ]]; then
  /opt/pergamon-src/deploy/appliance/setup-appliance.sh \
    --stage 2 \
    --live-mode \
    --kiosk \
    --profile auto
fi

# Enable live-specific systemd units & networkd.
systemctl enable systemd-networkd.service || true
systemctl enable systemd-resolved.service || true
systemctl enable pergamon-data-mount.service || true
systemctl enable pergamon-first-boot.service || true
systemctl enable pergamon-keeper.service || true

# Ensure machine-id is empty so systemd regenerates it in tmpfs on each boot.
: > /etc/machine-id
rm -f /var/lib/dbus/machine-id

# Safety check: no admin_token may ever be baked into the squashfs image.
if [[ -f /etc/pergamon/pergamon.toml ]] && [[ ! -L /etc/pergamon/pergamon.toml ]]; then
  if grep -q 'admin_token' /etc/pergamon/pergamon.toml; then
    echo "ERROR: admin_token must not exist in live image!" >&2
    exit 1
  fi
fi

rm -rf /opt/pergamon-src
EOF
  chmod 0755 "${hook_path}"
}

build_image() {
  (( EUID == 0 )) || die "Building the disk image requires root (or pass --dry-run)."

  local cmd
  for cmd in lb sgdisk mkfs.vfat mkfs.ext4 losetup grub-install mksquashfs zstd; do
    command -v "${cmd}" >/dev/null 2>&1 || die "Required tool not found: ${cmd}"
  done

  [[ -f "${SCRIPT_DIR}/packages.list" ]] || die "Missing ${SCRIPT_DIR}/packages.list"

  local workdir
  workdir="$(mktemp -d /tmp/pergamon-live-build.XXXXXX)"
  trap 'rm -rf "${workdir}"' EXIT

  local lb_dir="${workdir}/lb"
  mkdir -p "${lb_dir}"

  local -a extra_mirrors=()
  mapfile -t extra_mirrors < <(mirror_args)

  pushd "${lb_dir}" >/dev/null
  lb config \
    --architecture amd64 \
    --distribution "${DEBIAN_RELEASE}" \
    --archive-areas "main contrib non-free-firmware" \
    --debootstrap-options "--variant=minbase" \
    --apt-recommends false \
    --binary-images none \
    --chroot-filesystem squashfs \
    --squashfs-options "-comp ${SQUASHFS_COMP}" \
    "${extra_mirrors[@]}"

  mkdir -p config/package-lists config/includes.chroot/opt/pergamon-src config/hooks/live
  grep -vE '^\s*(#|$)' "${SCRIPT_DIR}/packages.list" > config/package-lists/pergamon.list.chroot

  cp -a "${SCRIPT_DIR}/overlay/." config/includes.chroot/
  cp -a "${REPO_ROOT}/deploy" config/includes.chroot/opt/pergamon-src/

  if [[ -n "${PERGAMON_BIN}" ]]; then
    [[ -x "${PERGAMON_BIN}" ]] || die "Pergamon binary not executable: ${PERGAMON_BIN}"
    install -d -m 0755 config/includes.chroot/usr/local/bin
    install -m 0755 "${PERGAMON_BIN}" config/includes.chroot/usr/local/bin/pergamon
  fi

  if [[ -n "${LLAMA_SERVER_BIN}" ]]; then
    [[ -x "${LLAMA_SERVER_BIN}" ]] || die "llama-server binary not executable: ${LLAMA_SERVER_BIN}"
    install -d -m 0755 config/includes.chroot/usr/local/bin
    install -m 0755 "${LLAMA_SERVER_BIN}" config/includes.chroot/usr/local/bin/llama-server
  fi

  write_chroot_hook "config/hooks/live/0900-pergamon-live.hook.chroot"

  lb bootstrap
  lb chroot
  popd >/dev/null

  local chroot_dir="${lb_dir}/chroot"
  local squashfs="${workdir}/filesystem.squashfs"
  if [[ "${SQUASHFS_COMP}" == "zstd" ]]; then
    mksquashfs "${chroot_dir}" "${squashfs}" -comp zstd -Xcompression-level 19 -noappend
  else
    mksquashfs "${chroot_dir}" "${squashfs}" -comp xz -b 1M -noappend
  fi

  local vmlinuz initrd
  vmlinuz="$(find "${chroot_dir}/boot" -maxdepth 1 -name 'vmlinuz-*' | sort -V | tail -n1)"
  initrd="$(find "${chroot_dir}/boot" -maxdepth 1 -name 'initrd.img-*' | sort -V | tail -n1)"
  [[ -n "${vmlinuz}" && -n "${initrd}" ]] || die "Kernel or initrd missing in chroot /boot"

  # Assemble 4-partition GPT disk image:
  #   p1: 1 MiB BIOS boot (ef02)
  #   p2: 512 MiB FAT32 PERG-EFI (ef00)
  #   p3: 2 GiB ext4 PERG-SYS
  #   p4: 64 MiB ext4 PERGAMON placeholder
  local raw_img="${workdir}/pergamon-live.img"
  truncate -s 2650M "${raw_img}"

  sgdisk --zap-all "${raw_img}"
  sgdisk -n 1:2048:+1M    -t 1:ef02 -c 1:"BIOS-BOOT" "${raw_img}"
  sgdisk -n 2:0:+512M    -t 2:ef00 -c 2:"PERG-EFI"  "${raw_img}"
  sgdisk -n 3:0:+2048M   -t 3:8300 -c 3:"PERG-SYS"  "${raw_img}"
  sgdisk -n 4:0:+64M     -t 4:8300 -c 4:"PERGAMON"  "${raw_img}"

  local loop_dev
  loop_dev="$(losetup --find --show --partscan "${raw_img}")"
  trap 'losetup -d "${loop_dev}" 2>/dev/null || true; rm -rf "${workdir}"' EXIT

  mkfs.vfat -F 32 -n "PERG-EFI" "${loop_dev}p2"
  mkfs.ext4 -F -L "PERG-SYS" "${loop_dev}p3"
  mkfs.ext4 -F -m 0 -L "PERGAMON" "${loop_dev}p4"

  local efi_mnt="${workdir}/mnt-efi"
  local sys_mnt="${workdir}/mnt-sys"
  mkdir -p "${efi_mnt}" "${sys_mnt}"

  mount "${loop_dev}p2" "${efi_mnt}"
  mount "${loop_dev}p3" "${sys_mnt}"
  trap 'umount "${efi_mnt}" "${sys_mnt}" 2>/dev/null || true; losetup -d "${loop_dev}" 2>/dev/null || true; rm -rf "${workdir}"' EXIT

  mkdir -p "${efi_mnt}/EFI/BOOT" "${efi_mnt}/boot/grub" "${efi_mnt}/slot-a"
  cp -f "${vmlinuz}" "${efi_mnt}/slot-a/vmlinuz"
  cp -f "${initrd}" "${efi_mnt}/slot-a/initrd.img"
  write_grub_cfg "${efi_mnt}/boot/grub/grub.cfg"

  # Install signed UEFI shim + GRUB and Legacy BIOS GRUB core.
  if [[ -f "${chroot_dir}/usr/lib/shim/shimx64.efi.signed" ]]; then
    cp -f "${chroot_dir}/usr/lib/shim/shimx64.efi.signed" "${efi_mnt}/EFI/BOOT/BOOTX64.EFI"
  fi
  if [[ -f "${chroot_dir}/usr/lib/grub/x86_64-efi-signed/grubx64.efi.signed" ]]; then
    cp -f "${chroot_dir}/usr/lib/grub/x86_64-efi-signed/grubx64.efi.signed" "${efi_mnt}/EFI/BOOT/grubx64.efi"
  fi

  grub-install \
    --target=i386-pc \
    --boot-directory="${efi_mnt}/boot" \
    --modules="part_gpt fat ext2 search search_label linux normal boot" \
    --no-nvram \
    "${loop_dev}"

  mkdir -p "${sys_mnt}/live/slot-a"
  cp -f "${squashfs}" "${sys_mnt}/live/slot-a/filesystem.squashfs"

  sync
  umount "${efi_mnt}" "${sys_mnt}"
  losetup -d "${loop_dev}"

  mkdir -p "$(dirname -- "${OUTPUT_PATH}")"
  zstd -T0 -19 -f "${raw_img}" -o "${OUTPUT_PATH}"

  local size_bytes
  size_bytes="$(stat -c%s "${OUTPUT_PATH}")"
  log "Compressed image size: ${size_bytes} bytes (budget: ${MAX_COMPRESSED_BYTES} bytes)"
  if (( size_bytes >= MAX_COMPRESSED_BYTES )); then
    die "Compressed image (${size_bytes} bytes) exceeds 450 MiB budget (${MAX_COMPRESSED_BYTES} bytes)"
  fi

  log "Live USB image built successfully: ${OUTPUT_PATH}"
}

main() {
  parse_args "$@"
  if (( DRY_RUN == 1 )); then
    print_plan
    exit 0
  fi
  build_image
}

main "$@"
