#!/usr/bin/env bash
# Offline validation suite for deploy/live/ (no root, no network).

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

fail() {
  printf '[test_live_config] FAIL: %s\n' "$*" >&2
  exit 1
}

pass() {
  printf '[test_live_config] PASS: %s\n' "$*"
}

TMP_ROOT="$(mktemp -d /tmp/pergamon-live-test.XXXXXX)"
trap 'rm -rf "${TMP_ROOT}"' EXIT

# 1. Syntax check all shell scripts and pergamon-memory-generator.
for f in \
  "${SCRIPT_DIR}/build-live-image.sh" \
  "${SCRIPT_DIR}/build-llama-server.sh" \
  "${SCRIPT_DIR}/test_live_config.sh" \
  "${SCRIPT_DIR}/overlay/usr/local/libexec/pergamon/first-boot.sh" \
  "${SCRIPT_DIR}/overlay/usr/local/libexec/pergamon/keeper-start.sh" \
  "${SCRIPT_DIR}/overlay/usr/local/libexec/pergamon/mount-pergamon.sh" \
  "${SCRIPT_DIR}/overlay/usr/lib/systemd/system-generators/pergamon-memory-generator"
do
  bash -n "${f}" || fail "bash -n failed on ${f}"
  [[ -x "${f}" ]] || fail "Expected executable bit on ${f}"
done
pass "bash -n and +x checks on all scripts"

# 2. Verify packages.list inclusions and exclusions (ignoring comments).
pkg_lines="$(grep -vE '^\s*(#|$)' "${SCRIPT_DIR}/packages.list")"

for required in cage cog shim-signed avahi-daemon sqlite3 zstd xz-utils exfatprogs; do
  printf '%s\n' "${pkg_lines}" | grep -qx "${required}" \
    || fail "packages.list missing required package: ${required}"
done

for forbidden in hostapd dnsmasq iw network-manager openssh-server chromium firmware-iwlwifi; do
  if printf '%s\n' "${pkg_lines}" | grep -qx "${forbidden}"; then
    fail "packages.list must NOT include forbidden package: ${forbidden}"
  fi
done
pass "packages.list inclusions and exclusions"

# 3. Verify --dry-run outputs for build-live-image.sh and build-llama-server.sh.
live_dry="$("${SCRIPT_DIR}/build-live-image.sh" --dry-run)"
printf '%s\n' "${live_dry}" | grep -qF -- "--stage 2 --live-mode" \
  || fail "build-live-image.sh --dry-run missing '--stage 2 --live-mode'"

llama_dry="$("${SCRIPT_DIR}/build-llama-server.sh" --dry-run)"
printf '%s\n' "${llama_dry}" | grep -qF -- "GGML_AVX2=OFF" \
  || fail "build-llama-server.sh --dry-run missing 'GGML_AVX2=OFF'"
pass "build-live-image.sh --dry-run and build-llama-server.sh --dry-run"

# 4. Test pergamon-memory-generator against synthetic /proc/meminfo files.
MEM_GEN="${SCRIPT_DIR}/overlay/usr/lib/systemd/system-generators/pergamon-memory-generator"
check_mem_case() {
  local mem_mib="$1"
  local exp_high="$2"
  local exp_max="$3"
  local mem_kb=$(( mem_mib * 1024 ))
  local meminfo="${TMP_ROOT}/meminfo_${mem_mib}"
  local gen_dir="${TMP_ROOT}/gen_${mem_mib}"

  printf 'MemTotal:       %d kB\nMemFree:        1024 kB\n' "${mem_kb}" > "${meminfo}"
  mkdir -p "${gen_dir}"
  PERGAMON_MEMINFO_PATH="${meminfo}" "${MEM_GEN}" "${gen_dir}"

  local conf="${gen_dir}/pergamon.service.d/10-memory.conf"
  [[ -f "${conf}" ]] || fail "Generator did not create ${conf} for ${mem_mib} MiB"
  grep -qx "MemoryHigh=${exp_high}" "${conf}" || fail "${mem_mib} MiB: expected MemoryHigh=${exp_high}"
  grep -qx "MemoryMax=${exp_max}" "${conf}" || fail "${mem_mib} MiB: expected MemoryMax=${exp_max}"
}

check_mem_case 512   "96M"  "128M"
check_mem_case 1024  "96M"  "128M"
check_mem_case 4096  "192M" "256M"
check_mem_case 8192  "384M" "512M"
check_mem_case 16384 "384M" "512M"
pass "pergamon-memory-generator across 512/1024/4096/8192/16384 MiB"

# 5. Test first-boot.sh on two separate temp directories + idempotency.
FIRST_BOOT="${SCRIPT_DIR}/overlay/usr/local/libexec/pergamon/first-boot.sh"
run_first_boot() {
  local base="$1"
  mkdir -p "${base}/mnt" "${base}/etc/pergamon"
  PERGAMON_MOUNT_POINT="${base}/mnt" \
  PERGAMON_CONFIG_LINK="${base}/etc/pergamon/pergamon.toml" \
  PERGAMON_SKIP_CHOWN=1 \
    "${FIRST_BOOT}" >/dev/null
}

fb1="${TMP_ROOT}/fb1"
fb2="${TMP_ROOT}/fb2"
run_first_boot "${fb1}"
run_first_boot "${fb2}"

toml1="${fb1}/mnt/data/live/pergamon.toml"
toml2="${fb2}/mnt/data/live/pergamon.toml"
[[ -f "${toml1}" && -f "${toml2}" ]] || fail "first-boot.sh did not create pergamon.toml"
[[ -L "${fb1}/etc/pergamon/pergamon.toml" ]] || fail "first-boot.sh did not create config symlink"
[[ "$(readlink "${fb1}/etc/pergamon/pergamon.toml")" == "${toml1}" ]] || fail "symlink target mismatch"

tok1="$(sed -n 's/^admin_token = "\([0-9a-f]\{32\}\)"$/\1/p' "${toml1}")"
tok2="$(sed -n 's/^admin_token = "\([0-9a-f]\{32\}\)"$/\1/p' "${toml2}")"
[[ "${#tok1}" -eq 32 && "${#tok2}" -eq 32 ]] || fail "admin_token must be 32 hex chars"
[[ "${tok1}" != "${tok2}" ]] || fail "admin_token must be unique per stick"

# Re-run on fb1 to verify idempotency.
run_first_boot "${fb1}"
tok1_after="$(sed -n 's/^admin_token = "\([0-9a-f]\{32\}\)"$/\1/p' "${toml1}")"
[[ "${tok1}" == "${tok1_after}" ]] || fail "first-boot.sh overwrote existing admin_token"
pass "first-boot.sh distinct 32-hex admin_tokens, symlink, and idempotency"

# 6. Test keeper-start.sh exits 0 cleanly when mocked pergamon keeper-plan returns KEEPER_TIER=tier0.
KEEPER_START="${SCRIPT_DIR}/overlay/usr/local/libexec/pergamon/keeper-start.sh"
mock_pergamon="${TMP_ROOT}/mock-pergamon"
mock_llama="${TMP_ROOT}/mock-llama-server"

cat > "${mock_pergamon}" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "keeper-plan" ]]; then
  printf 'KEEPER_TIER=tier0\nKEEPER_CHAT_MODEL=\n'
  exit 0
fi
exit 1
EOF
printf '#!/usr/bin/env bash\nexit 1\n' > "${mock_llama}"
chmod +x "${mock_pergamon}" "${mock_llama}"

PERGAMON_BIN="${mock_pergamon}" \
LLAMA_SERVER_BIN="${mock_llama}" \
PERGAMON_MODELS_DIR="${TMP_ROOT}/models" \
  "${KEEPER_START}" >/dev/null || fail "keeper-start.sh did not exit 0 on KEEPER_TIER=tier0"
pass "keeper-start.sh dormant exit 0 on KEEPER_TIER=tier0"

# 7. Verify pergamon-data-mount.service wires ExecStart and ExecStop to mount-pergamon.sh.
MOUNT_UNIT="${SCRIPT_DIR}/overlay/etc/systemd/system/pergamon-data-mount.service"
grep -qF 'ExecStart=/usr/local/libexec/pergamon/mount-pergamon.sh mount' "${MOUNT_UNIT}" \
  || fail "pergamon-data-mount.service missing ExecStart mount-pergamon.sh mount"
grep -qF 'ExecStop=/usr/local/libexec/pergamon/mount-pergamon.sh umount' "${MOUNT_UNIT}" \
  || fail "pergamon-data-mount.service missing ExecStop mount-pergamon.sh umount"
pass "pergamon-data-mount.service invokes mount-pergamon.sh mount and umount"

# 8. Unit-test mount-pergamon.sh across Option A (exFAT + PERG-DATA formatted/unformatted),
#    sibling partition-5 fallback, cross-disk isolation, blkid -p -D safety,
#    PERGAMON_ALLOW_MISSING=1, pergamon.toml 0640 root:950 preservation, legacy ext4,
#    idempotency, umount ordering, and fsck failure handling.
MOUNT_SCRIPT="${SCRIPT_DIR}/overlay/usr/local/libexec/pergamon/mount-pergamon.sh"

setup_mock_mount_env() {
  local case_dir="$1"
  mkdir -p "${case_dir}/bin" "${case_dir}/mnt"
  : > "${case_dir}/calls.log"

  for tool in mount umount mkfs.ext4 chown chmod; do
    cat > "${case_dir}/bin/${tool}" <<EOF
#!/usr/bin/env bash
printf '%s %s\n' "${tool}" "\$*" >> "${case_dir}/calls.log"
exit 0
EOF
    chmod +x "${case_dir}/bin/${tool}"
  done

  cat > "${case_dir}/bin/fsck" <<EOF
#!/usr/bin/env bash
printf 'fsck %s\n' "\$*" >> "${case_dir}/calls.log"
exit "\${MOCK_FSCK_RC:-0}"
EOF
  cat > "${case_dir}/bin/fsck.exfat" <<EOF
#!/usr/bin/env bash
printf 'fsck.exfat %s\n' "\$*" >> "${case_dir}/calls.log"
exit "\${MOCK_FSCK_EXFAT_RC:-0}"
EOF
  cat > "${case_dir}/bin/udevadm" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
  cat > "${case_dir}/bin/findmnt" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *"--mountpoint"*)
    if [[ -n "${MOCK_MOUNT_SOURCE:-}" && "$*" == *"-o SOURCE"* ]]; then
      printf '%s\n' "${MOCK_MOUNT_SOURCE}"
      exit 0
    fi
    if [[ -n "${MOCK_MOUNT_FSTYPE:-}" && "$*" == *"-o FSTYPE"* ]]; then
      printf '%s\n' "${MOCK_MOUNT_FSTYPE}"
      exit 0
    fi
    exit 1
    ;;
  *"--target"*)
    if [[ -n "${MOCK_DATA_FSTYPE:-}" ]]; then
      printf '%s\n' "${MOCK_DATA_FSTYPE}"
      exit 0
    fi
    exit 1
    ;;
  *)
    exit 1
    ;;
esac
EOF
  cat > "${case_dir}/bin/mountpoint" <<'EOF'
#!/usr/bin/env bash
# Succeeds for paths listed in MOCK_MOUNTPOINTS (colon-separated)
target="${2:-$1}"
case ":${MOCK_MOUNTPOINTS:-}:" in
  *":${target}:"*) exit 0 ;;
  *) exit 1 ;;
esac
EOF
  chmod +x "${case_dir}/bin/fsck" "${case_dir}/bin/fsck.exfat" \
    "${case_dir}/bin/udevadm" "${case_dir}/bin/findmnt" "${case_dir}/bin/mountpoint"
}

# 8a. Option A: formatted exFAT PERGAMON + formatted ext4 PERG-DATA (fsck.exfat returns 1 -> tolerated)
#     and existing data/live/pergamon.toml preserves root:950 + 0640 after chown -R 950:950.
c_opt_a="${TMP_ROOT}/mount_opt_a"
setup_mock_mount_env "${c_opt_a}"
mkdir -p "${c_opt_a}/mnt/data/live"
printf 'admin_token = "0123456789abcdef0123456789abcdef"\n' > "${c_opt_a}/mnt/data/live/pergamon.toml"

cat > "${c_opt_a}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdb4\n' ;;
  "-s TYPE -o value /dev/sdb4") printf 'exfat\n' ;;
  "-s LABEL -o value /dev/sdb5") printf 'PERG-DATA\n' ;;
  "-p -D -o export /dev/sdb5") printf 'LABEL=PERG-DATA\nTYPE=ext4\n' ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_opt_a}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/sdb4") printf 'sdb\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/sdb")
    printf '/dev/sdb disk\n'
    printf '/dev/sdb4 part EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n'
    printf '/dev/sdb5 part 0FC63DAF-8483-4772-8E79-3D69D8477DE4\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_opt_a}/bin/blkid" "${c_opt_a}/bin/lsblk"

PATH="${c_opt_a}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_opt_a}/mnt" \
MOCK_FSCK_EXFAT_RC=1 \
MOCK_DATA_FSTYPE=ext4 \
  "${MOUNT_SCRIPT}" mount >/dev/null

grep -qx 'fsck.exfat -a /dev/sdb4' "${c_opt_a}/calls.log" \
  || fail "Option A: expected fsck.exfat -a /dev/sdb4"
grep -qx "mount -t exfat -o noatime,uid=950,gid=950,umask=022 /dev/sdb4 ${c_opt_a}/mnt" "${c_opt_a}/calls.log" \
  || fail "Option A: expected exfat mount with uid=950,gid=950,umask=022"
if grep -q '^mkfs\.ext4 ' "${c_opt_a}/calls.log"; then
  fail "Option A formatted PERG-DATA must not run mkfs.ext4"
fi
grep -qx 'fsck -p /dev/sdb5' "${c_opt_a}/calls.log" \
  || fail "Option A: expected fsck -p /dev/sdb5"
grep -qx "mount -t ext4 -o noatime /dev/sdb5 ${c_opt_a}/mnt/data" "${c_opt_a}/calls.log" \
  || fail "Option A: expected explicit -t ext4 PERG-DATA mount at /mnt/pergamon/data"
if grep -q "chown .*packs" "${c_opt_a}/calls.log"; then
  fail "Option A: must NOT chown packs/ on exFAT"
fi
grep -qx "chown -R 950:950 ${c_opt_a}/mnt/data" "${c_opt_a}/calls.log" \
  || fail "Option A: expected recursive chown -R 950:950 on data/"
grep -qx "chown root:950 ${c_opt_a}/mnt/data/live/pergamon.toml" "${c_opt_a}/calls.log" \
  || fail "Option A: expected root:950 restored on data/live/pergamon.toml"
grep -qx "chmod 0640 ${c_opt_a}/mnt/data/live/pergamon.toml" "${c_opt_a}/calls.log" \
  || fail "Option A: expected chmod 0640 restored on data/live/pergamon.toml"
# Verify root:950 chown occurs AFTER recursive chown -R 950:950
line_rec="$(grep -n "^chown -R 950:950 ${c_opt_a}/mnt/data$" "${c_opt_a}/calls.log" | tail -n1 | cut -d: -f1)"
line_toml="$(grep -n "^chown root:950 ${c_opt_a}/mnt/data/live/pergamon.toml$" "${c_opt_a}/calls.log" | tail -n1 | cut -d: -f1)"
(( line_toml > line_rec )) || fail "Option A: root:950 chown on pergamon.toml must run after chown -R 950:950"
[[ -d "${c_opt_a}/mnt/packs" && -d "${c_opt_a}/mnt/models" && -d "${c_opt_a}/mnt/data/live" ]] \
  || fail "Option A: expected packs/, models/, and data/live/ directories"
pass "mount-pergamon.sh Option A (exFAT + ext4 PERG-DATA + pergamon.toml 0640 root:950)"

# 8b. Option A first boot: unformatted PERG-DATA discovered via PARTLABEL=PERG-DATA (blkid -p -D exits 2 empty)
c_first="${TMP_ROOT}/mount_first_boot"
setup_mock_mount_env "${c_first}"
cat > "${c_first}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdb4\n' ;;
  "-s TYPE -o value /dev/sdb4") printf 'exfat\n' ;;
  "-s LABEL -o value /dev/sdb5") exit 2 ;;
  "-s PARTLABEL -o value /dev/sdb5") printf 'PERG-DATA\n' ;;
  "-p -D -o export /dev/sdb5") exit 2 ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_first}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/sdb4") printf 'sdb\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/sdb")
    printf '/dev/sdb disk\n'
    printf '/dev/sdb4 part EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n'
    printf '/dev/sdb5 part 0FC63DAF-8483-4772-8E79-3D69D8477DE4\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_first}/bin/blkid" "${c_first}/bin/lsblk"

PATH="${c_first}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_first}/mnt" \
MOCK_DATA_FSTYPE=ext4 \
  "${MOUNT_SCRIPT}" mount >/dev/null

grep -qx 'mkfs.ext4 -F -L PERG-DATA /dev/sdb5' "${c_first}/calls.log" \
  || fail "First boot PARTLABEL: expected mkfs.ext4 -F -L PERG-DATA /dev/sdb5"
grep -qx 'fsck -p /dev/sdb5' "${c_first}/calls.log" \
  || fail "First boot PARTLABEL: expected fsck -p /dev/sdb5 after formatting"
grep -qx "mount -t ext4 -o noatime /dev/sdb5 ${c_first}/mnt/data" "${c_first}/calls.log" \
  || fail "First boot PARTLABEL: expected PERG-DATA mounted with -t ext4 at data/"
pass "mount-pergamon.sh first-boot auto-format via same-disk PARTLABEL=PERG-DATA"

# 8c. Option A first boot: unformatted sibling Linux-fs partition 5 (empty PARTLABEL) discovered via lsblk
c_sib="${TMP_ROOT}/mount_sibling_p5"
setup_mock_mount_env "${c_sib}"
cat > "${c_sib}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/nvme0n1p4\n' ;;
  "-s TYPE -o value /dev/nvme0n1p4") printf 'exfat\n' ;;
  "-p -D -o export /dev/nvme0n1p5") exit 2 ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_sib}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/nvme0n1p4") printf 'nvme0n1\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/nvme0n1")
    printf '/dev/nvme0n1 disk\n'
    printf '/dev/nvme0n1p4 part EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n'
    printf '/dev/nvme0n1p5 part 0FC63DAF-8483-4772-8E79-3D69D8477DE4\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_sib}/bin/blkid" "${c_sib}/bin/lsblk"

PATH="${c_sib}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_sib}/mnt" \
PERGAMON_SYSFS_BLOCK_DIR="${c_sib}/empty_sysfs" \
MOCK_DATA_FSTYPE=ext4 \
  "${MOUNT_SCRIPT}" mount >/dev/null

grep -qx 'mkfs.ext4 -F -L PERG-DATA /dev/nvme0n1p5' "${c_sib}/calls.log" \
  || fail "Sibling p5 fallback: expected mkfs.ext4 -F -L PERG-DATA /dev/nvme0n1p5"
grep -qx "mount -t ext4 -o noatime /dev/nvme0n1p5 ${c_sib}/mnt/data" "${c_sib}/calls.log" \
  || fail "Sibling p5 fallback: expected mount -t ext4 on /dev/nvme0n1p5"
pass "mount-pergamon.sh first-boot sibling Linux-fs partition 5 fallback"

# 8c2. Early-boot udev-unpopulated lsblk (empty PARTTYPE) + sysfs /sys/class/block/<part>/partition lookup
c_sib_udev="${TMP_ROOT}/mount_sibling_p5_early_udev"
setup_mock_mount_env "${c_sib_udev}"
mkdir -p "${c_sib_udev}/sys/sdb_datapart"
printf '5\n' > "${c_sib_udev}/sys/sdb_datapart/partition"
cat > "${c_sib_udev}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdb4\n' ;;
  "-s TYPE -o value /dev/sdb4") printf 'exfat\n' ;;
  "-s PARTTYPE -o value /dev/sdb_datapart") printf '0FC63DAF-8483-4772-8E79-3D69D8477DE4\n' ;;
  "-p -D -o export /dev/sdb_datapart") exit 2 ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_sib_udev}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/sdb4") printf 'sdb\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/sdb")
    printf '/dev/sdb disk\n'
    printf '/dev/sdb4 part\n'
    printf '/dev/sdb_datapart part\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_sib_udev}/bin/blkid" "${c_sib_udev}/bin/lsblk"

PATH="${c_sib_udev}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_sib_udev}/mnt" \
PERGAMON_SYSFS_BLOCK_DIR="${c_sib_udev}/sys" \
MOCK_DATA_FSTYPE=ext4 \
  "${MOUNT_SCRIPT}" mount >/dev/null

grep -qx 'mkfs.ext4 -F -L PERG-DATA /dev/sdb_datapart' "${c_sib_udev}/calls.log" \
  || fail "Early-boot udev fallback: expected mkfs.ext4 -F -L PERG-DATA /dev/sdb_datapart"
grep -qx "mount -t ext4 -o noatime /dev/sdb_datapart ${c_sib_udev}/mnt/data" "${c_sib_udev}/calls.log" \
  || fail "Early-boot udev fallback: expected mount -t ext4 on /dev/sdb_datapart"
pass "mount-pergamon.sh sysfs partition number + blkid PARTTYPE fallback when lsblk PARTTYPE is empty"

# 8d. Two attached sticks: mounting PERGAMON on /dev/sdb must NOT cross-mount PERG-DATA from /dev/sdc
c_two="${TMP_ROOT}/mount_two_sticks"
setup_mock_mount_env "${c_two}"
cat > "${c_two}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdb4\n' ;;
  "-s TYPE -o value /dev/sdb4") printf 'ext4\n' ;;
  # Global blkid would return /dev/sdc5 from another attached stick!
  "-L PERG-DATA") printf '/dev/sdc5\n' ;;
  "-t PARTLABEL=PERG-DATA -o device") printf '/dev/sdc5\n' ;;
  "-p -D -o export /dev/sdc5") printf 'LABEL=PERG-DATA\nTYPE=ext4\n' ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_two}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/sdb4") printf 'sdb\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/sdb")
    printf '/dev/sdb disk\n'
    printf '/dev/sdb4 part 0FC63DAF-8483-4772-8E79-3D69D8477DE4\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_two}/bin/blkid" "${c_two}/bin/lsblk"

PATH="${c_two}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_two}/mnt" \
MOCK_DATA_FSTYPE=ext4 \
  "${MOUNT_SCRIPT}" mount >/dev/null

if grep -q '/dev/sdc5' "${c_two}/calls.log"; then
  fail "Two-stick isolation: must NOT cross-mount /dev/sdc5 from another disk"
fi
grep -qx "mount -t ext4 -o noatime /dev/sdb4 ${c_two}/mnt" "${c_two}/calls.log" \
  || fail "Two-stick isolation: expected /dev/sdb4 mounted cleanly"
pass "mount-pergamon.sh prevents cross-disk PERG-DATA collision across two attached sticks"

# 8e. Ambivalent (blkid -p -D exit 8) and non-ext4 (crypto_LUKS) Partition 5 abort without mkfs.ext4
c_ambig="${TMP_ROOT}/mount_ambig_p5"
setup_mock_mount_env "${c_ambig}"
cat > "${c_ambig}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdb4\n' ;;
  "-s TYPE -o value /dev/sdb4") printf 'exfat\n' ;;
  "-s PARTLABEL -o value /dev/sdb5") printf 'PERG-DATA\n' ;;
  "-p -D -o export /dev/sdb5") exit 8 ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_ambig}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/sdb4") printf 'sdb\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/sdb")
    printf '/dev/sdb disk\n'
    printf '/dev/sdb4 part EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n'
    printf '/dev/sdb5 part 0FC63DAF-8483-4772-8E79-3D69D8477DE4\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_ambig}/bin/blkid" "${c_ambig}/bin/lsblk"

if PATH="${c_ambig}/bin:${PATH}" \
  PERGAMON_MOUNT_POINT="${c_ambig}/mnt" \
  MOCK_DATA_FSTYPE=exfat \
  "${MOUNT_SCRIPT}" mount >/dev/null 2>&1; then
  fail "Ambivalent blkid -p -D (exit 8) must abort"
fi
if grep -q '^mkfs\.ext4 ' "${c_ambig}/calls.log"; then
  fail "Ambivalent blkid -p -D (exit 8) must NEVER run mkfs.ext4"
fi

c_luks="${TMP_ROOT}/mount_luks_p5"
setup_mock_mount_env "${c_luks}"
cat > "${c_luks}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdb4\n' ;;
  "-s TYPE -o value /dev/sdb4") printf 'exfat\n' ;;
  "-s PARTLABEL -o value /dev/sdb5") printf 'PERG-DATA\n' ;;
  "-p -D -o export /dev/sdb5") printf 'TYPE=crypto_LUKS\n' ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_luks}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/sdb4") printf 'sdb\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/sdb")
    printf '/dev/sdb disk\n'
    printf '/dev/sdb4 part EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n'
    printf '/dev/sdb5 part 0FC63DAF-8483-4772-8E79-3D69D8477DE4\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_luks}/bin/blkid" "${c_luks}/bin/lsblk"

if PATH="${c_luks}/bin:${PATH}" \
  PERGAMON_MOUNT_POINT="${c_luks}/mnt" \
  MOCK_DATA_FSTYPE=exfat \
  "${MOUNT_SCRIPT}" mount >/dev/null 2>&1; then
  fail "Non-ext4 (crypto_LUKS) Partition 5 must abort"
fi
if grep -q '^mkfs\.ext4 ' "${c_luks}/calls.log" || grep -q "mount .*/dev/sdb5" "${c_luks}/calls.log"; then
  fail "Non-ext4 (crypto_LUKS) Partition 5 must NEVER format or mount /dev/sdb5"
fi
pass "mount-pergamon.sh aborts safely on ambivalent (exit 8) or crypto_LUKS Partition 5"

# 8f. PERGAMON_ALLOW_MISSING=1 exits 0 cleanly when LABEL=PERGAMON is absent (Pi Mode B)
c_miss="${TMP_ROOT}/mount_missing"
setup_mock_mount_env "${c_miss}"
cat > "${c_miss}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
exit 2
EOF
chmod +x "${c_miss}/bin/blkid"

PATH="${c_miss}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_miss}/mnt" \
PERGAMON_ALLOW_MISSING=1 \
PERGAMON_FIND_RETRIES=0 \
  "${MOUNT_SCRIPT}" mount >/dev/null \
  || fail "PERGAMON_ALLOW_MISSING=1 must exit 0 when LABEL=PERGAMON is absent"

if PATH="${c_miss}/bin:${PATH}" \
  PERGAMON_MOUNT_POINT="${c_miss}/mnt" \
  PERGAMON_ALLOW_MISSING=0 \
  PERGAMON_FIND_RETRIES=0 \
  "${MOUNT_SCRIPT}" mount >/dev/null 2>&1; then
  fail "PERGAMON_ALLOW_MISSING=0 must fail when LABEL=PERGAMON is absent"
fi
pass "mount-pergamon.sh supports PERGAMON_ALLOW_MISSING=1 for Pi Mode B"

# 8g. Legacy single-partition ext4 stick (no PERG-DATA)
c_leg="${TMP_ROOT}/mount_legacy_ext4"
setup_mock_mount_env "${c_leg}"
cat > "${c_leg}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdc4\n' ;;
  "-s TYPE -o value /dev/sdc4") printf 'ext4\n' ;;
  *) exit 2 ;;
esac
EOF
cat > "${c_leg}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-no PKNAME /dev/sdc4") printf 'sdc\n' ;;
  "-nrpo NAME,TYPE,PARTTYPE /dev/sdc")
    printf '/dev/sdc disk\n'
    printf '/dev/sdc4 part 0FC63DAF-8483-4772-8E79-3D69D8477DE4\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${c_leg}/bin/blkid" "${c_leg}/bin/lsblk"

PATH="${c_leg}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_leg}/mnt" \
MOCK_DATA_FSTYPE=ext4 \
  "${MOUNT_SCRIPT}" mount >/dev/null

grep -qx 'fsck -p /dev/sdc4' "${c_leg}/calls.log" \
  || fail "Legacy ext4: expected fsck -p /dev/sdc4"
grep -qx "mount -t ext4 -o noatime /dev/sdc4 ${c_leg}/mnt" "${c_leg}/calls.log" \
  || fail "Legacy ext4: expected explicit -t ext4 mount -o noatime"
grep -qx "chown root:950 ${c_leg}/mnt/packs ${c_leg}/mnt/models" "${c_leg}/calls.log" \
  || fail "Legacy ext4: expected chown on packs/ and models/"
grep -qx "chown -R 950:950 ${c_leg}/mnt/data" "${c_leg}/calls.log" \
  || fail "Legacy ext4: expected recursive chown on data/"
if grep -q '^mkfs\.ext4 ' "${c_leg}/calls.log"; then
  fail "Legacy ext4: must not call mkfs.ext4"
fi
pass "mount-pergamon.sh legacy single-partition ext4 backwards compatibility"

# 8h. Idempotency: re-running mount when both mountpoints are already mounted does not re-mount
c_idem="${TMP_ROOT}/mount_idempotent"
setup_mock_mount_env "${c_idem}"
PATH="${c_idem}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_idem}/mnt" \
MOCK_MOUNTPOINTS="${c_idem}/mnt:${c_idem}/mnt/data" \
MOCK_MOUNT_SOURCE="/dev/sdb4" \
MOCK_MOUNT_FSTYPE="exfat" \
MOCK_DATA_FSTYPE="ext4" \
  "${MOUNT_SCRIPT}" mount >/dev/null

if grep -q '^mount ' "${c_idem}/calls.log" || grep -q '^fsck' "${c_idem}/calls.log"; then
  fail "Idempotent mount must not re-run mount or fsck when already mounted"
fi
pass "mount-pergamon.sh mount is idempotent when already mounted"

# 8i. ExecStop umount order: /mnt/pergamon/data must unmount BEFORE /mnt/pergamon
c_um="${TMP_ROOT}/mount_umount"
setup_mock_mount_env "${c_um}"
PATH="${c_um}/bin:${PATH}" \
PERGAMON_MOUNT_POINT="${c_um}/mnt" \
MOCK_MOUNTPOINTS="${c_um}/mnt:${c_um}/mnt/data" \
  "${MOUNT_SCRIPT}" umount >/dev/null

um_lines="$(tr '\n' '|' < "${c_um}/calls.log")"
[[ "${um_lines}" == "umount ${c_um}/mnt/data|umount ${c_um}/mnt|" ]] \
  || fail "Expected data/ to unmount before root mountpoint, got: ${um_lines}"
pass "mount-pergamon.sh umounts /mnt/pergamon/data before /mnt/pergamon"

# 8j. Unrecoverable fsck.exfat exit code (>1) aborts before mounting
c_err="${TMP_ROOT}/mount_fsck_err"
setup_mock_mount_env "${c_err}"
cat > "${c_err}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-L PERGAMON") printf '/dev/sdb4\n' ;;
  "-s TYPE -o value /dev/sdb4") printf 'exfat\n' ;;
  *) exit 2 ;;
esac
EOF
chmod +x "${c_err}/bin/blkid"

if PATH="${c_err}/bin:${PATH}" \
  PERGAMON_MOUNT_POINT="${c_err}/mnt" \
  MOCK_FSCK_EXFAT_RC=4 \
  "${MOUNT_SCRIPT}" mount >/dev/null 2>&1; then
  fail "mount-pergamon.sh must fail when fsck.exfat exits with code 4"
fi
if grep -q '^mount ' "${c_err}/calls.log"; then
  fail "mount-pergamon.sh must not mount after fsck failure"
fi
pass "mount-pergamon.sh aborts on fsck exit code > 1"

printf '[test_live_config] ALL TESTS PASSED\n'
