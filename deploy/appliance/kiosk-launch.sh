#!/usr/bin/env bash
# Pergamon Dedicated Appliance Kiosk Launcher
#
# Waits for the local Pergamon server (/health -> HTTP 200) and then launches
# Chromium in full-screen offline kiosk mode on the local HDMI/touchscreen.

set -euo pipefail

PERGAMON_PORT="${PERGAMON_PORT:-8080}"
PERGAMON_HEALTH_TIMEOUT="${PERGAMON_HEALTH_TIMEOUT:-60}"
PERGAMON_HEALTH_URL="http://127.0.0.1:${PERGAMON_PORT}/health"
PERGAMON_APP_URL="http://127.0.0.1:${PERGAMON_PORT}/"
# Persist Chromium profile in /var/cache/pergamon-kiosk (via systemd CacheDirectory)
# instead of /run tmpfs so browser caches never exhaust RAM on 512 MB - 1 GB Pis.
PERGAMON_KIOSK_DATA_DIR="${PERGAMON_KIOSK_DATA_DIR:-/var/cache/pergamon-kiosk/chromium-profile}"

log() {
  printf '[pergamon-kiosk] %s\n' "$*" >&2
}

probe_health() {
  if command -v curl >/dev/null 2>&1; then
    local code
    code="$(curl -fsS -o /dev/null -w '%{http_code}' --max-time 2 "${PERGAMON_HEALTH_URL}" 2>/dev/null || true)"
    [[ "${code}" == "200" ]]
    return
  fi

  if command -v wget >/dev/null 2>&1; then
    wget -q --spider --timeout=2 "${PERGAMON_HEALTH_URL}" >/dev/null 2>&1
    return
  fi

  log "Error: neither curl nor wget is installed to probe ${PERGAMON_HEALTH_URL}"
  return 1
}

find_chromium() {
  local bin
  for bin in chromium chromium-browser google-chrome; do
    if command -v "${bin}" >/dev/null 2>&1; then
      printf '%s\n' "${bin}"
      return 0
    fi
  done
  return 1
}

wait_for_pergamon() {
  local elapsed=0
  log "Waiting for Pergamon at ${PERGAMON_HEALTH_URL} (timeout: ${PERGAMON_HEALTH_TIMEOUT}s)..."
  while (( elapsed < PERGAMON_HEALTH_TIMEOUT )); do
    if probe_health; then
      log "Pergamon is healthy (HTTP 200)."
      return 0
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done

  log "Timed out after ${PERGAMON_HEALTH_TIMEOUT}s waiting for ${PERGAMON_HEALTH_URL}."
  return 1
}

main() {
  wait_for_pergamon

  local chromium_bin
  if ! chromium_bin="$(find_chromium)"; then
    log "Error: Chromium binary not found (tried: chromium, chromium-browser, google-chrome)."
    exit 1
  fi

  mkdir -p "${PERGAMON_KIOSK_DATA_DIR}"

  # Clear Chromium crash flags so power-loss reboots never show a "Restore pages?" bubble.
  local prefs="${PERGAMON_KIOSK_DATA_DIR}/Default/Preferences"
  if [[ -f "${prefs}" ]]; then
    sed -i 's/"exited_cleanly":false/"exited_cleanly":true/g; s/"exit_type":"Crashed"/"exit_type":"Normal"/g' "${prefs}" || true
  fi

  log "Launching ${chromium_bin} in kiosk mode -> ${PERGAMON_APP_URL}"
  exec "${chromium_bin}" \
    --kiosk \
    --noerrdialogs \
    --disable-infobars \
    --disable-translate \
    --no-first-run \
    --disable-session-crashed-bubble \
    --disable-features=TranslateUI \
    --check-for-update-interval=31536000 \
    --password-store=basic \
    --ozone-platform-hint=auto \
    --user-data-dir="${PERGAMON_KIOSK_DATA_DIR}" \
    "${PERGAMON_APP_URL}"
}

main "$@"
