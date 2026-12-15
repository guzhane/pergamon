#!/usr/bin/env bash
# Pergamon Live USB — Mode C Host Launcher
# Runs the bundled static pergamon binary on any Linux host without installation.

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
STICK_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"

detect_arch() {
  local raw_arch="${PERGAMON_ARCH_OVERRIDE:-$(uname -m)}"
  case "${raw_arch}" in
    x86_64|amd64)
      printf 'x86_64-unknown-linux-musl\n'
      ;;
    aarch64|arm64)
      printf 'aarch64-unknown-linux-musl\n'
      ;;
    armv7l|armhf)
      printf 'armv7-unknown-linux-musleabihf\n'
      ;;
    *)
      printf 'ERROR: Unsupported host architecture: %s\n' "${raw_arch}" >&2
      printf 'Supported architectures: x86_64, aarch64/arm64, armv7l/armhf\n' >&2
      exit 1
      ;;
  esac
}

select_data_dir() {
  local stick_data="${STICK_ROOT}/data"
  if [[ ! -d "${stick_data}" ]]; then
    mkdir -p "${stick_data}" 2>/dev/null || true
  fi

  if [[ -d "${stick_data}" && -w "${stick_data}" ]]; then
    printf 'Using stick data directory: %s\n' "${stick_data}" >&2
    printf '%s\n' "${stick_data}"
    return 0
  fi

  local fallback_data="${XDG_DATA_HOME:-${HOME}/.local/share}/pergamon"
  mkdir -p "${fallback_data}"
  printf 'Stick data directory (%s) is not writable; falling back to: %s\n' "${stick_data}" "${fallback_data}" >&2
  printf '%s\n' "${fallback_data}"
}

main() {
  local target
  target="$(detect_arch)"

  local data_dir
  data_dir="$(select_data_dir)"

  local bin_path="${STICK_ROOT}/bin/${target}/pergamon"
  local packs_dir="${STICK_ROOT}/packs"

  local -a cmd=(
    "${bin_path}"
    serve
    --profile auto
    --packs "${packs_dir}"
    --data "${data_dir}"
    "$@"
  )

  if [[ "${PERGAMON_RUN_DRY_RUN:-0}" == "1" ]]; then
    printf 'DRY-RUN:'
    printf ' %q' "${cmd[@]}"
    printf '\n'
    exit 0
  fi

  if [[ ! -x "${bin_path}" ]]; then
    printf 'ERROR: Pergamon binary not found or not executable: %s\n' "${bin_path}" >&2
    exit 1
  fi

  exec "${cmd[@]}"
}

main "$@"
