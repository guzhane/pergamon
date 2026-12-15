#!/usr/bin/env bash
# Offline verification tests for Pergamon appliance setup, kiosk launcher, and systemd unit.

set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
SETUP_SCRIPT="${REPO_ROOT}/deploy/appliance/setup-appliance.sh"
KIOSK_SCRIPT="${REPO_ROOT}/deploy/appliance/kiosk-launch.sh"
SYSTEMD_UNIT="${REPO_ROOT}/deploy/systemd/pergamon.service"

TMP_DIR="$(mktemp -d)"
cleanup() {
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
bash -n "${SETUP_SCRIPT}" "${KIOSK_SCRIPT}"
pass "bash -n syntax check passed for setup-appliance.sh and kiosk-launch.sh"

# 2. --help mentions --stage, --live-mode, and auto
help_out="$("${SETUP_SCRIPT}" --help)"
printf '%s\n' "${help_out}" | grep -q -- '--stage' || fail "--help missing --stage"
printf '%s\n' "${help_out}" | grep -q -- '--live-mode' || fail "--help missing --live-mode"
printf '%s\n' "${help_out}" | grep -q -- 'auto' || fail "--help missing auto profile"
pass "setup-appliance.sh --help documents --stage, --live-mode, and auto"

# 3. Invalid --stage fails with non-zero exit code
if "${SETUP_SCRIPT}" --stage foo >/dev/null 2>&1; then
  fail "Invalid --stage foo unexpectedly succeeded"
fi
pass "setup-appliance.sh rejects invalid --stage foo"

# Helper to build an isolated PATH directory for kiosk-launch.sh tests
build_isolated_bin() {
  local dir="$1"
  mkdir -p "${dir}"

  local tool
  for tool in bash env mkdir sed sleep; do
    local target
    target="$(command -v "${tool}")"
    ln -sf "${target}" "${dir}/${tool}"
  done

  cat > "${dir}/curl" <<'EOF'
#!/usr/bin/env bash
printf '200'
EOF
  chmod +x "${dir}/curl"
}

# 4. kiosk-launch.sh prefers mocked cog over mocked chromium when both exist
BIN_BOTH="${TMP_DIR}/bin_both"
build_isolated_bin "${BIN_BOTH}"

cat > "${BIN_BOTH}/cog" <<'EOF'
#!/usr/bin/env bash
printf 'MOCK_COG:%s\n' "$*"
EOF
chmod +x "${BIN_BOTH}/cog"

cat > "${BIN_BOTH}/chromium" <<'EOF'
#!/usr/bin/env bash
printf 'MOCK_CHROMIUM:%s\n' "$*"
EOF
chmod +x "${BIN_BOTH}/chromium"

kiosk_out="$(
  PATH="${BIN_BOTH}" \
  PERGAMON_HEALTH_TIMEOUT=2 \
  PERGAMON_KIOSK_DATA_DIR="${TMP_DIR}/kiosk_profile_both" \
  bash "${KIOSK_SCRIPT}" 2>/dev/null
)"
[[ "${kiosk_out}" == "MOCK_COG:--platform=wl http://127.0.0.1:8080/" ]] || fail "Expected cog to be preferred, got: ${kiosk_out}"
pass "kiosk-launch.sh prefers cog over chromium when both are present"

# 5. kiosk-launch.sh falls back to mocked chromium when cog is absent
BIN_CHROMIUM="${TMP_DIR}/bin_chromium"
build_isolated_bin "${BIN_CHROMIUM}"

cat > "${BIN_CHROMIUM}/chromium" <<'EOF'
#!/usr/bin/env bash
printf 'MOCK_CHROMIUM:%s\n' "$*"
EOF
chmod +x "${BIN_CHROMIUM}/chromium"

kiosk_fallback_out="$(
  PATH="${BIN_CHROMIUM}" \
  PERGAMON_HEALTH_TIMEOUT=2 \
  PERGAMON_KIOSK_DATA_DIR="${TMP_DIR}/kiosk_profile_fallback" \
  bash "${KIOSK_SCRIPT}" 2>/dev/null
)"
[[ "${kiosk_fallback_out}" == MOCK_CHROMIUM:*--kiosk*http://127.0.0.1:8080/* ]] || fail "Expected chromium fallback, got: ${kiosk_fallback_out}"
pass "kiosk-launch.sh falls back to chromium when cog is absent"

# 6. deploy/systemd/pergamon.service contains recursive chown -R pergamon:pergamon /mnt/pergamon/data
grep -qF 'chown -R pergamon:pergamon /mnt/pergamon/data' "${SYSTEMD_UNIT}" || fail "pergamon.service missing recursive chown on /mnt/pergamon/data"
pass "deploy/systemd/pergamon.service contains recursive chown -R pergamon:pergamon /mnt/pergamon/data"

printf 'All appliance tests passed.\n'
