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
#   sudo ./setup-appliance.sh [--kiosk] [--hotspot] [--port 8080] [--drive-label PERGAMON] [--wifi-country US]

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

ENABLE_KIOSK=0
ENABLE_HOTSPOT=0
LIVE_MODE=0
STAGE="all"
PERGAMON_PORT="8080"
PERGAMON_BIND="0.0.0.0"
PERGAMON_PROFILE="pi3"
DRIVE_LABEL="PERGAMON"
MOUNT_POINT="/mnt/pergamon"
SERVICE_USER="pergamon"
SERVICE_UID="950"
SERVICE_GID="950"
KIOSK_USER="pergamon-kiosk"
KIOSK_UID="951"
KIOSK_GID="951"
PERGAMON_BIN="/usr/local/bin/pergamon"
CONFIG_DIR="/etc/pergamon"
LIBEXEC_DIR="/usr/local/libexec/pergamon"
ARK_WIFI_COUNTRY="${ARK_WIFI_COUNTRY:-US}"
GENERATED_ADMIN_TOKEN=""
MEMORY_HIGH=""
MEMORY_MAX=""

usage() {
  cat <<'EOF'
Usage: setup-appliance.sh [OPTIONS]

Options:
  --kiosk                Enable full-screen Chromium kiosk on local HDMI/touchscreen
  --hotspot              Enable 30s off-grid "Ark Hotspot" (PERGAMON-LIBRARY AP + captive portal)
  --wifi-country <CC>    2-letter ISO 3166-1 Wi-Fi regulatory domain for hostapd (default: US or $ARK_WIFI_COUNTRY)
  --port <N>             TCP port for Pergamon HTTP server (default: 8080)
  --drive-label <LABEL>  Filesystem label to auto-mount at /mnt/pergamon (default: PERGAMON)
  --bind <ADDR>          Bind address for Pergamon server (default: 0.0.0.0)
  --profile <PROFILE>    Hardware profile: pi-zero, pi3, pi4, pi5, desktop, auto (default: pi3)
  --stage <STAGE>        Setup stage: 1 (packages), 2 (static config), 3 (device secrets), all (default: all)
  --live-mode            Live USB mode: skip hotspot & fstab, symlink pergamon.toml to /mnt/pergamon/data/live/pergamon.toml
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
      --wifi-country)
        [[ $# -ge 2 ]] || die "--wifi-country requires a 2-letter country code"
        ARK_WIFI_COUNTRY="$2"
        shift 2
        ;;
      --wifi-country=*)
        ARK_WIFI_COUNTRY="${1#*=}"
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
      --stage)
        [[ $# -ge 2 ]] || die "--stage requires a value"
        STAGE="$2"
        shift 2
        ;;
      --stage=*)
        STAGE="${1#*=}"
        shift
        ;;
      --live-mode)
        LIVE_MODE=1
        shift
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

  MOUNT_POINT="${MOUNT_POINT%/}"
  if [[ -z "${MOUNT_POINT}" ]] || ! [[ "${MOUNT_POINT}" =~ ^/[A-Za-z0-9._/-]+$ ]] || [[ "${MOUNT_POINT}" =~ (^|/)\.\.(/|$) ]]; then
    die "Invalid --mount-point '${MOUNT_POINT}': must be a non-root absolute path matching ^/[A-Za-z0-9._/-]+$ without '..' path segments"
  fi

  if ! [[ "${SERVICE_USER}" =~ ^[a-z_][a-z0-9_-]*$ ]]; then
    die "Invalid --user '${SERVICE_USER}': must match ^[a-z_][a-z0-9_-]*$"
  fi

  if [[ -z "${PERGAMON_BIN}" ]] || [[ "${PERGAMON_BIN}" != /* ]] || [[ "${PERGAMON_BIN}" =~ [[:space:]\'\"[:cntrl:]] ]]; then
    die "Invalid --binary '${PERGAMON_BIN}': must be an absolute path without whitespace, quotes, or control characters"
  fi

  if [[ -z "${PERGAMON_BIND}" ]] || [[ "${PERGAMON_BIND}" =~ [[:space:]\'\"[:cntrl:]] ]]; then
    die "Invalid --bind '${PERGAMON_BIND}': must be non-empty without whitespace, quotes, or control characters"
  fi

  ARK_WIFI_COUNTRY="$(printf '%s' "${ARK_WIFI_COUNTRY}" | tr '[:lower:]' '[:upper:]')"
  if ! [[ "${ARK_WIFI_COUNTRY}" =~ ^[A-Z]{2}$ ]]; then
    die "Invalid --wifi-country '${ARK_WIFI_COUNTRY}': expected 2-letter ISO code (e.g., US, GB, DE)"
  fi

  case "${PERGAMON_PROFILE}" in
    pi-zero|pi3|pi4|pi5|desktop|auto) ;;
    *) die "Invalid --profile '${PERGAMON_PROFILE}': expected pi-zero, pi3, pi4, pi5, desktop, or auto" ;;
  esac

  case "${STAGE}" in
    1|2|3|all) ;;
    *) die "Invalid --stage '${STAGE}': expected 1, 2, 3, or all" ;;
  esac
}

ensure_root() {
  if (( EUID != 0 )); then
    die "This script must be run as root (try: sudo $0 $*)"
  fi
}

install_packages() {
  if ! command -v apt-get >/dev/null 2>&1; then
    return 0
  fi

  local pkgs=()
  if (( ENABLE_KIOSK == 1 )); then
    pkgs+=(cage xinit xserver-xorg curl)
    if apt-cache show chromium >/dev/null 2>&1; then
      pkgs+=(chromium)
    elif apt-cache show chromium-browser >/dev/null 2>&1; then
      pkgs+=(chromium-browser)
    else
      pkgs+=(chromium)
    fi
  fi

  if (( ENABLE_HOTSPOT == 1 )); then
    pkgs+=(hostapd dnsmasq iptables rfkill iw)
  fi

  if (( ${#pkgs[@]} == 0 )); then
    return 0
  fi

  local missing=()
  local pkg
  for pkg in "${pkgs[@]}"; do
    if ! dpkg -s "${pkg}" >/dev/null 2>&1; then
      missing+=("${pkg}")
    fi
  done

  if (( ${#missing[@]} == 0 )); then
    log "All required appliance packages are already installed."
    return 0
  fi

  log "Installing missing packages: ${missing[*]}..."
  DEBIAN_FRONTEND=noninteractive apt-get update -qq || log "Warning: apt-get update failed (offline?); attempting install from local cache."
  if ! DEBIAN_FRONTEND=noninteractive apt-get install -y "${missing[@]}"; then
    # Fallback for older Debian/RPi OS images where chromium is packaged as chromium-browser
    if (( ENABLE_KIOSK == 1 )) && printf '%s\n' "${missing[@]}" | grep -qx 'chromium'; then
      local fallback=()
      for pkg in "${missing[@]}"; do
        if [[ "${pkg}" == "chromium" ]]; then
          fallback+=(chromium-browser)
        else
          fallback+=("${pkg}")
        fi
      done
      log "Retrying package installation with chromium-browser fallback..."
      DEBIAN_FRONTEND=noninteractive apt-get install -y "${fallback[@]}" || die "Failed to install required packages: ${missing[*]}"
    else
      die "Failed to install required packages: ${missing[*]}"
    fi
  fi
}

ensure_system_account() {
  local user="$1"
  local uid="$2"
  local gid="$3"
  local home="$4"
  local desc="$5"

  if id -u "${user}" >/dev/null 2>&1; then
    return 0
  fi

  log "Creating ${desc} '${user}'..."
  if ! getent group "${user}" >/dev/null 2>&1; then
    if ! getent group "${gid}" >/dev/null 2>&1; then
      groupadd --system --gid "${gid}" "${user}"
    else
      groupadd --system "${user}"
    fi
  fi

  if ! getent passwd "${uid}" >/dev/null 2>&1; then
    useradd --system --uid "${uid}" --gid "${user}" --create-home --home-dir "${home}" --shell /usr/sbin/nologin "${user}"
  else
    useradd --system --gid "${user}" --create-home --home-dir "${home}" --shell /usr/sbin/nologin "${user}"
  fi
}

ensure_user() {
  ensure_system_account "${SERVICE_USER}" "${SERVICE_UID}" "${SERVICE_GID}" "/var/lib/pergamon" "system user"

  # Run the kiosk browser under a separate unprivileged user so Chromium never
  # has group read access to /etc/pergamon/pergamon.toml (admin_token) or write
  # access to library.db.
  if (( ENABLE_KIOSK == 1 )); then
    ensure_system_account "${KIOSK_USER}" "${KIOSK_UID}" "${KIOSK_GID}" "/var/lib/pergamon-kiosk" "isolated kiosk user"
    local grp
    for grp in video render input tty; do
      if getent group "${grp}" >/dev/null 2>&1; then
        usermod -aG "${grp}" "${KIOSK_USER}"
      fi
    done
  fi
}

ensure_directories() {
  install -d -m 0755 "${CONFIG_DIR}" "${LIBEXEC_DIR}" "${MOUNT_POINT}"
  install -d -m 0750 -o "${SERVICE_USER}" -g "${SERVICE_USER}" /var/lib/pergamon
  if (( ENABLE_KIOSK == 1 )); then
    install -d -m 0750 -o "${KIOSK_USER}" -g "${KIOSK_USER}" /var/lib/pergamon-kiosk
  fi

  # Never create packs/data/models directly on the microSD rootfs when the USB
  # library drive is not mounted; pergamon.service checks mountpoint before start.
  if mountpoint -q "${MOUNT_POINT}"; then
    install -d -m 0755 -o "${SERVICE_USER}" -g "${SERVICE_USER}" \
      "${MOUNT_POINT}/packs" "${MOUNT_POINT}/data" "${MOUNT_POINT}/models"
  else
    log "Note: ${MOUNT_POINT} is not mounted yet; skipping subdirectory creation to avoid writing to microSD rootfs."
  fi
}

install_assets() {
  log "Installing appliance scripts..."
  [[ -f "${SCRIPT_DIR}/kiosk-launch.sh" ]] || die "Missing ${SCRIPT_DIR}/kiosk-launch.sh"
  install -m 0755 "${SCRIPT_DIR}/kiosk-launch.sh" "${LIBEXEC_DIR}/kiosk-launch.sh"

  if (( LIVE_MODE == 0 )); then
    log "Installing hotspot scripts and configs..."
    [[ -f "${SCRIPT_DIR}/ark-hotspot-fallback.sh" ]] || die "Missing ${SCRIPT_DIR}/ark-hotspot-fallback.sh"
    [[ -f "${SCRIPT_DIR}/hostapd.conf" ]] || die "Missing ${SCRIPT_DIR}/hostapd.conf"
    [[ -f "${SCRIPT_DIR}/dnsmasq-captive.conf" ]] || die "Missing ${SCRIPT_DIR}/dnsmasq-captive.conf"

    install -m 0755 "${SCRIPT_DIR}/ark-hotspot-fallback.sh" "${LIBEXEC_DIR}/ark-hotspot-fallback.sh"
    install -m 0644 "${SCRIPT_DIR}/hostapd.conf" "${CONFIG_DIR}/hostapd.conf"
    install -m 0644 "${SCRIPT_DIR}/dnsmasq-captive.conf" "${CONFIG_DIR}/dnsmasq-captive.conf"
  fi
}

configure_fstab() {
  if (( LIVE_MODE == 1 )); then
    log "Live mode enabled; skipping /etc/fstab configuration."
    return 0
  fi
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

generate_admin_token() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 16
  else
    od -An -tx1 -N16 /dev/urandom | tr -d ' \n'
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
ARK_WIFI_COUNTRY=${ARK_WIFI_COUNTRY}
ARK_HOSTAPD_CONF=${CONFIG_DIR}/hostapd.conf
ARK_DNSMASQ_CONF=${CONFIG_DIR}/dnsmasq-captive.conf
EOF
  chmod 0644 "${CONFIG_DIR}/appliance.env"

  if (( LIVE_MODE == 0 )) && [[ -f "${CONFIG_DIR}/hostapd.conf" ]]; then
    sed -i "s/^country_code=.*/country_code=${ARK_WIFI_COUNTRY}/" "${CONFIG_DIR}/hostapd.conf"
  fi

  if (( LIVE_MODE == 1 )); then
    ln -sfn "${MOUNT_POINT}/data/live/pergamon.toml" "${CONFIG_DIR}/pergamon.toml"
    return 0
  fi

  if [[ ! -f "${CONFIG_DIR}/pergamon.toml" ]]; then
    GENERATED_ADMIN_TOKEN="$(generate_admin_token)"
    # Pre-create with 0640 root:<SERVICE_USER> before writing admin_token so there
    # is never a world-readable creation window.
    install -m 0640 -o root -g "${SERVICE_USER}" /dev/null "${CONFIG_DIR}/pergamon.toml"
    cat > "${CONFIG_DIR}/pergamon.toml" <<EOF
# Pergamon Appliance configuration
# Runtime overrides from /etc/pergamon/appliance.env take precedence.

profile = "${PERGAMON_PROFILE}"

[server]
bind = "${PERGAMON_BIND}"
port = ${PERGAMON_PORT}
# Protects /admin/* endpoints (rescan, model verification, sneakernet sync).
admin_token = "${GENERATED_ADMIN_TOKEN}"

[storage]
packs_dir = "${MOUNT_POINT}/packs"
data_dir = "${MOUNT_POINT}/data"
models_dir = "${MOUNT_POINT}/models"

[keeper]
enabled = false
timeout_secs = 60
EOF
  else
    if ! grep -Eq '^[[:space:]]*admin_token[[:space:]]*=' "${CONFIG_DIR}/pergamon.toml"; then
      GENERATED_ADMIN_TOKEN="$(generate_admin_token)"
      local tmp_cfg
      tmp_cfg="$(mktemp "${CONFIG_DIR}/.pergamon.toml.XXXXXX")"
      chown "root:${SERVICE_USER}" "${tmp_cfg}"
      chmod 0640 "${tmp_cfg}"
      awk -v tok="${GENERATED_ADMIN_TOKEN}" '
        BEGIN { inserted = 0 }
        { print }
        !inserted && /^[[:space:]]*\[server\][[:space:]]*$/ {
          print "admin_token = \"" tok "\""
          inserted = 1
        }
        END {
          if (!inserted) {
            print ""
            print "[server]"
            print "admin_token = \"" tok "\""
          }
        }
      ' "${CONFIG_DIR}/pergamon.toml" > "${tmp_cfg}"
      mv "${tmp_cfg}" "${CONFIG_DIR}/pergamon.toml"
    fi
    chown "root:${SERVICE_USER}" "${CONFIG_DIR}/pergamon.toml"
    chmod 0640 "${CONFIG_DIR}/pergamon.toml"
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

profile_memory_limits() {
  case "${PERGAMON_PROFILE}" in
    pi-zero|pi3|auto)
      MEMORY_HIGH="96M"
      MEMORY_MAX="128M"
      ;;
    pi4)
      MEMORY_HIGH="192M"
      MEMORY_MAX="256M"
      ;;
    pi5|desktop)
      MEMORY_HIGH="384M"
      MEMORY_MAX="512M"
      ;;
  esac
}

write_systemd_units() {
  log "Writing systemd units (pergamon.service, pergamon-kiosk.service, pergamon-ark-hotspot.service)..."

  local mount_unit
  if command -v systemd-escape >/dev/null 2>&1; then
    mount_unit="$(systemd-escape --path --suffix=mount "${MOUNT_POINT}")"
  else
    mount_unit="$(printf '%s' "${MOUNT_POINT#/}" | tr '/' '-').mount"
  fi

  profile_memory_limits

  cat > /etc/systemd/system/pergamon.service <<EOF
[Unit]
Description=Pergamon Offline Survival & Reference Library Server
Documentation=https://github.com/guzhane/pergamon
After=local-fs.target network.target ${mount_unit}
RequiresMountsFor=${MOUNT_POINT}
ConditionPathIsMountPoint=${MOUNT_POINT}

[Service]
Type=simple
User=${SERVICE_USER}
Group=${SERVICE_USER}
EnvironmentFile=-${CONFIG_DIR}/appliance.env
ExecStartPre=+/bin/sh -c 'mountpoint -q "${MOUNT_POINT}" && /usr/bin/install -d -m 0755 -o root -g ${SERVICE_USER} "${MOUNT_POINT}/packs" "${MOUNT_POINT}/models" && /usr/bin/install -d -m 0755 -o ${SERVICE_USER} -g ${SERVICE_USER} "${MOUNT_POINT}/data" && chown -R ${SERVICE_USER}:${SERVICE_USER} "${MOUNT_POINT}/data"'
ExecStart=${PERGAMON_BIN} serve --config ${CONFIG_DIR}/pergamon.toml
Restart=on-failure
RestartSec=3
Nice=10
MemoryHigh=${MEMORY_HIGH}
MemoryMax=${MEMORY_MAX}
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictSUIDSGID=true
LockPersonality=true
ReadOnlyPaths=-${MOUNT_POINT}/packs -${MOUNT_POINT}/models
ReadWritePaths=-${MOUNT_POINT}/data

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
User=${KIOSK_USER}
Group=${KIOSK_USER}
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
CacheDirectory=pergamon-kiosk
CacheDirectoryMode=0700
EnvironmentFile=-${CONFIG_DIR}/appliance.env
Environment=XDG_RUNTIME_DIR=/run/pergamon-kiosk
Environment=PERGAMON_KIOSK_DATA_DIR=/var/cache/pergamon-kiosk/chromium-profile
ExecStart=/bin/sh -c 'if command -v cage >/dev/null 2>&1; then exec cage -s -- ${LIBEXEC_DIR}/kiosk-launch.sh; else exec xinit ${LIBEXEC_DIR}/kiosk-launch.sh -- :0 vt1 -nocursor; fi'
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

  if (( LIVE_MODE == 0 )); then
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
Restart=on-failure
RestartSec=10

[Install]
WantedBy=multi-user.target
EOF

    chmod 0644 \
      /etc/systemd/system/pergamon.service \
      /etc/systemd/system/pergamon-kiosk.service \
      /etc/systemd/system/pergamon-ark-hotspot.service
  else
    chmod 0644 \
      /etc/systemd/system/pergamon.service \
      /etc/systemd/system/pergamon-kiosk.service
  fi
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

  if (( LIVE_MODE == 0 && ENABLE_HOTSPOT == 1 )); then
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
  profile_memory_limits

  if [[ "${STAGE}" == "1" || "${STAGE}" == "all" ]]; then
    install_packages
  fi

  if [[ "${STAGE}" == "2" || "${STAGE}" == "all" ]]; then
    ensure_user
    ensure_directories
    if (( LIVE_MODE == 1 )); then
      ln -sfn "${MOUNT_POINT}/data/live/pergamon.toml" "${CONFIG_DIR}/pergamon.toml"
    fi
    install_assets
    configure_fstab
    write_avahi_service
    write_systemd_units
    enable_services
  fi

  if [[ "${STAGE}" == "3" || "${STAGE}" == "all" ]]; then
    write_config_files
  fi

  log "Pergamon appliance setup complete (stage=${STAGE})."
  log "  Server:      http://pergamon.local:${PERGAMON_PORT}/ (bind=${PERGAMON_BIND}, profile=${PERGAMON_PROFILE}, MemoryMax=${MEMORY_MAX})"
  if (( LIVE_MODE == 1 )); then
    log "  Drive mount: live-mode (handled by pergamon-data-mount.service -> ${MOUNT_POINT})"
  else
    log "  Drive mount: LABEL=${DRIVE_LABEL} -> ${MOUNT_POINT}"
  fi
  log "  Kiosk mode:  $( (( ENABLE_KIOSK == 1 )) && echo enabled || echo disabled )"
  log "  Ark Hotspot: $( (( LIVE_MODE == 0 && ENABLE_HOTSPOT == 1 )) && echo "enabled (country=${ARK_WIFI_COUNTRY})" || echo disabled )"
  if (( LIVE_MODE == 1 )); then
    log "  Config:      ${CONFIG_DIR}/pergamon.toml -> ${MOUNT_POINT}/data/live/pergamon.toml"
  elif [[ "${STAGE}" == "3" || "${STAGE}" == "all" ]]; then
    if [[ -n "${GENERATED_ADMIN_TOKEN}" ]]; then
      log "  Admin token: ${GENERATED_ADMIN_TOKEN} (saved to ${CONFIG_DIR}/pergamon.toml, mode 0640 root:${SERVICE_USER})"
    else
      log "  Admin token: preserved in existing ${CONFIG_DIR}/pergamon.toml (inspect with: sudo grep admin_token ${CONFIG_DIR}/pergamon.toml)"
    fi
  fi
  if [[ ! -x "${PERGAMON_BIN}" ]]; then
    log "  Note: install the compiled binary to ${PERGAMON_BIN} before starting pergamon.service."
  fi
}

main "$@"
