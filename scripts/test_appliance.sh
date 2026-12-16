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

# 2. --help mentions --stage, --live-mode, --data-label, and auto
help_out="$("${SETUP_SCRIPT}" --help)"
printf '%s\n' "${help_out}" | grep -q -- '--stage' || fail "--help missing --stage"
printf '%s\n' "${help_out}" | grep -q -- '--live-mode' || fail "--help missing --live-mode"
printf '%s\n' "${help_out}" | grep -q -- '--data-label' || fail "--help missing --data-label"
printf '%s\n' "${help_out}" | grep -q -- 'auto' || fail "--help missing auto profile"
pass "setup-appliance.sh --help documents --stage, --live-mode, --data-label, and auto"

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

# 6. deploy/systemd/pergamon.service handles exfat & legacy ext4, orders after pergamon-data-mount.service,
#    runs recursive chown on /mnt/pergamon/data, and preserves 0640 root:pergamon on data/live/pergamon.toml
grep -qF 'After=network-online.target local-fs.target pergamon-data-mount.service mnt-pergamon.mount mnt-pergamon-data.mount' "${SYSTEMD_UNIT}" \
  || fail "pergamon.service missing pergamon-data-mount.service + mount unit ordering"
grep -qF 'findmnt -rn -o FSTYPE --mountpoint /mnt/pergamon' "${SYSTEMD_UNIT}" \
  || fail "pergamon.service missing hardened findmnt --mountpoint check"
grep -qF 'findmnt -rn -o FSTYPE --target /mnt/pergamon/data' "${SYSTEMD_UNIT}" \
  || fail "pergamon.service missing hardened findmnt --target check"
grep -qF 'chown -R pergamon:pergamon /mnt/pergamon/data' "${SYSTEMD_UNIT}" \
  || fail "pergamon.service missing recursive chown on /mnt/pergamon/data"
grep -qF 'chown root:pergamon /mnt/pergamon/data/live/pergamon.toml; chmod 0640 /mnt/pergamon/data/live/pergamon.toml' "${SYSTEMD_UNIT}" \
  || fail "pergamon.service missing 0640 root:pergamon preservation on data/live/pergamon.toml"
pass "deploy/systemd/pergamon.service handles exfat + legacy ext4 and preserves 0640 root:pergamon on pergamon.toml"

# 7. Test Mode B setup-appliance.sh install_assets() and write_systemd_units() wiring to mount-pergamon.sh
UNIT_OUT="${TMP_DIR}/systemd"
LIBEXEC_OUT="${TMP_DIR}/libexec"
CONFIG_OUT="${TMP_DIR}/etc_pergamon"
mkdir -p "${UNIT_OUT}" "${LIBEXEC_OUT}" "${CONFIG_OUT}"
(
  # shellcheck source=deploy/appliance/setup-appliance.sh
  source "${SETUP_SCRIPT}"
  LIVE_MODE=0
  LIBEXEC_DIR="${LIBEXEC_OUT}"
  CONFIG_DIR="${CONFIG_OUT}"
  install_assets >/dev/null
  PERGAMON_SYSTEMD_DIR="${UNIT_OUT}" write_systemd_units >/dev/null
)

[[ -x "${LIBEXEC_OUT}/mount-pergamon.sh" ]] \
  || fail "Mode B install_assets did not install executable mount-pergamon.sh"
[[ -f "${UNIT_OUT}/pergamon-data-mount.service" ]] \
  || fail "Mode B write_systemd_units did not generate pergamon-data-mount.service"
grep -qF "ExecStart=${LIBEXEC_OUT}/mount-pergamon.sh mount" "${UNIT_OUT}/pergamon-data-mount.service" \
  || fail "Mode B pergamon-data-mount.service missing ExecStart mount-pergamon.sh mount"
grep -qF "ExecStop=${LIBEXEC_OUT}/mount-pergamon.sh umount" "${UNIT_OUT}/pergamon-data-mount.service" \
  || fail "Mode B pergamon-data-mount.service missing ExecStop mount-pergamon.sh umount"
grep -qF 'Environment=PERGAMON_ALLOW_MISSING=1' "${UNIT_OUT}/pergamon-data-mount.service" \
  || fail "Mode B pergamon-data-mount.service missing PERGAMON_ALLOW_MISSING=1"
grep -qF 'Environment=PERGAMON_LABEL=PERGAMON' "${UNIT_OUT}/pergamon-data-mount.service" \
  || fail "Mode B pergamon-data-mount.service missing PERGAMON_LABEL=PERGAMON"
grep -qF 'Environment=PERGAMON_DATA_LABEL=PERG-DATA' "${UNIT_OUT}/pergamon-data-mount.service" \
  || fail "Mode B pergamon-data-mount.service missing PERGAMON_DATA_LABEL=PERG-DATA"
grep -qF 'pergamon-data-mount.service' "${UNIT_OUT}/pergamon.service" \
  || fail "Mode B pergamon.service missing After=pergamon-data-mount.service"
grep -qF 'mnt-pergamon.mount mnt-pergamon-data.mount' "${UNIT_OUT}/pergamon.service" \
  || fail "Mode B pergamon.service missing custom fstab mount unit ordering"
grep -qF 'chown root:pergamon "/mnt/pergamon/data/live/pergamon.toml"; chmod 0640 "/mnt/pergamon/data/live/pergamon.toml"' "${UNIT_OUT}/pergamon.service" \
  || fail "Mode B pergamon.service missing 0640 root:pergamon preservation on pergamon.toml"
pass "Mode B setup-appliance.sh wires pergamon-data-mount.service + mount-pergamon.sh and preserves pergamon.toml permissions"

# 8. Test idempotent cleanup of legacy single-line and multi-line # pergamon-appliance-mount /etc/fstab blocks
fstab_single="${TMP_DIR}/fstab_legacy_single"
cat > "${fstab_single}" <<'EOF'
# Existing system entry
UUID=1111-2222  /boot/firmware  vfat  defaults  0  2
# pergamon-appliance-mount
LABEL=PERGAMON  /mnt/pergamon  auto  defaults,nofail,noatime,x-systemd.device-timeout=10s  0  2
# Custom user mount
UUID=3333-4444  /mnt/backup     ext4  defaults,nofail  0  2
EOF

fstab_multi="${TMP_DIR}/fstab_legacy_multi"
cat > "${fstab_multi}" <<'EOF'
UUID=1111-2222  /boot/firmware  vfat  defaults  0  2
# pergamon-appliance-mount
LABEL=PERGAMON  /mnt/pergamon  exfat  defaults,nofail,noatime,uid=950,gid=950,umask=022,x-systemd.device-timeout=10s  0  0
LABEL=PERG-DATA  /mnt/pergamon/data  ext4  defaults,nofail,noatime,x-systemd.device-timeout=10s,x-systemd.requires-mounts-for=/mnt/pergamon  0  2
# /pergamon-appliance-mount
UUID=3333-4444  /mnt/backup     ext4  defaults,nofail  0  2
EOF

(
  # shellcheck source=deploy/appliance/setup-appliance.sh
  source "${SETUP_SCRIPT}"
  PERGAMON_FSTAB_PATH="${fstab_single}" configure_fstab >/dev/null
  # Second run verifies idempotency
  PERGAMON_FSTAB_PATH="${fstab_single}" configure_fstab >/dev/null

  PERGAMON_FSTAB_PATH="${fstab_multi}" configure_fstab >/dev/null
  PERGAMON_FSTAB_PATH="${fstab_multi}" configure_fstab >/dev/null
)

for f in "${fstab_single}" "${fstab_multi}"; do
  grep -qF 'UUID=1111-2222  /boot/firmware' "${f}" || fail "fstab cleanup clobbered /boot/firmware in ${f}"
  grep -qF 'UUID=3333-4444  /mnt/backup' "${f}" || fail "fstab cleanup clobbered /mnt/backup in ${f}"
  if grep -qE 'pergamon-appliance-mount|LABEL=PERGAMON|LABEL=PERG-DATA' "${f}"; then
    fail "fstab cleanup left managed Pergamon entries behind in ${f}"
  fi
done
pass "setup-appliance.sh configure_fstab idempotently cleans legacy fstab blocks and preserves unrelated entries"

printf 'All appliance tests passed.\n'
