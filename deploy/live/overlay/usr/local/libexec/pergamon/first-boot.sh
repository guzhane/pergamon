#!/usr/bin/env bash
# Pergamon Live USB First-Boot Configuration
#
# Generates a unique per-stick admin_token on first boot in
# ${PERGAMON_MOUNT_POINT}/data/live/pergamon.toml and ensures
# ${PERGAMON_CONFIG_LINK} symlinks to it.
#
# Idempotent: never overwrites an existing pergamon.toml or admin_token.

set -euo pipefail

MOUNT_POINT="${PERGAMON_MOUNT_POINT:-/mnt/pergamon}"
CONFIG_LINK="${PERGAMON_CONFIG_LINK:-/etc/pergamon/pergamon.toml}"
SERVICE_USER="${PERGAMON_SERVICE_USER:-pergamon}"
SKIP_CHOWN="${PERGAMON_SKIP_CHOWN:-0}"

LIVE_DATA_DIR="${MOUNT_POINT}/data/live"
TARGET_CONFIG="${LIVE_DATA_DIR}/pergamon.toml"

log() {
  printf '[pergamon-first-boot] %s\n' "$*"
}

generate_admin_token() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 16
  else
    od -An -tx1 -N16 /dev/urandom | tr -d ' \n'
  fi
}

main() {
  mkdir -p "${LIVE_DATA_DIR}" "$(dirname -- "${CONFIG_LINK}")"

  if [[ ! -f "${TARGET_CONFIG}" ]]; then
    local token tmp_cfg
    token="$(generate_admin_token)"
    tmp_cfg="$(mktemp "${LIVE_DATA_DIR}/.pergamon.toml.XXXXXX")"
    chmod 0640 "${tmp_cfg}"
    if [[ "${SKIP_CHOWN}" != "1" ]]; then
      chown "root:${SERVICE_USER}" "${tmp_cfg}"
    fi

    cat > "${tmp_cfg}" <<EOF
# Pergamon Live USB configuration (generated on first boot)
profile = "auto"

[server]
bind = "0.0.0.0"
port = 8080
admin_token = "${token}"

[storage]
packs_dir = "${MOUNT_POINT}/packs"
data_dir = "${MOUNT_POINT}/data"
models_dir = "${MOUNT_POINT}/models"

[keeper]
enabled = true
endpoint = "http://127.0.0.1:11434"
EOF

    mv "${tmp_cfg}" "${TARGET_CONFIG}"
    log "Generated ${TARGET_CONFIG} with a fresh admin_token."
  else
    log "Existing ${TARGET_CONFIG} found; preserving existing admin_token."
  fi

  ln -sfn "${TARGET_CONFIG}" "${CONFIG_LINK}"
  log "Linked ${CONFIG_LINK} -> ${TARGET_CONFIG}."
}

main "$@"
