#!/usr/bin/env bash
# Pergamon Off-Grid "Ark Hotspot" Fallback
#
# Waits up to 30 seconds after boot for any active Ethernet or known Wi-Fi IPv4
# route. If a router/LAN is found, exits cleanly with zero interference.
# If no network is found after 30 seconds, configures wlan0 at 10.42.0.1/24 and
# launches hostapd ("PERGAMON-LIBRARY" open AP) + dnsmasq captive portal so
# nearby phones and laptops open Pergamon immediately with zero router.

set -euo pipefail

ARK_WAIT_SECS="${ARK_WAIT_SECS:-30}"
ARK_WLAN_IFACE="${ARK_WLAN_IFACE:-wlan0}"
ARK_AP_IP="${ARK_AP_IP:-10.42.0.1}"
ARK_AP_CIDR="${ARK_AP_CIDR:-10.42.0.1/24}"
ARK_HOSTAPD_CONF="${ARK_HOSTAPD_CONF:-/etc/pergamon/hostapd.conf}"
ARK_DNSMASQ_CONF="${ARK_DNSMASQ_CONF:-/etc/pergamon/dnsmasq-captive.conf}"
PERGAMON_PORT="${PERGAMON_PORT:-8080}"

DNSMASQ_PID=""
HOSTAPD_PID=""
IPTABLES_REDIRECT_ADDED=0
NM_UNMANAGED_SET=0
SHUTTING_DOWN=0

log() {
  printf '[pergamon-ark-hotspot] %s\n' "$*" >&2
}

has_active_network() {
  # 1. Any IPv4 default route (Ethernet or known Wi-Fi) not pointing at our AP IP.
  if ip -4 route show default 2>/dev/null | grep -Fqv "${ARK_AP_IP}"; then
    return 0
  fi

  # 2. Any LOWER_UP LAN/Wi-Fi/USB/bridge/bond interface with a global IPv4
  #    address that is neither link-local (169.254.0.0/16) nor our AP IP.
  local line iface addr
  while read -r line; do
    iface="$(awk '{print $2}' <<<"${line}")"
    addr="$(awk '{print $4}' <<<"${line}" | cut -d/ -f1)"
    case "${iface}" in
      eth*|en*|wl*|usb*|br*|bond*)
        if [[ -n "${addr}" && "${addr}" != "${ARK_AP_IP}" && "${addr}" != 169.254.* ]]; then
          if ip link show dev "${iface}" 2>/dev/null | grep -Eq '<[^>]*LOWER_UP[^>]*>'; then
            return 0
          fi
        fi
        ;;
    esac
  done < <(ip -o -4 addr show scope global 2>/dev/null || true)

  return 1
}

wait_for_lan_or_timeout() {
  local elapsed=0
  log "Checking for active Ethernet or Wi-Fi IPv4 route (waiting up to ${ARK_WAIT_SECS}s)..."
  while (( elapsed < ARK_WAIT_SECS )); do
    if has_active_network; then
      log "Active LAN/router network detected after ${elapsed}s; skipping Ark Hotspot (zero interference)."
      return 0
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done

  # Final check right at the timeout boundary.
  if has_active_network; then
    log "Active LAN/router network detected at ${ARK_WAIT_SECS}s; skipping Ark Hotspot."
    return 0
  fi

  return 1
}

on_signal() {
  SHUTTING_DOWN=1
  exit 0
}

cleanup() {
  local exit_code=$?
  trap - EXIT INT TERM

  if [[ -n "${HOSTAPD_PID}" ]] && kill -0 "${HOSTAPD_PID}" 2>/dev/null; then
    log "Stopping hostapd (PID ${HOSTAPD_PID})..."
    kill "${HOSTAPD_PID}" 2>/dev/null || true
    wait "${HOSTAPD_PID}" 2>/dev/null || true
  fi

  if [[ -n "${DNSMASQ_PID}" ]] && kill -0 "${DNSMASQ_PID}" 2>/dev/null; then
    log "Stopping dnsmasq (PID ${DNSMASQ_PID})..."
    kill "${DNSMASQ_PID}" 2>/dev/null || true
    wait "${DNSMASQ_PID}" 2>/dev/null || true
  fi

  if (( IPTABLES_REDIRECT_ADDED == 1 )) && command -v iptables >/dev/null 2>&1; then
    iptables -t nat -D PREROUTING -i "${ARK_WLAN_IFACE}" -p tcp --dport 80 \
      -j REDIRECT --to-port "${PERGAMON_PORT}" 2>/dev/null || true
  fi

  ip addr del "${ARK_AP_CIDR}" dev "${ARK_WLAN_IFACE}" 2>/dev/null || true

  if (( NM_UNMANAGED_SET == 1 )) && command -v nmcli >/dev/null 2>&1; then
    nmcli device set "${ARK_WLAN_IFACE}" managed yes 2>/dev/null || true
  fi

  if (( SHUTTING_DOWN == 1 )); then
    exit 0
  fi
  exit "${exit_code}"
}

release_wlan_clients() {
  if command -v rfkill >/dev/null 2>&1; then
    rfkill unblock wifi 2>/dev/null || true
  fi

  # Prevent NetworkManager or wpa_supplicant from fighting hostapd for wlan0.
  if command -v nmcli >/dev/null 2>&1 && systemctl is-active --quiet NetworkManager 2>/dev/null; then
    if nmcli device set "${ARK_WLAN_IFACE}" managed no 2>/dev/null; then
      NM_UNMANAGED_SET=1
    fi
  fi

  if command -v wpa_cli >/dev/null 2>&1; then
    wpa_cli -i "${ARK_WLAN_IFACE}" terminate 2>/dev/null || true
  fi
}

setup_port_80_redirect() {
  if [[ "${PERGAMON_PORT}" == "80" ]]; then
    return 0
  fi
  if ! command -v iptables >/dev/null 2>&1; then
    log "Note: iptables not installed; captive portal clients should open http://${ARK_AP_IP}:${PERGAMON_PORT}/"
    return 0
  fi

  # Redirect HTTP port 80 on wlan0 to Pergamon so captive portal probes & bare
  # http://10.42.0.1/ URLs open Pergamon immediately.
  if ! iptables -t nat -C PREROUTING -i "${ARK_WLAN_IFACE}" -p tcp --dport 80 \
    -j REDIRECT --to-port "${PERGAMON_PORT}" 2>/dev/null; then
    iptables -t nat -A PREROUTING -i "${ARK_WLAN_IFACE}" -p tcp --dport 80 \
      -j REDIRECT --to-port "${PERGAMON_PORT}"
  fi
  IPTABLES_REDIRECT_ADDED=1
}

main() {
  if (( EUID != 0 )); then
    log "Error: must be run as root."
    exit 1
  fi

  if wait_for_lan_or_timeout; then
    exit 0
  fi

  log "No active IPv4 network found after ${ARK_WAIT_SECS}s. Starting off-grid Ark Hotspot on ${ARK_WLAN_IFACE}..."

  if ! ip link show dev "${ARK_WLAN_IFACE}" >/dev/null 2>&1; then
    log "Error: wireless interface ${ARK_WLAN_IFACE} not found."
    exit 1
  fi

  if [[ ! -f "${ARK_HOSTAPD_CONF}" ]]; then
    log "Error: hostapd config not found at ${ARK_HOSTAPD_CONF}."
    exit 1
  fi

  if [[ ! -f "${ARK_DNSMASQ_CONF}" ]]; then
    log "Error: dnsmasq config not found at ${ARK_DNSMASQ_CONF}."
    exit 1
  fi

  command -v hostapd >/dev/null 2>&1 || { log "Error: hostapd is not installed."; exit 1; }
  command -v dnsmasq >/dev/null 2>&1 || { log "Error: dnsmasq is not installed."; exit 1; }

  trap cleanup EXIT
  trap on_signal INT TERM

  release_wlan_clients

  ip link set dev "${ARK_WLAN_IFACE}" down 2>/dev/null || true
  ip addr flush dev "${ARK_WLAN_IFACE}" 2>/dev/null || true
  ip addr add "${ARK_AP_CIDR}" dev "${ARK_WLAN_IFACE}"
  ip link set dev "${ARK_WLAN_IFACE}" up

  setup_port_80_redirect

  log "Starting dnsmasq captive portal (${ARK_DNSMASQ_CONF})..."
  dnsmasq --no-daemon --conf-file="${ARK_DNSMASQ_CONF}" &
  DNSMASQ_PID=$!

  log "Starting hostapd AP PERGAMON-LIBRARY (${ARK_HOSTAPD_CONF})..."
  hostapd "${ARK_HOSTAPD_CONF}" &
  HOSTAPD_PID=$!

  log "Ark Hotspot active: SSID=PERGAMON-LIBRARY IP=${ARK_AP_IP} -> Pergamon port ${PERGAMON_PORT}"

  # Wait until either daemon exits; trap will cleanly tear down the other.
  local rc=0
  wait -n "${HOSTAPD_PID}" "${DNSMASQ_PID}" || rc=$?
  if (( SHUTTING_DOWN == 0 )); then
    log "A hotspot daemon exited unexpectedly (status ${rc}); shutting down Ark Hotspot."
    exit "${rc:-1}"
  fi
}

main "$@"
