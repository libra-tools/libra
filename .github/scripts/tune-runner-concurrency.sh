#!/usr/bin/env bash
# Tune compiler and test concurrency for the Linux runners in base.yml.
set -euo pipefail

warn() { printf '::warning::%s\n' "$*"; }
positive() { [[ $1 =~ ^0*([1-9][0-9]{0,17})$ ]]; }
min() { echo "$(( $1 < $2 ? $1 : $2 ))"; }
max() { echo "$(( $1 > $2 ? $1 : $2 ))"; }

for key in CARGO_BUILD_JOBS NEXTEST_TEST_THREADS RUST_TEST_THREADS; do
  if positive "${!key:-}"; then
    printf -v "$key" '%s' "${BASH_REMATCH[1]}"
  else
    warn "$key is missing or invalid; using 8"
    printf -v "$key" '%s' 8
  fi
done

proc_root=${LIBRA_CI_PROC_ROOT:-/proc}
quota_constraints=()
worker_v2_groups=()
worker_v1_groups=()
membership_known=true
affinity_known=true
overlapping_workers=0

# Set mask_words in the caller. Linux prints the most significant word first.
read_affinity_words() {
  local line mask=''
  mask_words=()
  [[ -f $1 && -r $1 ]] || return 1
  while IFS= read -r line; do
    if [[ $line =~ ^Cpus_allowed:[[:space:]]+(.+)$ ]]; then
      mask=${BASH_REMATCH[1]}
      break
    fi
  done 2>/dev/null < "$1" || return 1
  [[ $mask =~ ^[0-9a-fA-F]{1,8}(,[0-9a-fA-F]{1,8})*$ && $mask =~ [1-9a-fA-F] ]] || return 1
  IFS=, read -r -a mask_words <<< "$mask"
}

count_affinity_cpus() {
  local word bits count=0
  for word in "${self_mask[@]}"; do
    bits=$((0x$word))
    while (( bits )); do
      bits=$((bits & (bits - 1)))
      ((count += 1))
    done
  done
  printf '%s\n' "$count"
}

affinity_overlaps() {
  local offset wa wb
  local self_width=${#self_mask[@]} worker_width=${#mask_words[@]}
  # Unpaired high words overlap only zero padding.
  for ((offset=1; offset<=self_width && offset<=worker_width; offset++)); do
    wa=${self_mask[self_width-offset]} wb=${mask_words[worker_width-offset]}
    if (( (0x$wa & 0x$wb) != 0 )); then return 0; fi
  done
  return 1
}

# Set v2_group and v1_group in the caller. Other controllers do not share CPU quotas.
parse_cgroup_file() {
  local content hierarchy controllers group
  v2_group='' v1_group=''
  [[ -f $1 && -r $1 ]] && content=$(cat -- "$1" 2>/dev/null) && [[ -n $content ]] || return 1
  while IFS=: read -r hierarchy controllers group; do
    # Container namespaces can report paths outside the mounted hierarchy.
    [[ $group == /* && $group != *'/../'* && $group != */.. ]] || continue
    if [[ $hierarchy == 0 && -z $controllers ]]; then v2_group=$group; fi
    if [[ ,$controllers, == *,cpu,* ]]; then v1_group=$group; fi
  done <<< "$content"
}

apply_quota() {
  local kind=$1 owner=$2 quota=$3 period=$4 limit_cpus
  positive "$quota" || return 0
  quota=${BASH_REMATCH[1]}
  positive "$period" || return 0
  period=${BASH_REMATCH[1]}
  # A fractional core still permits one worker.
  limit_cpus=$(max 1 "$((quota / period))")
  cpus=$(min "$cpus" "$limit_cpus")
  quota_constraints+=("$kind:$limit_cpus:$owner")
}

read_v2() {
  local quota period
  [[ -f $1 && -r $1 ]] && read -r quota period < "$1" || return 0
  apply_quota v2 "$2" "$quota" "$period"
}

read_v1() {
  local quota period
  [[ -r $1/cpu.cfs_quota_us && -r $1/cpu.cfs_period_us ]] &&
    read -r quota < "$1/cpu.cfs_quota_us" && read -r period < "$1/cpu.cfs_period_us" || return 0
  apply_quota v1 "$2" "$quota" "$period"
}

clamp_to_cgroups() {
  local root v2_group v1_group
  parse_cgroup_file "$proc_root/self/cgroup" || membership_known=false

  if [[ -n ${LIBRA_CI_CGROUP_V2_ROOT:-} ]]; then
    clamp_group v2 "$LIBRA_CI_CGROUP_V2_ROOT" "$v2_group" /cpu.max
  elif [[ ${LIBRA_CI_CGROUP_CPU_MAX+x} ]]; then
    read_v2 "$LIBRA_CI_CGROUP_CPU_MAX" unknown
  else
    clamp_group v2 /sys/fs/cgroup "$v2_group" /cpu.max
  fi
  if [[ -n ${LIBRA_CI_CGROUP_V1_ROOT:-} ]]; then
    clamp_group v1 "$LIBRA_CI_CGROUP_V1_ROOT" "$v1_group" ''
  elif [[ ${LIBRA_CI_CGROUP_V1_DIR+x} ]]; then
    if [[ -n $LIBRA_CI_CGROUP_V1_DIR ]]; then read_v1 "$LIBRA_CI_CGROUP_V1_DIR" unknown; fi
  else
    for root in /sys/fs/cgroup/cpu /sys/fs/cgroup/cpu,cpuacct /sys/fs/cgroup/cpuacct,cpu; do
      clamp_group v1 "$root" "$v1_group" ''
    done
  fi
}

clamp_group() {
  local kind=$1 root=$2 group=$3 suffix=$4
  # Inspect each ancestor as an unlimited child can still have a capped parent.
  while [[ -n $group && $group != / ]]; do
    "read_$kind" "$root$group$suffix" "$group"
    group=${group%/*}
  done
  "read_$kind" "$root$suffix" /
}

scan_workers() {
  local entry pid argv0 v2_group v1_group
  local -a mask_words
  [[ -d $proc_root && -r $proc_root && -x $proc_root ]] || return 1
  shopt -s nullglob
  for entry in "$proc_root"/[0-9]*/cmdline; do
    pid=${entry%/cmdline}
    pid=${pid##*/}
    [[ $pid != "$$" && $pid != "$PPID" ]] || continue
    if [[ ! -r $entry ]]; then
      [[ ! -e $entry ]] || return 1
      continue
    fi
    if ! {
      argv0=''
      IFS= read -r -d '' argv0 || true
    } 2>/dev/null < "$entry"; then
      # Processes may exit between directory traversal and open.
      [[ ! -e $entry ]] || return 1
      continue
    fi
    [[ ${argv0##*/} == Runner.Worker ]] || continue
    ((scanned_workers += 1))
    parse_cgroup_file "${entry%/*}/cgroup" || membership_known=false
    worker_v2_groups+=("$v2_group")
    worker_v1_groups+=("$v1_group")
    if [[ $affinity_known == true ]]; then
      if ! read_affinity_words "${entry%/*}/status"; then
        affinity_known=false
      elif affinity_overlaps; then
        ((overlapping_workers += 1))
      fi
    fi
  done
  (( scanned_workers > 0 ))
}

count_workers_under() {
  local kind=$1 owner=$2 group count=0
  if [[ $membership_known != true || -z $owner || $owner == unknown || $owner == / ]]; then
    max "$workers" "$scanned_workers"
    return
  fi

  local -n groups="worker_${kind}_groups"
  for group in "${groups[@]}"; do
    if [[ -z $group ]]; then
      max "$workers" "$scanned_workers"
      return
    fi
    if [[ $group == "$owner" || $group == "$owner/"* ]]; then ((count += 1)); fi
  done
  max 1 "$count"
}

host_cpus=unknown
cpus=unknown
workers=unknown
nproc_cmd=${LIBRA_CI_NPROC_CMD:-nproc}
scanned_workers=0
cgroup_workers=unknown
affinity_cpus=unknown
affinity_workers=unknown
binding_constraint=unknown
if { detected=$("$nproc_cmd" --all 2>/dev/null) && positive "$detected"; } ||
   { detected=$("${LIBRA_CI_GETCONF_CMD:-getconf}" _NPROCESSORS_ONLN 2>/dev/null) && positive "$detected"; }; then
  host_cpus=${BASH_REMATCH[1]}
  cpus=$host_cpus
  clamp_to_cgroups
  if read_affinity_words "$proc_root/self/status"; then
    self_mask=("${mask_words[@]}")
    affinity_cpus=$(count_affinity_cpus)
    if (( affinity_cpus < host_cpus )); then
      cpus=$(min "$cpus" "$affinity_cpus")
      quota_constraints+=("affinity:$affinity_cpus:mask")
    fi
  else
    affinity_known=false
  fi
  # Any limit below all known constraints has unknown sharing, even if the mask is unavailable.
  if available=$("$nproc_cmd" 2>/dev/null) && positive "$available" && (( BASH_REMATCH[1] < cpus )); then
    cpus=${BASH_REMATCH[1]}
    quota_constraints+=("nproc:$cpus:unknown")
  fi
  cgroup_workers=none
  if positive "${LIBRA_RUNNER_SLOTS:-}"; then
    workers=${BASH_REMATCH[1]}
    source=static
    if (( ${#quota_constraints[@]} > 0 )) || [[ $affinity_known == true ]]; then
      # Invisible runner slots may still compete for the same quota.
      if ! scan_workers || (( scanned_workers < workers )); then
        membership_known=false
        affinity_known=false
      fi
    fi
  elif scan_workers; then
    workers=$scanned_workers
    source=proc
  else
    source=proc-fallback
    warn 'Cannot determine active Runner.Worker processes; applying conservative build limit'
    CARGO_BUILD_JOBS=$(min "$CARGO_BUILD_JOBS" "$(max 2 "$((cpus / 2))")")
  fi
  if [[ $workers != unknown ]]; then
    host_share=$((host_cpus / workers))
    share=$host_share
    binding_constraint=host
    tightest_cgroup_share=unknown
    total_workers=$(max "$workers" "$scanned_workers")
    if [[ $affinity_known == true ]]; then
      affinity_workers=$(max 1 "$overlapping_workers")
    else
      affinity_workers=$total_workers
    fi
    for constraint in "${quota_constraints[@]}"; do
      IFS=: read -r kind limit_cpus owner <<< "$constraint"
      case $kind in
        affinity) quota_share=$((limit_cpus / affinity_workers)) ;;
        nproc) quota_share=$((limit_cpus / total_workers)) ;;
        *)
          under=$(count_workers_under "$kind" "$owner")
          quota_share=$((limit_cpus / under))
          if [[ $tightest_cgroup_share == unknown ]] || (( quota_share < tightest_cgroup_share )); then
            tightest_cgroup_share=$quota_share
            cgroup_workers=$under
          fi ;;
      esac
      if (( quota_share <= share )); then
        share=$quota_share
        binding_constraint=$constraint
      fi
    done
    if (( workers >= 2 || share < host_share )); then
      CARGO_BUILD_JOBS=$(min "$CARGO_BUILD_JOBS" "$(max 2 "$share")")
      NEXTEST_TEST_THREADS=$(min "$NEXTEST_TEST_THREADS" "$(max 4 "$share")")
      RUST_TEST_THREADS=$(min "$RUST_TEST_THREADS" "$(max 4 "$share")")
    elif (( cpus < CARGO_BUILD_JOBS )); then
      CARGO_BUILD_JOBS=$(min "$CARGO_BUILD_JOBS" "$(max 2 "$cpus")")
    fi
  fi
else
  source=cpu-fallback
  warn 'Cannot determine effective CPUs; applying fixed build and test limits'
  CARGO_BUILD_JOBS=$(min "$CARGO_BUILD_JOBS" 2)
  NEXTEST_TEST_THREADS=$(min "$NEXTEST_TEST_THREADS" 4)
  RUST_TEST_THREADS=$(min "$RUST_TEST_THREADS" 4)
fi

if [[ -n ${GITHUB_ENV:-} ]]; then
  printf 'CARGO_BUILD_JOBS=%s\nNEXTEST_TEST_THREADS=%s\nRUST_TEST_THREADS=%s\n' \
    "$CARGO_BUILD_JOBS" "$NEXTEST_TEST_THREADS" "$RUST_TEST_THREADS" >> "$GITHUB_ENV"
fi
printf 'runner_concurrency effective_cpus=%s active_workers=%s source=%s host_cpus=%s cgroup_workers=%s affinity_cpus=%s affinity_workers=%s binding_constraint=%q build_jobs=%s nextest_threads=%s rust_test_threads=%s\n' \
  "$cpus" "$workers" "$source" "$host_cpus" "$cgroup_workers" "$affinity_cpus" "$affinity_workers" "$binding_constraint" \
  "$CARGO_BUILD_JOBS" "$NEXTEST_TEST_THREADS" "$RUST_TEST_THREADS"
