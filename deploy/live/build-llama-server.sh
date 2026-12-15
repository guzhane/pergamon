#!/usr/bin/env bash
# Reproducible portable CPU-only llama-server builder for Pergamon Live USB.
#
# Disables AVX2, AVX-512, FMA, F16C, and native tuning so the binary runs
# safely on older x86_64 / aarch64 CPUs without illegal-instruction crashes.

set -euo pipefail

TARGET="x86_64-unknown-linux-musl"
LLAMA_TAG="b5200"
SOURCE_DIR=""
OUTPUT_PATH=""
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: build-llama-server.sh [OPTIONS]

Options:
  --target <TRIPLE>     Target triple: x86_64-unknown-linux-musl or aarch64-unknown-linux-musl
                        (default: x86_64-unknown-linux-musl)
  --llama-tag <TAG>     Pinned llama.cpp release tag (default: b5200)
  --source-dir <DIR>    Existing llama.cpp source checkout (skips git clone)
  --output <PATH>       Output binary path (default: ./llama-server-<TARGET>)
  --dry-run             Print the CMake configure/build plan without executing
  -h, --help            Show this help message
EOF
}

log() {
  printf '[pergamon-llama-build] %s\n' "$*"
}

die() {
  printf '[pergamon-llama-build] ERROR: %s\n' "$*" >&2
  exit 1
}

parse_args() {
  while (( $# > 0 )); do
    case "$1" in
      --target)
        [[ $# -ge 2 ]] || die "--target requires a value"
        TARGET="$2"
        shift 2
        ;;
      --target=*)
        TARGET="${1#*=}"
        shift
        ;;
      --llama-tag)
        [[ $# -ge 2 ]] || die "--llama-tag requires a value"
        LLAMA_TAG="$2"
        shift 2
        ;;
      --llama-tag=*)
        LLAMA_TAG="${1#*=}"
        shift
        ;;
      --source-dir)
        [[ $# -ge 2 ]] || die "--source-dir requires a value"
        SOURCE_DIR="$2"
        shift 2
        ;;
      --source-dir=*)
        SOURCE_DIR="${1#*=}"
        shift
        ;;
      --output)
        [[ $# -ge 2 ]] || die "--output requires a value"
        OUTPUT_PATH="$2"
        shift 2
        ;;
      --output=*)
        OUTPUT_PATH="${1#*=}"
        shift
        ;;
      --dry-run)
        DRY_RUN=1
        shift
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

  case "${TARGET}" in
    x86_64-unknown-linux-musl|aarch64-unknown-linux-musl) ;;
    *) die "Unsupported --target '${TARGET}': expected x86_64-unknown-linux-musl or aarch64-unknown-linux-musl" ;;
  esac

  if [[ -z "${OUTPUT_PATH}" ]]; then
    OUTPUT_PATH="${PWD}/llama-server-${TARGET}"
  fi
}

cmake_flags() {
  printf '%s\n' \
    "-DCMAKE_BUILD_TYPE=Release" \
    "-DGGML_NATIVE=OFF" \
    "-DGGML_AVX2=OFF" \
    "-DGGML_AVX512=OFF" \
    "-DGGML_FMA=OFF" \
    "-DGGML_F16C=OFF" \
    "-DBUILD_SHARED_LIBS=OFF" \
    "-DLLAMA_CURL=OFF"
}

print_plan() {
  local -a flags
  mapfile -t flags < <(cmake_flags)
  cat <<EOF
Pergamon Portable llama-server Build Plan (dry-run)
  Target:      ${TARGET}
  llama.cpp:   ${LLAMA_TAG}
  Source dir:  ${SOURCE_DIR:-<clone https://github.com/ggml-org/llama.cpp.git @ ${LLAMA_TAG}>}
  Output:      ${OUTPUT_PATH}
  CMake flags: ${flags[*]}
EOF
}

build_llama_server() {
  local cmd
  for cmd in cmake ninja; do
    command -v "${cmd}" >/dev/null 2>&1 || die "Required build tool not found: ${cmd}"
  done

  local workdir
  workdir="$(mktemp -d /tmp/pergamon-llama-build.XXXXXX)"
  trap 'rm -rf "${workdir}"' EXIT

  local src="${SOURCE_DIR}"
  if [[ -z "${src}" ]]; then
    command -v git >/dev/null 2>&1 || die "git is required when --source-dir is not provided"
    src="${workdir}/llama.cpp"
    git clone --depth 1 --branch "${LLAMA_TAG}" https://github.com/ggml-org/llama.cpp.git "${src}"
  fi

  local -a flags
  mapfile -t flags < <(cmake_flags)

  if [[ "${TARGET}" == "aarch64-unknown-linux-musl" ]]; then
    flags+=("-DCMAKE_C_COMPILER=aarch64-linux-musl-gcc" "-DCMAKE_CXX_COMPILER=aarch64-linux-musl-g++")
  elif command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
    flags+=("-DCMAKE_C_COMPILER=x86_64-linux-musl-gcc" "-DCMAKE_CXX_COMPILER=x86_64-linux-musl-g++")
  fi

  local build_dir="${workdir}/build"
  cmake -S "${src}" -B "${build_dir}" -G Ninja "${flags[@]}"
  cmake --build "${build_dir}" --target llama-server

  local built_bin="${build_dir}/bin/llama-server"
  [[ -f "${built_bin}" ]] || die "Expected binary not found at ${built_bin}"

  mkdir -p "$(dirname -- "${OUTPUT_PATH}")"
  install -m 0755 "${built_bin}" "${OUTPUT_PATH}"
  log "Built portable llama-server: ${OUTPUT_PATH}"
}

main() {
  parse_args "$@"
  if (( DRY_RUN == 1 )); then
    print_plan
    exit 0
  fi
  build_llama_server
}

main "$@"
