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
  "${SCRIPT_DIR}/overlay/usr/lib/systemd/system-generators/pergamon-memory-generator"
do
  bash -n "${f}" || fail "bash -n failed on ${f}"
  [[ -x "${f}" ]] || fail "Expected executable bit on ${f}"
done
pass "bash -n and +x checks on all scripts"

# 2. Verify packages.list inclusions and exclusions (ignoring comments).
pkg_lines="$(grep -vE '^\s*(#|$)' "${SCRIPT_DIR}/packages.list")"

for required in cage cog shim-signed avahi-daemon sqlite3 zstd xz-utils; do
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

printf '[test_live_config] ALL TESTS PASSED\n'
