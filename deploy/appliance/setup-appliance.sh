#!/usr/bin/env bash
# Pergamon Dedicated Appliance & Off-Grid "Ark Hotspot" Setup Script
#
# Idempotent installer configuring:
#   - Auto-mount of external library drive (LABEL=PERGAMON -> /mnt/pergamon)
#   - pergamon.service (always enabled, serving LAN simultaneously on 0.0.0.0)
#   - Avahi mDNS advertisement (http://pergamon.local:<port>)
#   - pergamon-kiosk.service (optional --kiosk: full-screen Chromium on HDMI/touchscreen)
#   - pergamon-ark-hotspot.service (optional --hotspot: 30s off-grid Wi-Fi AP fallback)
#
# Usage:
#   sudo ./setup-appliance.sh [--kiosk] [--hotspot] [--port 8080] [--drive-label PERGAMON]

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

ENABLE_KIOSK=0
ENABLE_HOTSPOT=0
PERGAMON_PORT="8080"
PERGAMON_BIND="0.0.0.0"
PERGAMON_PROFILE="pi3"
DRIVE_LABEL="PERGAMON"
MOUNT_POINT="/mnt/pergamon"
SERVICE_USER="pergamon"
PERGAMON_BIN="/usr/local/bin/pergamon"
CONFIG_DIR="/etc/pergamon"
LIBEXEC_DIR="/usr/local/libexec/pergamon"

usage() {
  cat <<'EOF'
Usage: setup-appliance.sh [OPTIONS]

Options:
  --kiosk                Enable full-screen Chromium kiosk on local HDMI/touchscreen
  --hotspot              Enable 30s off-grid "Ark Hotspot" (PERGAMON-LIBRARY AP + captive portal)
  --port <N>             TCP port for Pergamon HTTP server (default: 8080)
  --drive-label <LABEL>  Filesystem label to auto-mount at /mnt/pergamon (default: PERGAMON)
  --bind <ADDR>          Bind address for Pergamon server (default: 0.0.0.0)
  --profile <PROFILE>    Hardware profile: pi-zero, pi3, pi4, pi5, desktop (default: pi3)
  --mount-point <DIR>    Mount point for the library drive (default: /mnt/pergamon)
  --binary <PATH>        Path to the pergamon binary (default: /usr/local/bin/pergamon)
  --user <USER>          System user running Pergamon services (default: pergamon)
  -h, --help             Show this help message
EOF
}

log() {
  printf '[pergamon-setup] %s\n' "$*"
}

die() {
  printf '[pergamon-setup] ERROR: %s\n' "$*" >&2
  exit 1
}

parse_args() {
  while (( $# > 0 )); do
    case "$1" in
      --kiosk)
        ENABLE_KIOSK=1
        shift
        ;;
      --hotspot)
        ENABLE_HOTSPOT=1
        shift
        ;;
      --port)
        [[ $# -ge 2 ]] || die "--port requires a value"
        PERGAMON_PORT="$2"
        shift 2
        ;;
      --port=*)
        PERGAMON_PORT="${1#*=}"
        shift
        ;;
      --drive-label)
        [[ $# -ge 2 ]] || die "--drive-label requires a value"
        DRIVE_LABEL="$2"
        shift 2
        ;;
      --drive-label=*)
        DRIVE_LABEL="${1#*=}"
        shift
        ;;
      --bind)
        [[ $# -ge 2 ]] || die "--bind requires a value"
        PERGAMON_BIND="$2"
        shift 2
        ;;
      --profile)
        [[ $# -ge 2 ]] || die "--profile requires a value"
        PERGAMON_PROFILE="$2"
        shift 2
        ;;
      --mount-point)
        [[ $# -ge 2 ]] || die "--mount-point requires a value"
        MOUNT_POINT="$2"
        shift 2
        ;;
      --binary)
        [[ $# -ge 2 ]] || die "--binary requires a value"
        PERGAMON_BIN="$2"
        shift 2
        ;;
      --user)
        [[ $# -ge 2 ]] || die "--user requires a value"
        SERVICE_USER="$2"
        shift 2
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

  if ! [[ "${PERGAMON_PORT}" =~ ^[0-9]+$ ]] || (( PERGAMON_PORT < 1 || PERGAMON_PORT > 65535 )); then
    die "Invalid --port '${PERGAMON_PORT}': must be an integer between 1 and 65535"
  fi

  if [[ -z "${DRIVE_LABEL}" ]] || [[ "${DRIVE_LABEL}" =~ [[:space:]] ]]; then
    die "Invalid --drive-label '${DRIVE_LABEL}': must be non-empty without whitespace"
  fi

  case "${PERGAMON_PROFILE}" in
    pi-zero|pi3|pi4|pi5|desktop) ;;
    *) die "Invalid --profile '${PERGAMON_PROFILE}': expected pi-zero, pi3, pi4, pi5, or desktop" ;;
  esac
}

ensure_root() {
  if (( EUID != 0 )); then
    die "This script must be run as root (try: sudo $0 $*)"
  fi
}

ensure_user() {
  if ! id -u "${SERVICE_USER}" >/dev/null 2>&1; then
    log "Creating system user '${SERVICE_USER}'..."
    useradd --system --create-home --home-dir "/var/lib/pergamon" --shell /usr/sbin/nologin "${SERVICE_USER}"
  fi

  if (( ENABLE_KIOSK == 1 )); then
    local grp
    for grp in video render input tty; do
      if getent group "${grp}" >/dev/null 2>&1; then
        usermod -aG "${grp}" "${SERVICE_USER}"
      fi
    done
  fi
}

ensure_directories() {
  install -d -m 0755 "${CONFIG_DIR}" "${LIBEXEC_DIR}" "${MOUNT_POINT}"
  install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" /var/lib/pergamon
  install -d -m 0755 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
    "${MOUNT_POINT}/packs" "${MOUNT_POINT}/data" "${MOUNT_POINT}/models"
}

install_assets() {
  log "Installing appliance scripts and hotspot configs..."
  [[ -f "${SCRIPT_DIR}/kiosk-launch.sh" ]] || die "Missing ${SCRIPT_DIR}/kiosk-launch.sh"
  [[ -f "${SCRIPT_DIR}/ark-hotspot-fallback.sh" ]] || die "Missing ${SCRIPT_DIR}/ark-hotspot-fallback.sh"
  [[ -f "${SCRIPT_DIR}/hostapd.conf" ]] || die "Missing ${SCRIPT_DIR}/hostapd.conf"
  [[ -f "${SCRIPT_DIR}/dnsmasq-captive.conf" ]] || die "Missing ${SCRIPT_DIR}/dnsmasq-captive.conf"

  install -m 0755 "${SCRIPT_DIR}/kiosk-launch.sh" "${LIBEXEC_DIR}/kiosk-launch.sh"
  install -m 0755 "${SCRIPT_DIR}/ark-hotspot-fallback.sh" "${LIBEXEC_DIR}/ark-hotspot-fallback.sh"
  install -m 0644 "${SCRIPT_DIR}/hostapd.conf" "${CONFIG_DIR}/hostapd.conf"
  install -m 0644 "${SCRIPT_DIR}/dnsmasq-captive.conf" "${CONFIG_DIR}/dnsmasq-captive.conf"
}

configure_fstab() {
  local fstab="/etc/fstab"
  local marker="# pergamon-appliance-mount"
  local entry="LABEL=${DRIVE_LABEL}  ${MOUNT_POINT}  auto  defaults,nofail,noatime,x-systemd.device-timeout=10s  0  2"

  log "Configuring ${fstab} to auto-mount LABEL=${DRIVE_LABEL} at ${MOUNT_POINT}..."
  touch "${fstab}"
  if grep -qF "${marker}" "${fstab}"; then
    local tmp
    tmp="$(mktemp)"
    awk -v m="${marker}" '
      $0 == m { skip_next = 1; next }
      skip_next { skip_next = 0; next }
      { print }
    ' "${fstab}" > "${tmp}"
    printf '%s\n%s\n' "${marker}" "${entry}" >> "${tmp}"
    install -m 0644 "${tmp}" "${fstab}"
    rm -f "${tmp}"
  elif awk -v mp="${MOUNT_POINT}" '!/^[[:space:]]*#/ && NF >= 2 && $2 == mp { found = 1 } END { exit !found }' "${fstab}"; then
    log "Existing fstab entry for ${MOUNT_POINT} already present; preserving."
  else
    printf '%s\n%s\n' "${marker}" "${entry}" >> "${fstab}"
  fi
}

write_config_files() {
  log "Writing ${CONFIG_DIR}/appliance.env and ${CONFIG_DIR}/pergamon.toml..."

  cat > "${CONFIG_DIR}/appliance.env" <<EOF
# Managed by setup-appliance.sh
PERGAMON_PROFILE=${PERGAMON_PROFILE}
PERGAMON_BIND=${PERGAMON_BIND}
PERGAMON_PORT=${PERGAMON_PORT}
PERGAMON_PACKS_DIR=${MOUNT_POINT}/packs
PERGAMON_DATA_DIR=${MOUNT_POINT}/data
PERGAMON_MODELS_DIR=${MOUNT_POINT}/models
ARK_HOSTAPD_CONF=${CONFIG_DIR}/hostapd.conf
ARK_DNSMASQ_CONF=${CONFIG_DIR}/dnsmasq-captive.conf
EOF
  chmod 0644 "${CONFIG_DIR}/appliance.env"

  if [[ ! -f "${CONFIG_DIR}/pergamon.toml" ]]; then
    cat > "${CONFIG_DIR}/pergamon.toml" <<EOF
# Pergamon Appliance configuration
# Runtime overrides from /etc/pergamon/appliance.env take precedence.

profile = "${PERGAMON_PROFILE}"

[server]
bind = "${PERGAMON_BIND}"
port = ${PERGAMON_PORT}

[storage]
packs_dir = "${MOUNT_POINT}/packs"
data_dir = "${MOUNT_POINT}/data"
models_dir = "${MOUNT_POINT}/models"

[keeper]
enabled = false
timeout_secs = 60
EOF
    chmod 0644 "${CONFIG_DIR}/pergamon.toml"
  fi
}

write_avahi_service() {
  if [[ -d /etc/avahi/services ]]; then
    log "Configuring Avahi mDNS service (pergamon.local:${PERGAMON_PORT})..."
    cat > /etc/avahi/services/pergamon.service <<EOF
<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<service-group>
  <name replace-wildcards="yes">Pergamon Offline Library on %h</name>
  <service>
    <type>_http._tcp</type>
    <port>${PERGAMON_PORT}</port>
    <txt-record>path=/</txt-record>
  </service>
</service-group>
EOF
    chmod 0644 /etc/avahi/services/pergamon.service
  fi
}

write_systemd_units() {
  log "Writing systemd units (pergamon.service, pergamon-kiosk.service, pergamon-ark-hotspot.service)..."

  local mount_unit
  if command -v systemd-escape >/dev/null 2>&1; then
    mount_unit="$(systemd-escape --path --suffix=mount "${MOUNT_POINT}")"
  else
    mount_unit="$(printf '%s' "${MOUNT_POINT#/}" | tr '/' '-').mount"
  fi

  cat > /etc/systemd/system/pergamon.service <<EOF
[Unit]
Description=Pergamon Offline Survival & Reference Library Server
Documentation=https://github.com/pergamon-project/pergamon
After=local-fs.target network.target ${mount_unit}

[Service]
Type=simple
User=${SERVICE_USER}
Group=${SERVICE_USER}
EnvironmentFile=-${CONFIG_DIR}/appliance.env
ExecStartPre=+/usr/bin/install -d -m 0755 -o ${SERVICE_USER} -g ${SERVICE_USER} ${MOUNT_POINT}/packs ${MOUNT_POINT}/data ${MOUNT_POINT}/models
ExecStart=${PERGAMON_BIN} serve --config ${CONFIG_DIR}/pergamon.toml
Restart=on-failure
RestartSec=3
Nice=10
MemoryMax=128M
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=-${MOUNT_POINT}/data
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF

  cat > /etc/systemd/system/pergamon-kiosk.service <<EOF
[Unit]
Description=Pergamon Dedicated Full-Screen Kiosk Browser
After=pergamon.service systemd-user-sessions.service getty@tty1.service
Wants=pergamon.service
Conflicts=getty@tty1.service

[Service]
Type=simple
User=${SERVICE_USER}
Group=${SERVICE_USER}
PAMName=login
TTYPath=/dev/tty1
TTYReset=yes
TTYVHangup=yes
TTYVTDisallocate=yes
StandardInput=tty
StandardOutput=journal
StandardError=journal
RuntimeDirectory=pergamon-kiosk
RuntimeDirectoryMode=0700
EnvironmentFile=-${CONFIG_DIR}/appliance.env
Environment=XDG_RUNTIME_DIR=/run/pergamon-kiosk
ExecStart=/bin/sh -c 'if command -v cage >/dev/null 2>&1; then exec cage -s -- ${LIBEXEC_DIR}/kiosk-launch.sh; else exec xinit ${LIBEXEC_DIR}/kiosk-launch.sh -- :0 vt1 -nocursor; fi'
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

  cat > /etc/systemd/system/pergamon-ark-hotspot.service <<EOF
[Unit]
Description=Pergamon Off-Grid Ark Hotspot Fallback (PERGAMON-LIBRARY)
After=network.target pergamon.service
Wants=pergamon.service

[Service]
Type=simple
EnvironmentFile=-${CONFIG_DIR}/appliance.env
ExecStart=${LIBEXEC_DIR}/ark-hotspot-fallback.sh
KillMode=mixed
KillSignal=SIGTERM
TimeoutStopSec=15
Restart=no

[Install]
WantedBy=multi-user.target
EOF

  chmod 0644 \
    /etc/systemd/system/pergamon.service \
    /etc/systemd/system/pergamon-kiosk.service \
    /etc/systemd/system/pergamon-ark-hotspot.service
}

enable_services() {
  if ! command -v systemctl >/dev/null 2>&1; then
    log "systemctl not found; skipping service enablement."
    return 0
  fi

  systemctl daemon-reload

  if systemctl list-unit-files avahi-daemon.service >/dev/null 2>&1; then
    systemctl enable avahi-daemon.service >/dev/null 2>&1 || true
  fi

  log "Enabling pergamon.service (serving LAN on ${PERGAMON_BIND}:${PERGAMON_PORT})..."
  systemctl enable pergamon.service

  if (( ENABLE_KIOSK == 1 )); then
    log "Enabling pergamon-kiosk.service..."
    systemctl enable pergamon-kiosk.service
  else
    systemctl disable pergamon-kiosk.service >/dev/null 2>&1 || true
  fi

  if (( ENABLE_HOTSPOT == 1 )); then
    # Disable stock hostapd/dnsmasq daemons so they never interfere with LAN boot;
    # pergamon-ark-hotspot.service launches them on demand only if no router is found.
    systemctl disable --now hostapd.service dnsmasq.service >/dev/null 2>&1 || true
    log "Enabling pergamon-ark-hotspot.service..."
    systemctl enable pergamon-ark-hotspot.service
  else
    systemctl disable pergamon-ark-hotspot.service >/dev/null 2>&1 || true
  fi
}

main() {
  parse_args "$@"
  ensure_root "$@"
  ensure_user
  ensure_directories
  install_assets
  configure_fstab
  write_config_files
  write_avahi_service
  write_systemd_units
  enable_services

  log "Pergamon appliance setup complete."
  log "  Server:      http://pergamon.local:${PERGAMON_PORT}/ (bind=${PERGAMON_BIND})"
  log "  Drive mount: LABEL=${DRIVE_LABEL} -> ${MOUNT_POINT}"
  log "  Kiosk mode:  $( (( ENABLE_KIOSK == 1 )) && echo enabled || echo disabled )"
  log "  Ark Hotspot: $( (( ENABLE_HOTSPOT == 1 )) && echo enabled || echo disabled )"
  if [[ ! -x "${PERGAMON_BIN}" ]]; then
    log "  Note: install the compiled binary to ${PERGAMON_BIN} before starting pergamon.service."
  fi
}

main "$@"
