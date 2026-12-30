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
  local entry pid argv0 count=0 v2_group v1_group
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
    ((count += 1))
    parse_cgroup_file "${entry%/*}/cgroup" || membership_known=false
    worker_v2_groups+=("$v2_group")
    worker_v1_groups+=("$v1_group")
  done
  (( count > 0 )) || return 1
  scanned_workers=$count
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
if { detected=$("$nproc_cmd" --all 2>/dev/null) && positive "$detected"; } ||
   { detected=$("${LIBRA_CI_GETCONF_CMD:-getconf}" _NPROCESSORS_ONLN 2>/dev/null) && positive "$detected"; }; then
  host_cpus=${BASH_REMATCH[1]}
  cpus=$host_cpus
  clamp_to_cgroups
  # Plain nproc may reflect a stricter limit whose CPU quota owner is unknown.
  if available=$("$nproc_cmd" 2>/dev/null) && positive "$available" && (( BASH_REMATCH[1] < cpus )); then
    cpus=${BASH_REMATCH[1]}
    quota_constraints+=("affinity:$cpus:unknown")
  fi
  if (( ${#quota_constraints[@]} == 0 )); then cgroup_workers=none; fi
  if positive "${LIBRA_RUNNER_SLOTS:-}"; then
    workers=${BASH_REMATCH[1]}
    source=static
    if (( ${#quota_constraints[@]} > 0 )); then
      # Invisible runner slots may still compete for the same quota.
      if ! scan_workers || (( scanned_workers < workers )); then membership_known=false; fi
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
    tightest_quota_share=unknown
    for constraint in "${quota_constraints[@]}"; do
      IFS=: read -r kind limit_cpus owner <<< "$constraint"
      under=$(count_workers_under "$kind" "$owner")
      quota_share=$((limit_cpus / under))
      if [[ $tightest_quota_share == unknown ]] || (( quota_share < tightest_quota_share )); then
        tightest_quota_share=$quota_share
        cgroup_workers=$under
        share=$(min "$host_share" "$quota_share")
      fi
    done
    if (( workers >= 2 || share < host_share )); then
      CARGO_BUILD_JOBS=$(min "$CARGO_BUILD_JOBS" "$(max 2 "$share")")
      NEXTEST_TEST_THREADS=$(min "$NEXTEST_TEST_THREADS" "$(max 4 "$share")")
      RUST_TEST_THREADS=$(min "$RUST_TEST_THREADS" "$(max 4 "$share")")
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
printf 'runner_concurrency effective_cpus=%s active_workers=%s source=%s host_cpus=%s cgroup_workers=%s build_jobs=%s nextest_threads=%s rust_test_threads=%s\n' \
  "$cpus" "$workers" "$source" "$host_cpus" "$cgroup_workers" "$CARGO_BUILD_JOBS" "$NEXTEST_TEST_THREADS" "$RUST_TEST_THREADS"
