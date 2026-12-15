#!/usr/bin/env bash
# Pergamon Library Keeper launcher for Live USB
#
# Queries `pergamon keeper-plan` for the hardware-appropriate tier and model
# path. If tier0 is selected, no chat model is present, or llama-server is
# absent, exits 0 cleanly so pergamon-keeper.service stays dormant.

set -euo pipefail

PERGAMON_BIN="${PERGAMON_BIN:-/usr/local/bin/pergamon}"
LLAMA_SERVER_BIN="${LLAMA_SERVER_BIN:-/usr/local/bin/llama-server}"
MODELS_DIR="${PERGAMON_MODELS_DIR:-/mnt/pergamon/models}"

log() {
  printf '[pergamon-keeper] %s\n' "$*"
}

main() {
  if [[ ! -x "${PERGAMON_BIN}" ]]; then
    log "pergamon binary not executable at ${PERGAMON_BIN}; Keeper dormant."
    exit 0
  fi

  if [[ ! -x "${LLAMA_SERVER_BIN}" ]]; then
    log "llama-server binary not found at ${LLAMA_SERVER_BIN}; Keeper dormant."
    exit 0
  fi

  local plan_cmd=("${PERGAMON_BIN}" keeper-plan --models "${MODELS_DIR}" --profile auto --format env)
  if [[ -n "${PERGAMON_MEM_MIB:-}" ]]; then
    plan_cmd+=(--mem-mib "${PERGAMON_MEM_MIB}")
  fi

  local plan_output
  if ! plan_output="$("${plan_cmd[@]}")"; then
    log "pergamon keeper-plan failed; Keeper dormant."
    exit 0
  fi

  local KEEPER_TIER=""
  local KEEPER_CHAT_MODEL=""
  local KEEPER_EMBED_MODEL=""
  local KEEPER_THREADS=""
  local KEEPER_CTX_SIZE=""

  local line key val
  while IFS= read -r line; do
    [[ -z "${line}" || "${line}" == \#* ]] && continue
    key="${line%%=*}"
    val="${line#*=}"
    # Strip optional surrounding single or double quotes
    val="${val%\"}"
    val="${val#\"}"
    val="${val%\'}"
    val="${val#\'}"
    case "${key}" in
      KEEPER_TIER) KEEPER_TIER="${val}" ;;
      KEEPER_CHAT_MODEL) KEEPER_CHAT_MODEL="${val}" ;;
      KEEPER_EMBED_MODEL) KEEPER_EMBED_MODEL="${val}" ;;
      KEEPER_THREADS) KEEPER_THREADS="${val}" ;;
      KEEPER_CTX_SIZE) KEEPER_CTX_SIZE="${val}" ;;
    esac
  done <<< "${plan_output}"

  if [[ -z "${KEEPER_TIER}" || "${KEEPER_TIER}" == "tier0" ]]; then
    log "Keeper tier is '${KEEPER_TIER:-unset}'; staying dormant."
    exit 0
  fi

  if [[ -z "${KEEPER_CHAT_MODEL}" ]]; then
    log "Keeper chat model missing ('${KEEPER_CHAT_MODEL}'); staying dormant."
    exit 0
  fi

  local chat_model_path="${KEEPER_CHAT_MODEL}"
  if [[ "${chat_model_path}" != /* ]]; then
    chat_model_path="${MODELS_DIR}/${chat_model_path}"
  fi

  if [[ ! -f "${chat_model_path}" ]]; then
    log "Keeper chat model file not found ('${chat_model_path}'); staying dormant."
    exit 0
  fi

  local args=(
    --host 127.0.0.1
    --port 11434
    -m "${chat_model_path}"
  )
  if [[ -n "${KEEPER_THREADS}" ]]; then
    args+=(-t "${KEEPER_THREADS}")
  fi
  if [[ -n "${KEEPER_CTX_SIZE}" ]]; then
    args+=(-c "${KEEPER_CTX_SIZE}")
  fi

  log "Starting llama-server (${KEEPER_TIER}, model=${KEEPER_CHAT_MODEL})..."
  exec "${LLAMA_SERVER_BIN}" "${args[@]}"
}

main "$@"
