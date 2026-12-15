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
printf '%s\n' "${flash_dry_out}" | grep -q "PERGAMON" || fail "Flash dry-run missing PERGAMON partition"
printf '%s\n' "${flash_dry_out}" | grep -q "pergamon verify" || fail "Flash dry-run missing pergamon verify"

clone_dry_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --clone-from /mnt/source-stick --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${clone_dry_out}" | grep -q "data/live/pergamon.toml" || fail "Clone dry-run missing data/live/pergamon.toml exclusion"
printf '%s\n' "${clone_dry_out}" | grep -q "empty" || fail "Clone dry-run without --with-data should state data/ is empty"

clone_with_data_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --clone-from /mnt/source-stick --with-data --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${clone_with_data_out}" | grep -q "copied (--with-data)" || fail "Clone dry-run with --with-data should state data/ is copied"
printf '%s\n' "${clone_with_data_out}" | grep -q "excluding data/live/pergamon.toml" || fail "Clone dry-run with --with-data must still exclude data/live/pergamon.toml"

update_dry_out="$(
  PERGAMON_ROOT_DISK_OVERRIDE=/dev/sda \
  PERGAMON_DEV_MODEL_OVERRIDE="USB Flash" \
  PERGAMON_DEV_SIZE_OVERRIDE="238G" \
  "${FLASH_SCRIPT}" --device /dev/sdb --update-os /tmp/update.img.zst --dry-run --yes-i-know-what-i-am-doing 2>&1
)"
printf '%s\n' "${update_dry_out}" | grep -q "PERGAMON is untouched" || fail "Update-os dry-run must state PERGAMON is untouched"
printf '%s\n' "${update_dry_out}" | grep -q "Fallback slot:" || fail "Update-os dry-run must state fallback slot is preserved"
pass "pergamon-flash --dry-run succeeds for flash, --clone-from, and --update-os"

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
