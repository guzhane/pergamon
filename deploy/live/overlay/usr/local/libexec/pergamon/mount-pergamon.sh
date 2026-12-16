#!/usr/bin/env bash
# Pergamon Partition Check & Mount Helper (Option A + Legacy ext4, Live OS + Pi Mode B)
#
# Mounts:
#   - LABEL=PERGAMON (exFAT with uid=950,gid=950,umask=022 OR legacy ext4) at /mnt/pergamon
#   - Same-disk Partition 5 PERG-DATA (LABEL=PERG-DATA, PARTLABEL=PERG-DATA, or
#     sibling Linux-fs partition 5 on the same disk) at /mnt/pergamon/data,
#     formatting as ext4 with LABEL=PERG-DATA once on first boot ONLY when
#     low-level `blkid -p -D` confirms zero existing signatures.
#
# Usage:
#   mount-pergamon.sh [mount|umount]

set -euo pipefail

PATH="${PATH}:/usr/sbin:/sbin"

MOUNT_POINT="${PERGAMON_MOUNT_POINT:-/mnt/pergamon}"
PERGAMON_LABEL="${PERGAMON_LABEL:-PERGAMON}"
DATA_LABEL="${PERGAMON_DATA_LABEL:-PERG-DATA}"
SERVICE_UID="${PERGAMON_UID:-950}"
SERVICE_GID="${PERGAMON_GID:-950}"
ALLOW_MISSING="${PERGAMON_ALLOW_MISSING:-0}"
FIND_RETRIES="${PERGAMON_FIND_RETRIES:-2}"
SYSFS_BLOCK_DIR="${PERGAMON_SYSFS_BLOCK_DIR:-/sys/class/block}"

LINUX_FS_GUID="0fc63daf-8483-4772-8e79-3d69d8477de4"

log() {
  printf '[pergamon-mount] %s\n' "$*"
}

die() {
  printf '[pergamon-mount] ERROR: %s\n' "$*" >&2
  exit 1
}

run_fsck() {
  local rc=0
  "$@" || rc=$?
  # fsck / fsck.exfat exit 0 (clean) or 1 (errors corrected); >1 is failure.
  if (( rc > 1 )); then
    die "Filesystem check failed ($*) with exit code ${rc}"
  fi
}

locate_pergamon_device() {
  local dev=""
  dev="$(blkid -L "${PERGAMON_LABEL}" 2>/dev/null || true)"
  if [[ -n "${dev}" ]]; then
    printf '%s\n' "${dev}"
    return 0
  fi

  if command -v udevadm >/dev/null 2>&1; then
    udevadm settle --timeout=5 2>/dev/null || true
    dev="$(blkid -L "${PERGAMON_LABEL}" 2>/dev/null || true)"
    if [[ -n "${dev}" ]]; then
      printf '%s\n' "${dev}"
      return 0
    fi
  fi

  local attempt=0
  while (( attempt < FIND_RETRIES )); do
    sleep 0.2
    dev="$(blkid -L "${PERGAMON_LABEL}" 2>/dev/null || true)"
    if [[ -n "${dev}" ]]; then
      printf '%s\n' "${dev}"
      return 0
    fi
    attempt=$(( attempt + 1 ))
  done

  return 0
}

find_perg_data_device() {
  local perg_dev="$1"
  local data_dev=""

  # Resolve the parent disk FIRST so two attached sticks never cross-mount
  # another disk's PERG-DATA partition.
  local pkname=""
  if [[ -n "${perg_dev}" ]]; then
    pkname="$(lsblk -no PKNAME "${perg_dev}" 2>/dev/null | head -n1 | tr -d '[:space:]' || true)"
  fi

  if [[ -n "${pkname}" ]]; then
    local parent_disk="/dev/${pkname}"
    local -a sib_paths=()
    local -a sib_nums=()
    local -a sib_types=()
    local p_path p_dev_type p_type p_num sysfs_part

    while read -r p_path p_dev_type p_type; do
      [[ "${p_dev_type}" == "part" ]] || continue
      [[ -n "${p_path}" && "${p_path}" != "${perg_dev}" ]] || continue
      p_num=""
      sysfs_part="${SYSFS_BLOCK_DIR}/${p_path##*/}/partition"
      if [[ -r "${sysfs_part}" ]]; then
        p_num="$(tr -d '[:space:]' < "${sysfs_part}" 2>/dev/null || true)"
      fi
      if [[ ! "${p_num}" =~ ^[0-9]+$ ]] && [[ "${p_path}" =~ ([0-9]+)$ ]]; then
        p_num="${BASH_REMATCH[1]}"
      fi
      sib_paths+=("${p_path}")
      sib_nums+=("${p_num}")
      sib_types+=("${p_type}")
    done < <(lsblk -nrpo NAME,TYPE,PARTTYPE "${parent_disk}" 2>/dev/null || true)

    local i lbl partlbl raw_parttype p_type_lc

    # 1. Explicit filesystem LABEL=PERG-DATA on a child of the same disk.
    for (( i = 0; i < ${#sib_paths[@]}; i++ )); do
      lbl="$(blkid -s LABEL -o value "${sib_paths[i]}" 2>/dev/null || true)"
      if [[ "${lbl}" == "${DATA_LABEL}" ]]; then
        printf '%s\n' "${sib_paths[i]}"
        return 0
      fi
    done

    # 2. Explicit GPT PARTLABEL=PERG-DATA on a child of the same disk.
    for (( i = 0; i < ${#sib_paths[@]}; i++ )); do
      partlbl="$(blkid -s PARTLABEL -o value "${sib_paths[i]}" 2>/dev/null || true)"
      if [[ "${partlbl}" == "${DATA_LABEL}" ]]; then
        printf '%s\n' "${sib_paths[i]}"
        return 0
      fi
    done

    # 3. Sibling Partition 5 with Linux Filesystem GUID and empty or matching PARTLABEL.
    for (( i = 0; i < ${#sib_paths[@]}; i++ )); do
      [[ "${sib_nums[i]}" == "5" ]] || continue
      raw_parttype="${sib_types[i]}"
      if [[ -z "${raw_parttype}" ]]; then
        raw_parttype="$(blkid -s PARTTYPE -o value "${sib_paths[i]}" 2>/dev/null || true)"
      fi
      p_type_lc="$(printf '%s' "${raw_parttype}" | LC_ALL=C tr '[:upper:]' '[:lower:]')"
      [[ "${p_type_lc}" == "${LINUX_FS_GUID}" ]] || continue
      partlbl="$(blkid -s PARTLABEL -o value "${sib_paths[i]}" 2>/dev/null || true)"
      if [[ -z "${partlbl}" || "${partlbl}" == "${DATA_LABEL}" ]]; then
        printf '%s\n' "${sib_paths[i]}"
        return 0
      fi
    done

    return 0
  fi

  # Fallback to global blkid ONLY when pkname is empty (e.g. synthetic unit-test paths).
  data_dev="$(blkid -L "${DATA_LABEL}" 2>/dev/null || true)"
  if [[ -n "${data_dev}" && "${data_dev}" != "${perg_dev}" ]]; then
    printf '%s\n' "${data_dev}"
    return 0
  fi

  data_dev="$(blkid -t "PARTLABEL=${DATA_LABEL}" -o device 2>/dev/null | head -n1 || true)"
  if [[ -n "${data_dev}" && "${data_dev}" != "${perg_dev}" ]]; then
    printf '%s\n' "${data_dev}"
    return 0
  fi

  if [[ -b "/dev/disk/by-partlabel/${DATA_LABEL}" ]]; then
    data_dev="$(readlink -f "/dev/disk/by-partlabel/${DATA_LABEL}" 2>/dev/null || printf '/dev/disk/by-partlabel/%s' "${DATA_LABEL}")"
    if [[ -n "${data_dev}" && "${data_dev}" != "${perg_dev}" ]]; then
      printf '%s\n' "${data_dev}"
      return 0
    fi
  fi

  return 0
}

probe_and_prepare_perg_data() {
  local data_dev="$1"
  local probe_out="" probe_rc=0
  probe_out="$(blkid -p -D -o export "${data_dev}" 2>/dev/null)" || probe_rc=$?

  local probe_trimmed
  probe_trimmed="$(printf '%s' "${probe_out}" | tr -d '[:space:]')"

  case "${probe_rc}" in
    2)
      if [[ -n "${probe_trimmed}" ]]; then
        die "Refusing to format ${data_dev}: blkid -p -D exited 2 with non-empty signature output"
      fi
      log "Detected unformatted ${DATA_LABEL} partition at ${data_dev}; formatting once as ext4..."
      mkfs.ext4 -F -L "${DATA_LABEL}" "${data_dev}"
      ;;
    0)
      local probed_type=""
      probed_type="$(printf '%s\n' "${probe_out}" | sed -n 's/^TYPE=//p' | head -n1)"
      if [[ "${probed_type}" != "ext4" ]]; then
        die "Refusing to mount ${data_dev}: detected non-ext4 signature (TYPE='${probed_type:-unknown}')"
      fi
      ;;
    8)
      die "Refusing to format or mount ${data_dev}: blkid -p -D detected ambivalent signatures (exit 8)"
      ;;
    4)
      die "Refusing to format or mount ${data_dev}: blkid -p -D I/O or probe error (exit 4)"
      ;;
    *)
      die "Refusing to format or mount ${data_dev}: unexpected blkid -p -D exit code ${probe_rc}"
      ;;
  esac
}

do_mount() {
  local perg_dev="" perg_fs=""

  if mountpoint -q "${MOUNT_POINT}"; then
    perg_dev="$(findmnt -rn -o SOURCE --mountpoint "${MOUNT_POINT}" 2>/dev/null | tail -n1 || true)"
    perg_fs="$(findmnt -rn -o FSTYPE --mountpoint "${MOUNT_POINT}" 2>/dev/null | tail -n1 || true)"
    log "${MOUNT_POINT} is already mounted (${perg_dev:-unknown}, ${perg_fs:-unknown}); skipping remount."
  else
    perg_dev="$(locate_pergamon_device)"
    if [[ -z "${perg_dev}" ]]; then
      if [[ "${ALLOW_MISSING}" == "1" ]]; then
        log "No block device found with LABEL=${PERGAMON_LABEL}; PERGAMON_ALLOW_MISSING=1, exiting cleanly."
        return 0
      fi
      die "Could not find block device with LABEL=${PERGAMON_LABEL}"
    fi

    perg_fs="$(blkid -s TYPE -o value "${perg_dev}" 2>/dev/null || true)"
    [[ -n "${perg_fs}" ]] || die "Could not determine filesystem type of ${perg_dev} (LABEL=${PERGAMON_LABEL})"

    mkdir -p "${MOUNT_POINT}"

    case "${perg_fs}" in
      exfat)
        if command -v fsck.exfat >/dev/null 2>&1; then
          log "Checking exFAT filesystem on ${perg_dev} with fsck.exfat -a..."
          run_fsck fsck.exfat -a "${perg_dev}"
        elif command -v exfatfsck >/dev/null 2>&1; then
          log "Checking exFAT filesystem on ${perg_dev} with exfatfsck -a..."
          run_fsck exfatfsck -a "${perg_dev}"
        else
          log "Note: fsck.exfat not installed; skipping exFAT check on ${perg_dev}."
        fi
        log "Mounting ${perg_dev} (exfat) at ${MOUNT_POINT}..."
        mount -t exfat -o "noatime,uid=${SERVICE_UID},gid=${SERVICE_GID},umask=022" "${perg_dev}" "${MOUNT_POINT}"
        ;;
      ext4)
        log "Checking legacy ext4 filesystem on ${perg_dev} with fsck -p..."
        run_fsck fsck -p "${perg_dev}"
        log "Mounting ${perg_dev} (ext4) at ${MOUNT_POINT}..."
        mount -t ext4 -o noatime "${perg_dev}" "${MOUNT_POINT}"
        ;;
      *)
        die "Unsupported filesystem type '${perg_fs}' on ${perg_dev} (expected exfat or ext4)"
        ;;
    esac
  fi

  # Ensure packs/ and models/ exist; only chown on ext4 (exFAT uses mount uid/gid).
  mkdir -p "${MOUNT_POINT}/packs" "${MOUNT_POINT}/models" "${MOUNT_POINT}/data"
  if [[ "${perg_fs}" == "ext4" ]]; then
    chmod 0755 "${MOUNT_POINT}/packs" "${MOUNT_POINT}/models"
    chown "root:${SERVICE_GID}" "${MOUNT_POINT}/packs" "${MOUNT_POINT}/models"
  fi

  # Locate and mount optional same-disk Partition 5 (PERG-DATA) at /mnt/pergamon/data.
  local data_dev="" data_mounted=0
  if mountpoint -q "${MOUNT_POINT}/data"; then
    log "${MOUNT_POINT}/data is already mounted; skipping PERG-DATA remount."
    data_mounted=1
  else
    data_dev="$(find_perg_data_device "${perg_dev}")"
    if [[ -n "${data_dev}" ]]; then
      probe_and_prepare_perg_data "${data_dev}"
      log "Checking ${DATA_LABEL} (${data_dev}, ext4) with fsck -p..."
      run_fsck fsck -p "${data_dev}"
      mkdir -p "${MOUNT_POINT}/data"
      log "Mounting ${data_dev} (ext4) at ${MOUNT_POINT}/data..."
      mount -t ext4 -o noatime "${data_dev}" "${MOUNT_POINT}/data"
      data_mounted=1
    elif [[ "${perg_fs}" == "exfat" ]]; then
      log "Warning: ${DATA_LABEL} partition not found; using ${MOUNT_POINT}/data on exFAT."
    fi
  fi

  mkdir -p "${MOUNT_POINT}/data" "${MOUNT_POINT}/data/live"
  local data_fs=""
  data_fs="$(findmnt -rn -o FSTYPE --target "${MOUNT_POINT}/data" 2>/dev/null | tail -n1 || true)"
  if [[ -z "${data_fs}" ]] && { (( data_mounted == 1 )) || [[ "${perg_fs}" == "ext4" ]]; }; then
    data_fs="ext4"
  fi
  if [[ -n "${data_fs}" && "${data_fs}" != "exfat" && "${data_fs}" != "vfat" ]]; then
    chmod 0755 "${MOUNT_POINT}/data" "${MOUNT_POINT}/data/live"
    chown -R "${SERVICE_UID}:${SERVICE_GID}" "${MOUNT_POINT}/data"
    if [[ -f "${MOUNT_POINT}/data/live/pergamon.toml" ]]; then
      chown "root:${SERVICE_GID}" "${MOUNT_POINT}/data/live/pergamon.toml"
      chmod 0640 "${MOUNT_POINT}/data/live/pergamon.toml"
    fi
  fi
}

do_umount() {
  if mountpoint -q "${MOUNT_POINT}/data"; then
    log "Unmounting ${MOUNT_POINT}/data..."
    umount "${MOUNT_POINT}/data"
  fi
  if mountpoint -q "${MOUNT_POINT}"; then
    log "Unmounting ${MOUNT_POINT}..."
    umount "${MOUNT_POINT}"
  fi
}

main() {
  local action="${1:-mount}"
  case "${action}" in
    mount|start)
      do_mount
      ;;
    umount|unmount|stop)
      do_umount
      ;;
    *)
      die "Unknown action '${action}' (expected mount or umount)"
      ;;
  esac
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
