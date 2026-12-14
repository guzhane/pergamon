#!/usr/bin/env bash
# Pergamon Full-Stronghold Multi-Part Corpus Downloader & Builder
#
# Designed to run in sequential parts on a desktop machine so temporary raw
# dumps never pile up on disk: each pack is downloaded, processed, built into
# `.perg`, BLAKE3-verified via `pergamon verify`, and its raw staging files are
# deleted immediately before moving on to the next pack.
#
# Turnkey 256 GB thumb-drive build (customized by country & language):
#   ./scripts/download_corpus.sh --preset 256gb --country TR --lang en --dest /mnt/pergamon
#
# Two-machine workflow (download on laptop -> ingest offline on desktop/server):
#   Laptop : ./scripts/download_corpus.sh --download-only --part 1-4 --cache /mnt/usb/pergamon-raw
#   Desktop: ./scripts/download_corpus.sh --process-only  --part 1-4 --cache ~/pergamon-raw --dest ~/pergamon-library
#
# Quick single-machine usage:
#   ./scripts/download_corpus.sh --list
#   ./scripts/download_corpus.sh --part 1 --dest ~/pergamon-library
#   ...
#   ./scripts/download_corpus.sh --part 9 --dest ~/pergamon-library
#   ./scripts/download_corpus.sh --status --dest ~/pergamon-library

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
PIPELINE_PY="${SCRIPT_DIR}/corpus_pipeline.py"

if ! command -v python3 >/dev/null 2>&1; then
    echo "ERROR: python3 is required." >&2
    exit 1
fi

# Fast path for --list / --help / --status / --download-only without compiling Rust
NEEDS_BUILD=1
IS_DRY_RUN=0
IS_DOWNLOAD_ONLY=0
IS_PROCESS_ONLY=0
HAS_CUSTOM_BIN=0
for arg in "$@"; do
    case "$arg" in
        --list|--status|-h|--help)
            NEEDS_BUILD=0
            ;;
        --download-only)
            IS_DOWNLOAD_ONLY=1
            NEEDS_BUILD=0
            ;;
        --process-only)
            IS_PROCESS_ONLY=1
            ;;
        --dry-run)
            IS_DRY_RUN=1
            ;;
        --pergamon-bin|--pergamon-bin=*)
            HAS_CUSTOM_BIN=1
            ;;
    esac
done
if [[ $# -eq 0 ]]; then
    NEEDS_BUILD=0
fi

check_download_tools() {
    if ! command -v curl >/dev/null 2>&1; then
        echo "ERROR: 'curl' is required for --download-only." >&2
        echo "  Arch / Omarchy : sudo pacman -S curl" >&2
        echo "  Debian / Ubuntu: sudo apt install curl" >&2
        exit 1
    fi
    if ! command -v rsync >/dev/null 2>&1; then
        echo "NOTE: 'rsync' is not installed; Part 4 IETF RFCs will fall back to downloading core protocol RFCs over HTTPS." >&2
    fi
}

check_preflight_tools() {
    local missing=()
    local required_cmds=(bzip2 xz unzip tar)
    if [[ "${IS_PROCESS_ONLY}" -eq 0 ]]; then
        required_cmds=(curl bzip2 xz unzip tar)
    fi
    for cmd in "${required_cmds[@]}"; do
        if ! command -v "$cmd" >/dev/null 2>&1; then
            missing+=("$cmd")
        fi
    done

    if ! command -v 7z >/dev/null 2>&1 \
        && ! command -v 7zz >/dev/null 2>&1 \
        && ! command -v 7za >/dev/null 2>&1 \
        && ! command -v bsdtar >/dev/null 2>&1; then
        missing+=("bsdtar (libarchive) or 7z (p7zip)")
    fi

    if [[ ${#missing[@]} -gt 0 ]]; then
        echo "ERROR: Missing required system utilities: ${missing[*]}" >&2
        echo "  Arch / Omarchy : sudo pacman -S curl bzip2 xz unzip tar zstd libarchive poppler ffmpeg imagemagick rsync groff" >&2
        echo "  Debian / Ubuntu: sudo apt install curl bzip2 xz-utils unzip tar zstd libarchive-tools poppler-utils ffmpeg imagemagick rsync groff" >&2
        exit 1
    fi

    if ! command -v pdftotext >/dev/null 2>&1; then
        echo "WARNING: 'pdftotext' (poppler) is not installed. Installing poppler is strongly" >&2
        echo "         recommended so compressed PDFs (OpenStax, CD3WD, Survivor Library) extract" >&2
        echo "         in milliseconds instead of falling back to slow page-by-page OCR." >&2
    fi

    if ! command -v ffmpeg >/dev/null 2>&1; then
        echo "WARNING: 'ffmpeg' is not installed; instructional videos in Parts 5 & 9 will be" >&2
        echo "         packed as-is instead of being transcoded to compact 480p H.264/AV1 + 32kbps audio." >&2
    fi

    if ! command -v zstd >/dev/null 2>&1; then
        echo "WARNING: 'zstd' CLI is not installed; video ZIM extraction in Parts 5 & 9 needs 'zstd' for compressed JSON metadata clusters." >&2
    fi
}

PERGAMON_BIN_PATH="${PERGAMON_BIN:-${REPO_ROOT}/target/release/pergamon}"

if [[ "${IS_DOWNLOAD_ONLY}" -eq 1 && "${IS_PROCESS_ONLY}" -eq 0 ]]; then
    if [[ "${IS_DRY_RUN}" -eq 0 ]]; then
        check_download_tools
    fi
elif [[ "${NEEDS_BUILD}" -eq 1 ]]; then
    check_preflight_tools

    if [[ "${IS_DRY_RUN}" -eq 0 && "${HAS_CUSTOM_BIN}" -eq 0 ]]; then
        if [[ ! -x "${PERGAMON_BIN_PATH}" ]]; then
            if ! command -v cargo >/dev/null 2>&1; then
                echo "ERROR: ${PERGAMON_BIN_PATH} not found and 'cargo' is not on PATH." >&2
                echo "       Build pergamon first or set PERGAMON_BIN=/path/to/pergamon." >&2
                exit 1
            fi
            echo "==> Building release pergamon binary (cargo build --release --bin pergamon)..."
            (cd "${REPO_ROOT}" && cargo build --release --bin pergamon)
        fi
    fi
fi

EXTRA_ARGS=()
if [[ "${HAS_CUSTOM_BIN}" -eq 0 ]]; then
    EXTRA_ARGS+=(--pergamon-bin "${PERGAMON_BIN_PATH}")
fi

exec python3 "${PIPELINE_PY}" "${EXTRA_ARGS[@]}" "$@"
