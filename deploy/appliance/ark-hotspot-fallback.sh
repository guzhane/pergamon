#!/usr/bin/env bash
# Pergamon Off-Grid "Ark Hotspot" Fallback
#
# Waits up to 30 seconds after boot for any active Ethernet or known Wi-Fi IPv4
# route (ignoring virtual/container/VPN interfaces). If a router/LAN is found,
# exits cleanly with zero interference.
# If no network is found after 30 seconds, configures wlan0 at 10.42.0.1/24 and
# launches hostapd ("PERGAMON-LIBRARY" open AP) + dnsmasq captive portal so
# nearby phones and laptops open Pergamon immediately with zero router.
#
# While active, supervises hostapd/dnsmasq every 10s and every 5 minutes checks
# whether upstream Ethernet returned (or, when zero clients are associated,
# briefly hands wlan0 back to NetworkManager for 20s to recover from power
# outages where the Pi booted faster than the home router).

set -euo pipefail

ARK_WAIT_SECS="${ARK_WAIT_SECS:-30}"
ARK_WLAN_IFACE="${ARK_WLAN_IFACE:-wlan0}"
ARK_AP_IP="${ARK_AP_IP:-10.42.0.1}"
ARK_AP_CIDR="${ARK_AP_CIDR:-10.42.0.1/24}"
ARK_HOSTAPD_CONF="${ARK_HOSTAPD_CONF:-/etc/pergamon/hostapd.conf}"
ARK_DNSMASQ_CONF="${ARK_DNSMASQ_CONF:-/etc/pergamon/dnsmasq-captive.conf}"
ARK_SUPERVISE_INTERVAL="${ARK_SUPERVISE_INTERVAL:-10}"
ARK_RECOVERY_INTERVAL="${ARK_RECOVERY_INTERVAL:-300}"
ARK_NM_PROBE_SECS="${ARK_NM_PROBE_SECS:-20}"
PERGAMON_PORT="${PERGAMON_PORT:-8080}"

DNSMASQ_PID=""
HOSTAPD_PID=""
IPTABLES_REDIRECT_ADDED=0
NM_UNMANAGED_SET=0
AP_ACTIVE=0
SHUTTING_DOWN=0

log() {
  printf '[pergamon-ark-hotspot] %s\n' "$*" >&2
}

is_ignored_iface() {
  local iface="$1"
  case "${iface}" in
    lo|docker*|br-*|veth*|virbr*|tailscale*|wg*|tun*|tap*)
      return 0
      ;;
  esac
  # While the Ark Hotspot AP is active, wlan0 is our own AP interface, not an upstream LAN.
  if (( AP_ACTIVE == 1 )) && [[ "${iface}" == "${ARK_WLAN_IFACE}" ]]; then
    return 0
  fi
  return 1
}

has_active_network() {
  # 1. Any IPv4 default route on a non-virtual/non-AP interface not pointing at our AP IP.
  local line dev iface addr
  while read -r line; do
    [[ -n "${line}" ]] || continue
    if grep -Fq "${ARK_AP_IP}" <<<"${line}"; then
      continue
    fi
    dev="$(awk '{for (i=1; i<=NF; i++) if ($i == "dev") {print $(i+1); exit}}' <<<"${line}")"
    if [[ -n "${dev}" ]] && is_ignored_iface "${dev}"; then
      continue
    fi
    return 0
  done < <(ip -4 route show default 2>/dev/null || true)

  # 2. Any LOWER_UP physical LAN/Wi-Fi/USB/bond interface with a global IPv4
  #    address that is neither link-local (169.254.0.0/16) nor our AP IP.
  while read -r line; do
    [[ -n "${line}" ]] || continue
    iface="$(awk '{print $2}' <<<"${line}")"
    addr="$(awk '{print $4}' <<<"${line}" | cut -d/ -f1)"
    if is_ignored_iface "${iface}"; then
      continue
    fi
    case "${iface}" in
      eth*|en*|wl*|usb*|bond*)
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

stop_ap() {
  if [[ -n "${HOSTAPD_PID}" ]] && kill -0 "${HOSTAPD_PID}" 2>/dev/null; then
    log "Stopping hostapd (PID ${HOSTAPD_PID})..."
    kill "${HOSTAPD_PID}" 2>/dev/null || true
    wait "${HOSTAPD_PID}" 2>/dev/null || true
  fi
  HOSTAPD_PID=""

  if [[ -n "${DNSMASQ_PID}" ]] && kill -0 "${DNSMASQ_PID}" 2>/dev/null; then
    log "Stopping dnsmasq (PID ${DNSMASQ_PID})..."
    kill "${DNSMASQ_PID}" 2>/dev/null || true
    wait "${DNSMASQ_PID}" 2>/dev/null || true
  fi
  DNSMASQ_PID=""

  if (( IPTABLES_REDIRECT_ADDED == 1 )) && command -v iptables >/dev/null 2>&1; then
    iptables -t nat -D PREROUTING -i "${ARK_WLAN_IFACE}" -p tcp --dport 80 \
      -j REDIRECT --to-port "${PERGAMON_PORT}" 2>/dev/null || true
    IPTABLES_REDIRECT_ADDED=0
  fi

  ip addr del "${ARK_AP_CIDR}" dev "${ARK_WLAN_IFACE}" 2>/dev/null || true
  rm -f /run/pergamon-ark-dnsmasq.pid 2>/dev/null || true
  AP_ACTIVE=0
}

cleanup() {
  local exit_code=$?
  trap - EXIT INT TERM

  stop_ap

  if (( NM_UNMANAGED_SET == 1 )) && command -v nmcli >/dev/null 2>&1; then
    nmcli device set "${ARK_WLAN_IFACE}" managed yes 2>/dev/null || true
    nmcli device set "${ARK_WLAN_IFACE}" autoconnect yes 2>/dev/null || true
    NM_UNMANAGED_SET=0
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

  # On Debian Bookworm / Raspberry Pi OS, NetworkManager owns wpa_supplicant globally.
  # Never run `wpa_cli terminate` (which kills NM's shared wpa_supplicant daemon);
  # instead disconnect and unmanage only the target Wi-Fi interface via nmcli.
  if command -v nmcli >/dev/null 2>&1 && systemctl is-active --quiet NetworkManager 2>/dev/null; then
    nmcli device disconnect "${ARK_WLAN_IFACE}" 2>/dev/null || true
    if nmcli device set "${ARK_WLAN_IFACE}" managed no 2>/dev/null; then
      NM_UNMANAGED_SET=1
    fi
  else
    # Fallback on non-NetworkManager hosts: bounce only the target interface.
    ip link set dev "${ARK_WLAN_IFACE}" down 2>/dev/null || true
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

start_ap() {
  release_wlan_clients

  ip link set dev "${ARK_WLAN_IFACE}" down 2>/dev/null || true
  ip addr flush dev "${ARK_WLAN_IFACE}" 2>/dev/null || true

  # Start hostapd first: hostapd toggles the interface DOWN -> AP mode -> UP,
  # which races dnsmasq (bind-interfaces) if dnsmasq binds before AP mode settles.
  log "Starting hostapd AP PERGAMON-LIBRARY (${ARK_HOSTAPD_CONF})..."
  hostapd "${ARK_HOSTAPD_CONF}" &
  HOSTAPD_PID=$!
  sleep 1
  if ! kill -0 "${HOSTAPD_PID}" 2>/dev/null; then
    log "Error: hostapd failed to start on ${ARK_WLAN_IFACE}."
    exit 1
  fi

  ip addr replace "${ARK_AP_CIDR}" dev "${ARK_WLAN_IFACE}"
  ip link set dev "${ARK_WLAN_IFACE}" up

  setup_port_80_redirect

  rm -f /run/pergamon-ark-dnsmasq.pid 2>/dev/null || true
  log "Starting dnsmasq captive portal (${ARK_DNSMASQ_CONF})..."
  dnsmasq --no-daemon --conf-file="${ARK_DNSMASQ_CONF}" &
  DNSMASQ_PID=$!
  sleep 1
  if ! kill -0 "${DNSMASQ_PID}" 2>/dev/null; then
    log "Error: dnsmasq failed to start on ${ARK_WLAN_IFACE}."
    exit 1
  fi

  AP_ACTIVE=1
  log "Ark Hotspot active: SSID=PERGAMON-LIBRARY IP=${ARK_AP_IP} -> Pergamon port ${PERGAMON_PORT}"
}

has_associated_stations() {
  if command -v iw >/dev/null 2>&1; then
    if iw dev "${ARK_WLAN_IFACE}" station dump 2>/dev/null | grep -q '^Station '; then
      return 0
    fi
    return 1
  fi
  if command -v hostapd_cli >/dev/null 2>&1; then
    if hostapd_cli -i "${ARK_WLAN_IFACE}" list_sta 2>/dev/null | grep -Eq '([0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}'; then
      return 0
    fi
    return 1
  fi
  # If neither iw nor hostapd_cli is installed, assume clients may be present
  # so we do not disrupt an active hotspot blindly.
  return 0
}

probe_upstream_wifi_recovery() {
  log "Zero Wi-Fi clients associated; temporarily handing ${ARK_WLAN_IFACE} to NetworkManager for ${ARK_NM_PROBE_SECS}s to check for upstream router recovery..."
  stop_ap

  local elapsed=0
  if command -v nmcli >/dev/null 2>&1; then
    nmcli device set "${ARK_WLAN_IFACE}" managed yes 2>/dev/null || true
    nmcli device set "${ARK_WLAN_IFACE}" autoconnect yes 2>/dev/null || true
    NM_UNMANAGED_SET=0

    # Wait up to 3s for NetworkManager to transition wlan0 out of unmanaged/unavailable.
    local nm_wait=0
    local nm_state=""
    while (( nm_wait < 3 && elapsed < ARK_NM_PROBE_SECS && SHUTTING_DOWN == 0 )); do
      nm_state="$(nmcli -t -f GENERAL.STATE device show "${ARK_WLAN_IFACE}" 2>/dev/null || true)"
      if [[ -n "${nm_state}" ]] && ! grep -Eq '(^|:)(10 \(unmanaged\)|20 \(unavailable\))' <<<"${nm_state}"; then
        break
      fi
      sleep 1
      nm_wait=$((nm_wait + 1))
      elapsed=$((elapsed + 1))
    done

    if (( SHUTTING_DOWN == 0 )); then
      nmcli device wifi rescan ifname "${ARK_WLAN_IFACE}" 2>/dev/null || true
      nmcli --wait 0 device connect "${ARK_WLAN_IFACE}" 2>/dev/null || true
    fi
  fi

  while (( elapsed < ARK_NM_PROBE_SECS && SHUTTING_DOWN == 0 )); do
    if has_active_network; then
      return 0
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done

  if (( SHUTTING_DOWN == 0 )) && has_active_network; then
    return 0
  fi

  return 1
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

  start_ap

  # Supervision loop: monitor child daemons every ARK_SUPERVISE_INTERVAL (10s)
  # and periodically check for upstream Ethernet/Wi-Fi recovery every ARK_RECOVERY_INTERVAL (300s).
  local since_recovery_check=0
  while (( SHUTTING_DOWN == 0 )); do
    sleep "${ARK_SUPERVISE_INTERVAL}" &
    wait $! 2>/dev/null || true

    if (( SHUTTING_DOWN == 1 )); then
      break
    fi

    if [[ -z "${HOSTAPD_PID}" ]] || ! kill -0 "${HOSTAPD_PID}" 2>/dev/null; then
      log "hostapd exited unexpectedly; shutting down Ark Hotspot."
      exit 1
    fi

    if [[ -z "${DNSMASQ_PID}" ]] || ! kill -0 "${DNSMASQ_PID}" 2>/dev/null; then
      log "dnsmasq exited unexpectedly; shutting down Ark Hotspot."
      exit 1
    fi

    since_recovery_check=$((since_recovery_check + ARK_SUPERVISE_INTERVAL))
    if (( since_recovery_check >= ARK_RECOVERY_INTERVAL )); then
      since_recovery_check=0

      # 1. Check if Ethernet (e.g., eth0/end0) came back up while AP was running.
      if has_active_network; then
        log "Upstream LAN/Ethernet recovered; tearing down Ark Hotspot."
        SHUTTING_DOWN=1
        exit 0
      fi

      # 2. If no Wi-Fi clients are connected and NetworkManager is active,
      #    briefly probe whether a known upstream Wi-Fi router recovered.
      if ! has_associated_stations && command -v nmcli >/dev/null 2>&1 && systemctl is-active --quiet NetworkManager 2>/dev/null; then
        if probe_upstream_wifi_recovery; then
          log "Upstream Wi-Fi router recovered via NetworkManager; tearing down Ark Hotspot."
          SHUTTING_DOWN=1
          exit 0
        fi
        if (( SHUTTING_DOWN == 0 )); then
          log "No upstream router detected after ${ARK_NM_PROBE_SECS}s; resuming Ark Hotspot on ${ARK_WLAN_IFACE}."
          start_ap
        fi
      fi
    fi
  done
}

main "$@"
