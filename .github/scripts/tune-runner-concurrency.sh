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

apply_quota() {
  local quota=$1 period=$2
  positive "$quota" || return 0
  quota=${BASH_REMATCH[1]}
  positive "$period" || return 0
  period=${BASH_REMATCH[1]}
  # A fractional core still permits one worker.
  cpus=$(min "$cpus" "$(max 1 "$((quota / period))")")
}

read_v2() {
  local quota period
  [[ -f $1 && -r $1 ]] && read -r quota period < "$1" || return 0
  apply_quota "$quota" "$period"
}

read_v1() {
  local quota period
  [[ -r $1/cpu.cfs_quota_us && -r $1/cpu.cfs_period_us ]] &&
    read -r quota < "$1/cpu.cfs_quota_us" && read -r period < "$1/cpu.cfs_period_us" || return 0
  apply_quota "$quota" "$period"
}

clamp_to_cgroups() {
  local root hierarchy controllers group v2_group='' v1_group=''
  if [[ -r $proc_root/self/cgroup ]]; then
    while IFS=: read -r hierarchy controllers group; do
      if [[ $hierarchy == 0 && -z $controllers ]]; then v2_group=$group; fi
      if [[ ,$controllers, == *,cpu,* ]]; then v1_group=$group; fi
    done < "$proc_root/self/cgroup" || true
  fi

  if [[ ${LIBRA_CI_CGROUP_CPU_MAX+x} ]]; then
    read_v2 "$LIBRA_CI_CGROUP_CPU_MAX"
  else
    clamp_group read_v2 /sys/fs/cgroup "$v2_group" /cpu.max
  fi
  if [[ ${LIBRA_CI_CGROUP_V1_DIR+x} ]]; then
    if [[ -n $LIBRA_CI_CGROUP_V1_DIR ]]; then read_v1 "$LIBRA_CI_CGROUP_V1_DIR"; fi
  else
    for root in /sys/fs/cgroup/cpu /sys/fs/cgroup/cpu,cpuacct /sys/fs/cgroup/cpuacct,cpu; do
      clamp_group read_v1 "$root" "$v1_group" ''
    done
  fi
}

clamp_group() {
  local reader=$1 root=$2 group=$3 suffix=$4
  # Inspect each ancestor as an unlimited child can still have a capped parent.
  # Some container runtimes report a group outside the mounted namespace.
  if [[ $group == /* && $group != *'/../'* && $group != */.. ]]; then
    while [[ -n $group && $group != / ]]; do
      "$reader" "$root$group$suffix"
      group=${group%/*}
    done
  fi
  "$reader" "$root$suffix"
}

scan_workers() {
  local entry pid argv0 count=0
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
      if [[ ${argv0##*/} == Runner.Worker ]]; then ((count += 1)); fi
    } 2>/dev/null < "$entry"; then
      # Processes may exit between directory traversal and open.
      [[ ! -e $entry ]] || return 1
    fi
  done
  (( count > 0 )) || return 1
  workers=$count
}

cpus=unknown
workers=unknown
if { detected=$("${LIBRA_CI_NPROC_CMD:-nproc}" 2>/dev/null) && positive "$detected"; } ||
   { detected=$("${LIBRA_CI_GETCONF_CMD:-getconf}" _NPROCESSORS_ONLN 2>/dev/null) && positive "$detected"; }; then
  cpus=${BASH_REMATCH[1]}
  clamp_to_cgroups
  if positive "${LIBRA_RUNNER_SLOTS:-}"; then
    workers=${BASH_REMATCH[1]}
    source=static
  elif scan_workers; then
    source=proc
  else
    source=proc-fallback
    warn 'Cannot determine active Runner.Worker processes; applying conservative build limit'
    CARGO_BUILD_JOBS=$(min "$CARGO_BUILD_JOBS" "$(max 2 "$((cpus / 2))")")
  fi
  if [[ $workers != unknown ]] && (( workers >= 2 )); then
    share=$((cpus / workers))
    CARGO_BUILD_JOBS=$(min "$CARGO_BUILD_JOBS" "$(max 2 "$share")")
    NEXTEST_TEST_THREADS=$(min "$NEXTEST_TEST_THREADS" "$(max 4 "$share")")
    RUST_TEST_THREADS=$(min "$RUST_TEST_THREADS" "$(max 4 "$share")")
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
printf 'runner_concurrency effective_cpus=%s active_workers=%s source=%s build_jobs=%s nextest_threads=%s rust_test_threads=%s\n' \
  "$cpus" "$workers" "$source" "$CARGO_BUILD_JOBS" "$NEXTEST_TEST_THREADS" "$RUST_TEST_THREADS"
