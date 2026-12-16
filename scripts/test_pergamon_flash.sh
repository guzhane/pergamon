#!/usr/bin/env bash
# Offline verification tests for scripts/pergamon-flash, deploy/live/assets/run.sh,
# and deploy/live/assets/README.txt (no root, no real disks, no network).

set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
FLASH_SCRIPT="${REPO_ROOT}/scripts/pergamon-flash"
RUN_SCRIPT="${REPO_ROOT}/deploy/live/assets/run.sh"
README_FILE="${REPO_ROOT}/deploy/live/assets/README.txt"
SELF_SCRIPT="${REPO_ROOT}/scripts/test_pergamon_flash.sh"

TMP_DIR="$(mktemp -d)"
cleanup() {
  chmod -R u+w "${TMP_DIR}" 2>/dev/null || true
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

pass() {
  printf '[PASS] %s\n' "$*"
}

fail() {
  printf '[FAIL] %s\n' "$*" >&2
  exit 1
}

# 1. Syntax check
bash -n "${FLASH_SCRIPT}" "${RUN_SCRIPT}" "${SELF_SCRIPT}"
pass "bash -n syntax check passed for pergamon-flash, run.sh, and test_pergamon_flash.sh"

# 2. Refuses missing --device
if "${FLASH_SCRIPT}" --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash unexpectedly succeeded without --device"
fi
pass "pergamon-flash refuses missing --device"

# 3. Refuses target matching PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda (/dev/sda and /dev/sda1)
if PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="Samsung SSD" \
  PERGAMON_DEV_SIZE_OVERRIDE="500G" \
  "${FLASH_SCRIPT}" --device /dev/sda --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash unexpectedly accepted root disk /dev/sda"
fi

if PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="Samsung SSD" \
  PERGAMON_DEV_SIZE_OVERRIDE="500G" \
  "${FLASH_SCRIPT}" --device /dev/sda1 --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash unexpectedly accepted root partition /dev/sda1"
fi
pass "pergamon-flash refuses root disk /dev/sda and /dev/sda1"

# 3b. LUKS+btrfs root-disk rejection (/dev/mapper/root[/@] -> /dev/nvme0n1),
#     /dev/loop1 vs /dev/loop10 non-collision, and part_path by-id symlink resolution
MOCK_BIN="${TMP_DIR}/mock_bin"
mkdir -p "${MOCK_BIN}"
cat > "${MOCK_BIN}/findmnt" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  *"--mountpoint /") printf '/dev/mapper/root[/@]\n' ;;
  *) exit 1 ;;
esac
EOF
cat > "${MOCK_BIN}/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-nrpo NAME,TYPE -s /dev/mapper/root")
    printf '/dev/mapper/root crypt\n'
    printf '/dev/nvme0n1p2 part\n'
    printf '/dev/nvme0n1 disk\n'
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${MOCK_BIN}/findmnt" "${MOCK_BIN}/lsblk"

if PATH="${MOCK_BIN}:${PATH}" \
  PERGAMON_DEV_MODEL_OVERRIDE="NVMe SSD" \
  PERGAMON_DEV_SIZE_OVERRIDE="1T" \
  "${FLASH_SCRIPT}" --device /dev/nvme0n1 --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash must reject LUKS+btrfs backing disk /dev/nvme0n1"
fi

if PATH="${MOCK_BIN}:${PATH}" \
  PERGAMON_DEV_MODEL_OVERRIDE="NVMe SSD" \
  PERGAMON_DEV_SIZE_OVERRIDE="1T" \
  "${FLASH_SCRIPT}" --device /dev/nvme0n1p2 --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash must reject LUKS+btrfs backing partition /dev/nvme0n1p2"
fi

PATH="${MOCK_BIN}:${PATH}" \
PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1 \
  || fail "pergamon-flash should allow /dev/sdb when root is LUKS+btrfs on /dev/nvme0n1"
pass "pergamon-flash rejects LUKS+btrfs root backing disk (/dev/mapper/root[/@] -> /dev/nvme0n1)"

if PERGAMON_ROOT_DISK_OVERRIDE=/dev/loop1 \
  PERGAMON_DEV_MODEL_OVERRIDE="Loop" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/loop1p1 --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash must reject /dev/loop1p1 when root disk is /dev/loop1"
fi

PERGAMON_ROOT_DISK_OVERRIDE=/dev/loop1 \
PERGAMON_DEV_MODEL_OVERRIDE="Loop" \
PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/loop10 --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1 \
  || fail "pergamon-flash must NOT collide /dev/loop10 with protected /dev/loop1"
pass "pergamon-flash distinguishes /dev/loop1 from /dev/loop10 without prefix collision"

BY_ID_DIR="${TMP_DIR}/dev/disk/by-id"
FAKE_DEV_DIR="${TMP_DIR}/dev"
mkdir -p "${BY_ID_DIR}"
touch "${FAKE_DEV_DIR}/sdb" "${FAKE_DEV_DIR}/nvme0n1"
ln -sf "../../sdb" "${BY_ID_DIR}/usb-SanDisk_Extreme-0:0"
ln -sf "../../nvme0n1" "${BY_ID_DIR}/nvme-Test_Drive-0:0"
(
  # shellcheck source=scripts/pergamon-flash
  source "${FLASH_SCRIPT}"
  [[ "$(part_path "${BY_ID_DIR}/usb-SanDisk_Extreme-0:0" 4)" == "${FAKE_DEV_DIR}/sdb4" ]] || exit 1
  [[ "$(part_path "${BY_ID_DIR}/nvme-Test_Drive-0:0" 5)" == "${FAKE_DEV_DIR}/nvme0n1p5" ]] || exit 1
  [[ "$(parse_size_to_bytes "238,5G")" == "256087425024" ]] || exit 1
) || fail "part_path by-id symlink resolution or comma decimal parsing failed"
pass "part_path resolves /dev/disk/by-id/...-0:0 symlinks and parse_size_to_bytes handles locale commas"

# 4. Rejects wrong interactive confirmation string and accepts exact 'FLASH /dev/sdb 238G'
if printf 'FLASH /dev/sdb 128G\n' | \
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --dry-run >/dev/null 2>&1; then
  fail "pergamon-flash accepted wrong confirmation string"
fi

confirm_ok_out="$(
  printf 'FLASH /dev/sdb 238G\n' | \
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --dry-run 2>&1
)"
printf '%s\n' "${confirm_ok_out}" | grep -q "Pergamon Flash Plan (dry-run)" || fail "Expected flash dry-run plan after exact confirmation"
pass "pergamon-flash rejects wrong confirmation and accepts exact 'FLASH /dev/sdb 238G'"

# 5. --preset 256gb refuses missing --scratch and insufficient scratch space
if PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --preset 256gb --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash --preset 256gb unexpectedly succeeded without --scratch"
fi

SCRATCH_HOST="${TMP_DIR}/scratch"
mkdir -p "${SCRATCH_HOST}"

if PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  PERGAMON_SCRATCH_FREE_GIB_OVERRIDE=50 \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --preset 256gb --scratch "${SCRATCH_HOST}" --dry-run --yes-i-know-what-i-am-doing >/dev/null 2>&1; then
  fail "pergamon-flash --preset 256gb unexpectedly succeeded with 50 GiB scratch"
fi
pass "pergamon-flash --preset 256gb refuses missing --scratch and insufficient scratch space"

# 6. --dry-run succeeds for flash (--preset 256gb with sufficient scratch), --clone-from, and --update-os
flash_dry_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  PERGAMON_SCRATCH_FREE_GIB_OVERRIDE=250 \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --preset 256gb --scratch "${SCRATCH_HOST}" --country TR --lang en --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${flash_dry_out}" | grep -q "download_corpus.sh" || fail "Flash dry-run missing download_corpus.sh invocation"
printf '%s\n' "${flash_dry_out}" | grep -q "Option A, 5-partition GPT" || fail "Flash dry-run missing Option A 5-partition GPT header"
printf '%s\n' "${flash_dry_out}" | grep -q "p4 PERGAMON.*exFAT.*0700.*EBD0A0A2" || fail "Flash dry-run missing Option A p4 PERGAMON exFAT (0700)"
printf '%s\n' "${flash_dry_out}" | grep -q "p5 PERG-DATA.*8 GiB ext4.*8300.*0FC63DAF" || fail "Flash dry-run missing Option A p5 PERG-DATA 8 GiB ext4 (8300)"
printf '%s\n' "${flash_dry_out}" | grep -q "pergamon verify" || fail "Flash dry-run missing pergamon verify"

# 6b. Verify proportional PERG-DATA sizing across <384 GB, <768 GB, and >=768 GB
flash_512_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="476G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${flash_512_out}" | grep -q "p5 PERG-DATA.*16 GiB ext4" || fail "512 GB stick should size PERG-DATA to 16 GiB"

flash_1tb_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="931G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --image /tmp/fake.img.zst --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${flash_1tb_out}" | grep -q "p5 PERG-DATA.*32 GiB ext4" || fail "1 TB stick should size PERG-DATA to 32 GiB"

# Direct unit tests for perg_data_size_gib exact boundaries
(
  # shellcheck source=scripts/pergamon-flash
  source "${FLASH_SCRIPT}"
  [[ "$(perg_data_size_gib 128000000000)" == "8" ]] || exit 1
  [[ "$(perg_data_size_gib 256000000000)" == "8" ]] || exit 1
  [[ "$(perg_data_size_gib 383999999999)" == "8" ]] || exit 1
  [[ "$(perg_data_size_gib 384000000000)" == "16" ]] || exit 1
  [[ "$(perg_data_size_gib 512000000000)" == "16" ]] || exit 1
  [[ "$(perg_data_size_gib 767999999999)" == "16" ]] || exit 1
  [[ "$(perg_data_size_gib 768000000000)" == "32" ]] || exit 1
  [[ "$(perg_data_size_gib 1000000000000)" == "32" ]] || exit 1
  [[ "$(perg_data_size_gib 2000000000000)" == "32" ]] || exit 1
) || fail "perg_data_size_gib boundary math failed"
pass "Option A 5-partition layout and proportional PERG-DATA sizing (8/16/32 GiB)"

clone_dry_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --clone-from /mnt/source-stick --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${clone_dry_out}" | grep -q "p4 exFAT (0700)" || fail "Clone dry-run missing Option A p4 exFAT (0700)"
printf '%s\n' "${clone_dry_out}" | grep -q "p5 ext4 (8300), label PERG-DATA (8 GiB)" || fail "Clone dry-run missing Option A p5 PERG-DATA (8 GiB)"
printf '%s\n' "${clone_dry_out}" | grep -q "data/live/pergamon.toml" || fail "Clone dry-run missing data/live/pergamon.toml exclusion"
printf '%s\n' "${clone_dry_out}" | grep -q "empty" || fail "Clone dry-run without --with-data should state data/ is empty"

clone_with_data_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="512GB" \
  "${FLASH_SCRIPT}" --device /dev/sdb --clone-from /mnt/source-stick --with-data --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${clone_with_data_out}" | grep -q "p5 ext4 (8300), label PERG-DATA (16 GiB)" || fail "Clone dry-run on 512GB stick should size PERG-DATA to 16 GiB"
printf '%s\n' "${clone_with_data_out}" | grep -q "copied (--with-data)" || fail "Clone dry-run with --with-data should state data/ is copied"
printf '%s\n' "${clone_with_data_out}" | grep -q "excluding data/live/pergamon.toml" || fail "Clone dry-run with --with-data must still exclude data/live/pergamon.toml"

update_dry_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --update-os /tmp/update.img.zst --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${update_dry_out}" | grep -q "PERGAMON is untouched" || fail "Update-os dry-run must state PERGAMON is untouched"
printf '%s\n' "${update_dry_out}" | grep -q "PERG-DATA is untouched" || fail "Update-os dry-run must state PERG-DATA is untouched"
printf '%s\n' "${update_dry_out}" | grep -q "Fallback slot:" || fail "Update-os dry-run must state fallback slot is preserved"
pass "pergamon-flash --dry-run succeeds for flash, --clone-from, and --update-os"

# 6c. Unit-test --clone-from <MOUNTED_DIR> --with-data and --clone-from <BLOCK_DEV> --with-data
#     source resolution + data payload copying (p5 mounted at <dir>/data, p5 mounted elsewhere,
#     p5 unmounted ext4, and legacy single-partition fallback without p5).
CLONE_TEST_DIR="${TMP_DIR}/clone_with_data"
mkdir -p \
  "${CLONE_TEST_DIR}/bin" \
  "${CLONE_TEST_DIR}/src_perg/packs" \
  "${CLONE_TEST_DIR}/src_perg/data" \
  "${CLONE_TEST_DIR}/p5_elsewhere/live" \
  "${CLONE_TEST_DIR}/p5_ro_payload/live"

# Put a decoy stub file inside <src_perg>/data so we can prove Partition 5 is used instead of the p4 stub.
printf 'p4-stub-should-not-be-copied\n' > "${CLONE_TEST_DIR}/src_perg/data/from_p4_stub.txt"
printf 'pack-bytes' > "${CLONE_TEST_DIR}/src_perg/packs/sample.perg"

printf 'from-elsewhere-p5\n' > "${CLONE_TEST_DIR}/p5_elsewhere/bookmarks.json"
printf 'admin_token = "11111111111111111111111111111111"\n' > "${CLONE_TEST_DIR}/p5_elsewhere/live/pergamon.toml"

printf 'from-ro-mounted-p5\n' > "${CLONE_TEST_DIR}/p5_ro_payload/bookmarks.json"
printf 'admin_token = "22222222222222222222222222222222"\n' > "${CLONE_TEST_DIR}/p5_ro_payload/live/pergamon.toml"

cat > "${CLONE_TEST_DIR}/bin/mountpoint" <<'EOF'
#!/usr/bin/env bash
target="${2:-$1}"
case ":${MOCK_MOUNTPOINTS:-}:" in
  *":${target}:"*) exit 0 ;;
  *) exit 1 ;;
esac
EOF

cat > "${CLONE_TEST_DIR}/bin/findmnt" <<EOF
#!/usr/bin/env bash
case "\$*" in
  "-vno SOURCE --target ${CLONE_TEST_DIR}/src_perg")
    printf '/dev/sdc4\n'
    ;;
  "-rn -o TARGET -S /dev/sdc4")
    if [[ -n "\${MOCK_P4_TARGET:-}" ]]; then
      printf '%s\n' "\${MOCK_P4_TARGET}"
      exit 0
    fi
    exit 1
    ;;
  "-rn -o TARGET -S /dev/sdc5")
    if [[ -n "\${MOCK_P5_TARGET:-}" ]]; then
      printf '%s\n' "\${MOCK_P5_TARGET}"
      exit 0
    fi
    exit 1
    ;;
  *)
    exit 1
    ;;
esac
EOF

cat > "${CLONE_TEST_DIR}/bin/lsblk" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-nrpo NAME,TYPE -s /dev/sdc4"|"-nrpo NAME,TYPE -s /dev/sdc")
    printf '/dev/sdc4 part\n'
    printf '/dev/sdc disk\n'
    ;;
  *)
    exit 1
    ;;
esac
EOF

cat > "${CLONE_TEST_DIR}/bin/blkid" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "-p -D -o export /dev/sdc5")
    if [[ "${MOCK_P5_TYPE:-ext4}" == "none" ]]; then
      exit 2
    fi
    printf 'TYPE=%s\n' "${MOCK_P5_TYPE:-ext4}"
    ;;
  *)
    exit 2
    ;;
esac
EOF

cat > "${CLONE_TEST_DIR}/bin/mount" <<EOF
#!/usr/bin/env bash
printf 'mount %s\n' "\$*" >> "${CLONE_TEST_DIR}/calls.log"
# Populate temporary ro mount directory when mounting /dev/sdc4 or /dev/sdc5
last_arg="\${!#}"
if [[ "\$*" == *"/dev/sdc5 "* ]]; then
  cp -a "${CLONE_TEST_DIR}/p5_ro_payload/." "\${last_arg}/"
elif [[ "\$*" == *"/dev/sdc4 "* ]]; then
  cp -a "${CLONE_TEST_DIR}/src_perg/." "\${last_arg}/"
fi
exit 0
EOF

chmod +x \
  "${CLONE_TEST_DIR}/bin/mountpoint" \
  "${CLONE_TEST_DIR}/bin/findmnt" \
  "${CLONE_TEST_DIR}/bin/lsblk" \
  "${CLONE_TEST_DIR}/bin/blkid" \
  "${CLONE_TEST_DIR}/bin/mount"

ORIG_PATH="${PATH}"
PATH="${CLONE_TEST_DIR}/bin:${ORIG_PATH}"

# Case 1: --clone-from <MOUNTED_DIR>/ --with-data when <MOUNTED_DIR>/data is NOT mounted
#         and /dev/sdc5 is unmounted ext4 -> mounts /dev/sdc5 -t ext4 -o ro and copies p5 data.
: > "${CLONE_TEST_DIR}/calls.log"
(
  PERGAMON_TEST_BLOCK_DEVS="/dev/sdc:/dev/sdc4:/dev/sdc5"
  # shellcheck source=scripts/pergamon-flash
  source "${FLASH_SCRIPT}"
  CLONE_FROM="${CLONE_TEST_DIR}/src_perg/"
  DEVICE="/dev/sdb"
  WITH_DATA=1
  wdir="${CLONE_TEST_DIR}/work_case1"
  dst="${CLONE_TEST_DIR}/dst_case1"
  mkdir -p "${wdir}" "${dst}/packs" "${dst}/models" "${dst}/bin" "${dst}/data"
  resolve_clone_sources "${wdir}"
  [[ "${src_dev}" == "/dev/sdc" ]] || exit 1
  [[ "${src_perg_mnt}" == "${CLONE_TEST_DIR}/src_perg" ]] || exit 1
  [[ "${src_data_mnt}" == "${wdir}/src-data" ]] || exit 1
  (( cleanup_src_mnt == 0 && cleanup_src_data_mnt == 1 )) || exit 1
  copy_clone_payload "${src_perg_mnt}" "${src_data_mnt}" "${dst}"
  [[ -f "${dst}/packs/sample.perg" ]] || exit 1
  [[ "$(cat "${dst}/data/bookmarks.json")" == "from-ro-mounted-p5" ]] || exit 1
  [[ ! -e "${dst}/data/from_p4_stub.txt" ]] || exit 1
  [[ ! -e "${dst}/data/live/pergamon.toml" ]] || exit 1
  [[ -d "${dst}/data/live" ]] || exit 1
) || fail "Directory --clone-from --with-data failed to mount unmounted ext4 Partition 5"
grep -qx "mount -t ext4 -o ro /dev/sdc5 ${CLONE_TEST_DIR}/work_case1/src-data" "${CLONE_TEST_DIR}/calls.log" \
  || fail "Expected mount -t ext4 -o ro /dev/sdc5 for unmounted Partition 5"

# Case 2: --clone-from <MOUNTED_DIR> --with-data when /dev/sdc5 is already mounted elsewhere -> reuses findmnt target.
: > "${CLONE_TEST_DIR}/calls.log"
(
  PERGAMON_TEST_BLOCK_DEVS="/dev/sdc:/dev/sdc4:/dev/sdc5"
  MOCK_P5_TARGET="${CLONE_TEST_DIR}/p5_elsewhere"
  export MOCK_P5_TARGET
  # shellcheck source=scripts/pergamon-flash
  source "${FLASH_SCRIPT}"
  CLONE_FROM="${CLONE_TEST_DIR}/src_perg"
  DEVICE="/dev/sdb"
  WITH_DATA=1
  wdir="${CLONE_TEST_DIR}/work_case2"
  dst="${CLONE_TEST_DIR}/dst_case2"
  mkdir -p "${wdir}" "${dst}/packs" "${dst}/models" "${dst}/bin" "${dst}/data"
  resolve_clone_sources "${wdir}"
  [[ "${src_data_mnt}" == "${CLONE_TEST_DIR}/p5_elsewhere" ]] || exit 1
  (( cleanup_src_mnt == 0 && cleanup_src_data_mnt == 0 )) || exit 1
  copy_clone_payload "${src_perg_mnt}" "${src_data_mnt}" "${dst}"
  [[ "$(cat "${dst}/data/bookmarks.json")" == "from-elsewhere-p5" ]] || exit 1
  [[ ! -e "${dst}/data/from_p4_stub.txt" ]] || exit 1
  [[ ! -e "${dst}/data/live/pergamon.toml" ]] || exit 1
) || fail "Directory --clone-from --with-data failed to reuse Partition 5 mounted elsewhere"
if grep -q '^mount ' "${CLONE_TEST_DIR}/calls.log"; then
  fail "Directory --clone-from --with-data must not re-mount Partition 5 when already mounted elsewhere"
fi

# Case 3: --clone-from <MOUNTED_DIR> --with-data when <MOUNTED_DIR>/data is ALREADY a mountpoint -> uses <MOUNTED_DIR>/data directly.
: > "${CLONE_TEST_DIR}/calls.log"
mkdir -p "${CLONE_TEST_DIR}/src_perg/data/live"
printf 'admin_token = "33333333333333333333333333333333"\n' > "${CLONE_TEST_DIR}/src_perg/data/live/pergamon.toml"
(
  PERGAMON_TEST_BLOCK_DEVS="/dev/sdc:/dev/sdc4:/dev/sdc5"
  MOCK_MOUNTPOINTS="${CLONE_TEST_DIR}/src_perg/data"
  export MOCK_MOUNTPOINTS
  # shellcheck source=scripts/pergamon-flash
  source "${FLASH_SCRIPT}"
  CLONE_FROM="${CLONE_TEST_DIR}/src_perg"
  DEVICE="/dev/sdb"
  WITH_DATA=1
  wdir="${CLONE_TEST_DIR}/work_case3"
  dst="${CLONE_TEST_DIR}/dst_case3"
  mkdir -p "${wdir}" "${dst}/packs" "${dst}/models" "${dst}/bin" "${dst}/data"
  resolve_clone_sources "${wdir}"
  [[ "${src_data_mnt}" == "${CLONE_TEST_DIR}/src_perg/data" ]] || exit 1
  (( cleanup_src_mnt == 0 && cleanup_src_data_mnt == 0 )) || exit 1
  copy_clone_payload "${src_perg_mnt}" "${src_data_mnt}" "${dst}"
  [[ -f "${dst}/data/from_p4_stub.txt" ]] || exit 1
  [[ ! -e "${dst}/data/live/pergamon.toml" ]] || exit 1
) || fail "Directory --clone-from --with-data failed when <dir>/data is already a mountpoint"
if grep -q '^mount ' "${CLONE_TEST_DIR}/calls.log"; then
  fail "Directory --clone-from --with-data must not mount /dev/sdc5 when <dir>/data is already a mountpoint"
fi

# Case 4: --clone-from <MOUNTED_DIR> --with-data on legacy single-partition stick (no /dev/sdc5) -> falls back to <MOUNTED_DIR>/data.
: > "${CLONE_TEST_DIR}/calls.log"
(
  PERGAMON_TEST_BLOCK_DEVS="/dev/sdc:/dev/sdc4"
  # shellcheck source=scripts/pergamon-flash
  source "${FLASH_SCRIPT}"
  CLONE_FROM="${CLONE_TEST_DIR}/src_perg"
  DEVICE="/dev/sdb"
  WITH_DATA=1
  wdir="${CLONE_TEST_DIR}/work_case4"
  dst="${CLONE_TEST_DIR}/dst_case4"
  mkdir -p "${wdir}" "${dst}/packs" "${dst}/models" "${dst}/bin" "${dst}/data"
  resolve_clone_sources "${wdir}"
  [[ "${src_data_mnt}" == "${CLONE_TEST_DIR}/src_perg/data" ]] || exit 1
  (( cleanup_src_mnt == 0 && cleanup_src_data_mnt == 0 )) || exit 1
  copy_clone_payload "${src_perg_mnt}" "${src_data_mnt}" "${dst}"
  [[ -f "${dst}/data/from_p4_stub.txt" ]] || exit 1
  [[ ! -e "${dst}/data/live/pergamon.toml" ]] || exit 1
) || fail "Directory --clone-from --with-data failed legacy single-partition fallback"

# Case 5: --clone-from <BLOCK_DEV> --with-data shares the same src_p5 resolution/mount logic.
: > "${CLONE_TEST_DIR}/calls.log"
(
  PERGAMON_TEST_BLOCK_DEVS="/dev/sdc:/dev/sdc4:/dev/sdc5"
  # shellcheck source=scripts/pergamon-flash
  source "${FLASH_SCRIPT}"
  CLONE_FROM="/dev/sdc"
  DEVICE="/dev/sdb"
  WITH_DATA=1
  wdir="${CLONE_TEST_DIR}/work_case5"
  dst="${CLONE_TEST_DIR}/dst_case5"
  mkdir -p "${wdir}" "${dst}/packs" "${dst}/models" "${dst}/bin" "${dst}/data"
  resolve_clone_sources "${wdir}"
  [[ "${src_perg_mnt}" == "${wdir}/src-pergamon" ]] || exit 1
  [[ "${src_data_mnt}" == "${wdir}/src-data" ]] || exit 1
  (( cleanup_src_mnt == 1 && cleanup_src_data_mnt == 1 )) || exit 1
  copy_clone_payload "${src_perg_mnt}" "${src_data_mnt}" "${dst}"
  [[ "$(cat "${dst}/data/bookmarks.json")" == "from-ro-mounted-p5" ]] || exit 1
  [[ ! -e "${dst}/data/from_p4_stub.txt" ]] || exit 1
  [[ ! -e "${dst}/data/live/pergamon.toml" ]] || exit 1
) || fail "Block-device --clone-from --with-data failed shared Partition 5 mount path"

PATH="${ORIG_PATH}"
pass "pergamon-flash --clone-from <DIR|DEV> --with-data resolves Partition 5 (mounted, elsewhere, ro-mount, legacy)"

# 7. Test deploy/live/assets/run.sh with PERGAMON_RUN_DRY_RUN=1
STICK_WRITABLE="${TMP_DIR}/stick_writable"
mkdir -p "${STICK_WRITABLE}/bin" "${STICK_WRITABLE}/data" "${STICK_WRITABLE}/packs"
cp "${RUN_SCRIPT}" "${STICK_WRITABLE}/bin/run.sh"
chmod +x "${STICK_WRITABLE}/bin/run.sh"

run_writable_out="$(
  PERGAMON_RUN_DRY_RUN=1 \
  PERGAMON_ARCH_OVERRIDE=x86_64 \
  "${STICK_WRITABLE}/bin/run.sh" 2>&1
)"
printf '%s\n' "${run_writable_out}" | grep -q "x86_64-unknown-linux-musl/pergamon" || fail "run.sh did not map x86_64 -> x86_64-unknown-linux-musl"
printf '%s\n' "${run_writable_out}" | grep -q -- "--data ${STICK_WRITABLE}/data" || fail "run.sh did not select writable <stick>/data"
pass "run.sh selects <stick>/data when writable and maps x86_64 -> x86_64-unknown-linux-musl"

STICK_RO="${TMP_DIR}/stick_ro"
FAKE_HOME="${TMP_DIR}/fake_home"
mkdir -p "${STICK_RO}/bin" "${STICK_RO}/data" "${STICK_RO}/packs" "${FAKE_HOME}"
cp "${RUN_SCRIPT}" "${STICK_RO}/bin/run.sh"
chmod +x "${STICK_RO}/bin/run.sh"
chmod 0555 "${STICK_RO}/data"

run_ro_out="$(
  HOME="${FAKE_HOME}" \
  XDG_DATA_HOME="" \
  PERGAMON_RUN_DRY_RUN=1 \
  PERGAMON_ARCH_OVERRIDE=aarch64 \
  "${STICK_RO}/bin/run.sh" 2>&1
)"
printf '%s\n' "${run_ro_out}" | grep -q "falling back to: ${FAKE_HOME}/.local/share/pergamon" || fail "run.sh did not print home-dir fallback notice"
printf '%s\n' "${run_ro_out}" | grep -q -- "--data ${FAKE_HOME}/.local/share/pergamon" || fail "run.sh did not select \$HOME/.local/share/pergamon"
printf '%s\n' "${run_ro_out}" | grep -q "aarch64-unknown-linux-musl/pergamon" || fail "run.sh did not map aarch64 -> aarch64-unknown-linux-musl"
pass "run.sh falls back to \$HOME/.local/share/pergamon when data/ is read-only"

# 8. Verify deploy/live/assets/README.txt mentions Mode A, Mode B, Mode C, export-sqlite, and Secure Boot
[[ -f "${README_FILE}" ]] || fail "README.txt not found at ${README_FILE}"
grep -q "MODE A" "${README_FILE}" || fail "README.txt missing Mode A"
grep -q "MODE B" "${README_FILE}" || fail "README.txt missing Mode B"
grep -q "MODE C" "${README_FILE}" || fail "README.txt missing Mode C"
grep -q "export-sqlite" "${README_FILE}" || fail "README.txt missing export-sqlite"
grep -q "Secure Boot" "${README_FILE}" || fail "README.txt missing Secure Boot"
pass "README.txt documents Mode A, Mode B, Mode C, export-sqlite, and Secure Boot"

printf '\nALL TESTS PASSED\n'
