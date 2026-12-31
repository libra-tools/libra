#!/usr/bin/env bash
# Only for base.yml. Do not use this cache for release.yml or GC14.
set -euo pipefail
export LC_ALL=C

if [[ $# != 2 ]] || [[ $1 != sample && ( ! $1 =~ ^(prepare|post)$ || ! $2 =~ ^(clippy|wc|sqlite|redb|sg|rg)$ ) ]]; then
  echo "Usage: $0 {prepare|post} {clippy|wc|sqlite|redb|sg|rg} | sample <script>" >&2
  exit 2
fi
phase=$1
lane=$2
trust=ephemeral
cache_hit=false
lane_kib=0
root_kib=0
free_kib=unknown
cygpath_cmd=${LIBRA_CI_CYGPATH_CMD:-cygpath}

warn() { printf '::warning::%s\n' "$*"; }
physical_dir() { (cd -P -- "$1" && pwd -P); }
env_line() { printf '%s\n' "$1" >> "${GITHUB_ENV:-/dev/stdout}"; }

read_free_kib() {
  local output available
  output=$("${LIBRA_CI_DF_CMD:-df}" -Pk -- "$1") || return 1
  available=$(awk 'NR == 2 {print $4}' <<< "$output")
  [[ $available =~ ^(0|[1-9][0-9]{0,17})$ ]] || return 1
  printf '%s\n' "$available"
}

record_free_kib() {
  read_free_kib "$CARGO_TARGET_DIR" >> "$samples" || echo unknown >> "$samples"
}

read_volume_id_bounded() {
  local timeout_ds=${LIBRA_CI_STAT_TIMEOUT_DECISECONDS:-${LIBRA_CI_DF_TIMEOUT_DECISECONDS:-50}}
  local elapsed=0 probe_status=0 value=''
  volume=unknown
  if (( ${signal_status:-0} != 0 )); then return 1; fi
  if [[ ! $timeout_ds =~ ^([1-9][0-9]{0,5})$ ]]; then timeout_ds=50; fi
  probe_out=$(mktemp "${RUNNER_TEMP:?RUNNER_TEMP must be set}/libra-disk-probe.XXXXXXXX")
  if (( ${signal_status:-0} != 0 )); then
    rm -f -- "$probe_out"
    probe_out=''
    return 1
  fi
  set -m
  (
    "${LIBRA_CI_STAT_CMD:-stat}" -c %d -- "$CARGO_TARGET_DIR" > "$probe_out" 2>/dev/null
  ) &
  probe_pid=$!
  set +m
  if (( ${signal_status:-0} != 0 )); then
    terminate_step_group "$probe_pid" 0
    probe_pid=''
    rm -f -- "$probe_out"
    probe_out=''
    return 1
  fi
  while (( elapsed < timeout_ds * 2 )); do
    if (( ${signal_status:-0} != 0 )); then
      terminate_step_group "$probe_pid" 0
      probe_pid=''
      rm -f -- "$probe_out"
      probe_out=''
      return 1
    fi
    if is_zombie_or_gone "$probe_pid"; then
      wait "$probe_pid" || probe_status=$?
      if kill -0 -- "-$probe_pid" 2>/dev/null; then terminate_step_group "$probe_pid" 0; fi
      probe_pid=''
      if (( ${signal_status:-0} != 0 )); then
        rm -f -- "$probe_out"
        probe_out=''
        return 1
      fi
      if (( probe_status == 0 )) && [[ -s $probe_out ]] && IFS= read -r value < "$probe_out" && [[ -n $value ]]; then
        volume=$value
      fi
      rm -f -- "$probe_out"
      probe_out=''
      return 0
    fi
    sleep 0.05
    ((elapsed += 1))
  done
  terminate_step_group "$probe_pid" 0
  probe_pid=''
  rm -f -- "$probe_out"
  probe_out=''
  return 1
}

finalize_sampling() {
  local run_final_probe=${1:-false} volume=unknown
  if [[ ${finalized:-false} == true ]]; then return 0; fi
  finalized=true
  if [[ -n ${probe_pid:-} ]]; then
    terminate_step_group "$probe_pid" 0 2
    probe_pid=''
  fi
  if [[ -n ${sampler:-} ]]; then
    kill -TERM -- "-$sampler" 2>/dev/null || kill -TERM "$sampler" 2>/dev/null || true
    terminate_step_group "$sampler" 2 2
    sampler=''
  fi
  if [[ -n ${samples:-} && -f $samples ]]; then
    if [[ $run_final_probe == true ]] && (( ${signal_status:-0} == 0 )); then
      probe_free_kib_bounded || true
    fi
    if (( ${signal_status:-0} == 0 )); then
      read_volume_id_bounded || true
    fi
    printf 'cargo_target_disk runner=%q volume=%q target=%q ' "${RUNNER_NAME:-unknown}" "$volume" "$CARGO_TARGET_DIR"
    awk '$0 == "unknown" {missing = 1; next}
         !count++ || $1 < min {min = $1}
         END {
           printf "min_disk_free_gib=%s crossed_20_gib=%s\n",
             count ? sprintf("%.2f", min / 1048576) : "unknown",
             count && min < 20 * 1048576 ? "true" : (missing ? "unknown" : "false")
         }' "$samples" || true
  fi
  if [[ -n ${probe_out:-} ]]; then rm -f -- "$probe_out"; probe_out=''; fi
  if [[ -n ${samples:-} ]]; then rm -f -- "$samples"; samples=''; fi
}

terminate_child_once() {
  if [[ ${child_terminated:-false} == true ]]; then return 0; fi
  child_terminated=true
  if [[ -n ${child:-} ]] && kill -0 -- "-$child" 2>/dev/null; then
    if [[ ${signal_sent_to_child:-false} == false ]]; then
      forward_step_signal "$step_signal" "$signal_status"
    fi
    terminate_step_group "$child" "${grace_ds:-15}" 4
  fi
}

finish_sampling() {
  finalize_sampling false
  if (( ${signal_status:-0} != 0 )); then
    terminate_child_once
    exit "$signal_status"
  fi
}

is_zombie_or_gone() {
  local pid=$1 stat_line rest state
  if [[ ! -r /proc/$pid/stat ]]; then
    ! kill -0 "$pid" 2>/dev/null
    return
  fi
  IFS= read -r stat_line < "/proc/$pid/stat" 2>/dev/null || return 0
  rest=${stat_line##*) }
  state=${rest%% *}
  [[ $state == Z ]]
}

reap_if_zombie() {
  if is_zombie_or_gone "$1"; then
    wait "$1" 2>/dev/null || true
  fi
}

terminate_step_group() {
  local pgid=$1 grace_ds=$2 kill_wait_ds=${3:-4} elapsed=0
  local kill_ticks=$(( kill_wait_ds * 2 ))
  while (( elapsed < grace_ds )); do
    reap_if_zombie "$pgid"
    kill -0 -- "-$pgid" 2>/dev/null || return 0
    sleep 0.1
    ((elapsed += 1))
  done
  reap_if_zombie "$pgid"
  if kill -0 -- "-$pgid" 2>/dev/null; then
    kill -KILL -- "-$pgid" 2>/dev/null || kill -KILL "$pgid" 2>/dev/null || true
  fi
  elapsed=0
  while (( elapsed < kill_ticks )); do
    reap_if_zombie "$pgid"
    kill -0 -- "-$pgid" 2>/dev/null || return 0
    sleep 0.05
    ((elapsed += 1))
  done
  reap_if_zombie "$pgid"
}

probe_free_kib_bounded() {
  local timeout_ds=${LIBRA_CI_DF_TIMEOUT_DECISECONDS:-50} elapsed=0 probe_status=0 value=''
  if [[ ! $timeout_ds =~ ^([1-9][0-9]{0,5})$ ]]; then timeout_ds=50; fi
  probe_out=$(mktemp "${RUNNER_TEMP:?RUNNER_TEMP must be set}/libra-disk-probe.XXXXXXXX")
  if (( signal_status != 0 )); then
    rm -f -- "$probe_out"
    probe_out=''
    return 1
  fi
  set -m
  (
    read_free_kib "$CARGO_TARGET_DIR" > "$probe_out"
  ) &
  probe_pid=$!
  set +m
  if (( signal_status != 0 )); then
    terminate_step_group "$probe_pid" 0
    probe_pid=''
    rm -f -- "$probe_out"
    probe_out=''
    return 1
  fi
  while (( elapsed < timeout_ds * 2 )); do
    if (( signal_status != 0 )); then
      terminate_step_group "$probe_pid" 0
      probe_pid=''
      rm -f -- "$probe_out"
      probe_out=''
      return 1
    fi
    if is_zombie_or_gone "$probe_pid"; then
      wait "$probe_pid" || probe_status=$?
      if kill -0 -- "-$probe_pid" 2>/dev/null; then terminate_step_group "$probe_pid" 0; fi
      probe_pid=''
      if (( signal_status != 0 )); then
        rm -f -- "$probe_out"
        probe_out=''
        return 1
      fi
      if (( probe_status == 0 )) && [[ -s $probe_out ]] && IFS= read -r value < "$probe_out" &&
         [[ $value =~ ^(0|[1-9][0-9]{0,17})$ ]]; then
        printf '%s\n' "$value" >> "$samples"
      else
        echo unknown >> "$samples"
      fi
      rm -f -- "$probe_out"
      probe_out=''
      return 0
    fi
    sleep 0.05
    ((elapsed += 1))
  done
  terminate_step_group "$probe_pid" 0
  probe_pid=''
  rm -f -- "$probe_out"
  probe_out=''
  if (( signal_status != 0 )); then return 1; fi
  echo unknown >> "$samples"
  return 0
}

forward_step_signal() {
  local sig=$1
  if (( signal_status == 0 )); then
    step_signal=$sig
    signal_status=$2
  fi
  if [[ -n ${probe_pid:-} ]]; then
    kill -"$sig" -- "-$probe_pid" 2>/dev/null || kill -"$sig" "$probe_pid" 2>/dev/null || true
  fi
  if [[ -n ${child:-} ]]; then
    signal_sent_to_child=true
    kill -"$sig" -- "-$child" 2>/dev/null || kill -"$sig" "$child" 2>/dev/null || true
  fi
}

# GitHub Actions supplies the generated run script as the custom shell argument.
sample_disk() {
  local target=${CARGO_TARGET_DIR:?CARGO_TARGET_DIR must be set} parent
  # Stay below the GitHub Actions runner's 2.5s SIGTERM->SIGKILL grace window.
  local grace_ds=${LIBRA_CI_CANCEL_GRACE_DECISECONDS:-15}
  local status=0
  samples=''
  probe_out=''
  probe_pid=''
  sampler=''
  child=''
  step_signal=''
  signal_status=0
  signal_sent_to_child=false
  child_terminated=false
  finalized=false
  if [[ ! $grace_ds =~ ^(0|[1-9][0-9]{0,5})$ ]]; then grace_ds=15; fi
  parent=${target%/*}
  if [[ $target != /* || -L $target || $(physical_dir "$parent") != "$parent" ]] ||
     ! mkdir -p -- "$target" || [[ $(physical_dir "$target") != "$target" ]]; then
    warn 'Unsafe feature-specific Cargo target path'
    return 1
  fi
  trap finish_sampling EXIT
  trap 'forward_step_signal INT 130' INT
  trap 'forward_step_signal TERM 143' TERM
  samples=$(mktemp "${RUNNER_TEMP:?RUNNER_TEMP must be set}/libra-disk-samples.XXXXXXXX")
  if (( signal_status != 0 )); then
    finalize_sampling false
    exit "$signal_status"
  fi
  probe_free_kib_bounded || true
  if (( signal_status != 0 )); then
    finalize_sampling false
    exit "$signal_status"
  fi
  set -m
  (
    timer=''
    trap 'if [[ -n $timer ]]; then
      kill "$timer" 2>/dev/null || true
      wait "$timer" 2>/dev/null || true
    fi
    exit 0' TERM
    while :; do
      sleep 15 &
      timer=$!
      wait "$timer"
      timer=''
      record_free_kib
    done
  ) &
  sampler=$!
  set +m
  if (( signal_status != 0 )); then
    finalize_sampling false
    exit "$signal_status"
  fi

  # Job control gives the step and its descendants a separate process group.
  # Periodic supervision ensures no pre-wait signal can leave a step blocked.
  set -m
  bash --noprofile --norc -eo pipefail "$1" &
  child=$!
  set +m

  while :; do
    if (( signal_status != 0 )); then
      finalize_sampling false
      terminate_child_once
      exit "$signal_status"
    fi
    if is_zombie_or_gone "$child"; then
      status=0
      wait "$child" || status=$?
      break
    fi
    sleep 0.05
  done
  finalize_sampling true
  if (( signal_status != 0 )); then
    terminate_child_once
    status=$signal_status
  fi
  exit "$status"
}

if [[ $phase == sample ]]; then
  sample_disk "$lane"
  exit
fi

posix_path() {
  if command -v "$cygpath_cmd" >/dev/null 2>&1; then
    "$cygpath_cmd" -u "$1"
  else
    printf '%s\n' "$1"
  fi
}

target_env() {
  local path=$1
  if command -v "$cygpath_cmd" >/dev/null 2>&1; then
    path=$("$cygpath_cmd" -m "$path")
  fi
  [[ $path != *[$'\r\n']* ]] || return 1
  env_line "CARGO_TARGET_DIR=$path"
}

summary() {
  local free_gib=$free_kib
  if [[ $free_kib != unknown ]]; then
    free_gib=$(awk -v kib="$free_kib" 'BEGIN {printf "%.2f", kib / 1048576}')
  fi
  printf 'cargo_target_cache runner=%q trust=%s lane=%s cache_hit=%s lane_mib=%d cache_root_mib=%d disk_free_gib=%s\n' \
    "${RUNNER_NAME:-unknown}" "$trust" "$lane" "$cache_hit" "$((lane_kib / 1024))" \
    "$((root_kib / 1024))" "$free_gib"
}

ephemeral() {
  local policy=${1:-normal} temp path
  temp=$(posix_path "${RUNNER_TEMP:?RUNNER_TEMP must be set}")
  [[ $temp == /* ]] || { warn 'RUNNER_TEMP must be absolute'; return 1; }
  temp=$(physical_dir "$temp")
  path="$temp/libra-ephemeral-target-$lane"
  if [[ $phase == prepare || $policy == normal ]]; then
    if [[ -L $path || ( -e $path && $(physical_dir "$path") != "$path" ) ]]; then
      warn 'Unsafe ephemeral Cargo target path'
      return 1
    fi
    if [[ $policy == normal ]]; then rm -rf -- "$path"; fi
    if [[ $phase == prepare ]]; then
      if [[ -d $path ]]; then
        # A failed probe must leave existing files intact and start with an empty target.
        path=$(mktemp -d "$path/target.XXXXXXXX")
      else
        mkdir -- "$path"
      fi
      env_line "LIBRA_CI_EPHEMERAL_LANE=$lane"
    fi
  fi
  trust=ephemeral
  cache_hit=false
  lane_kib=0
  target_env "$path"
  summary
}

fallback() {
  warn "$1; using an ephemeral Cargo target"
  ephemeral preserve
}

# Require each directory to retain its physical name, including both parents.
# The workspace parent belongs to one Actions runner, which runs one job at a time.
safe_lane() {
  local path=$1 parent=${1%/*}
  [[ $path == "$cache_root/"*/* && $path != "$workspace" && $path != "$workspace/"* &&
     ! -L $cache_root && ! -L $parent && ! -L $path && -d $path &&
     $(physical_dir "$cache_root") == "$cache_root" && $(physical_dir "$parent") == "$parent" &&
     $(physical_dir "$path") == "$path" ]]
}

size_kib() {
  local output size
  output=$("${LIBRA_CI_DU_CMD:-du}" -sk -- "$1") || return 1
  read -r size _ <<< "$output"
  [[ $size =~ ^(0|[1-9][0-9]{0,17})$ ]] || return 1
  printf '%s\n' "$size"
}

measure() {
  local next_free next_root next_lane
  next_free=$(read_free_kib "$cache_root") || return 1
  next_root=$(size_kib "$cache_root") && next_lane=$(size_kib "$target") || return 1
  free_kib=$next_free root_kib=$next_root lane_kib=$next_lane
}

over_budget() { (( root_kib > max_gib * 1048576 || free_kib < min_gib * 1048576 )); }

wipe_lane() {
  safe_lane "$target" && rm -rf -- "$target" && mkdir -- "$target" && safe_lane "$target"
}

main() {
  local workspace cache_root target domain fingerprint='' now mtime source reset=false
  local max_gib=${LIBRA_CI_CACHE_MAX_GIB:-36} min_gib=${LIBRA_CI_DISK_MIN_FREE_GIB:-20}
  local candidate used oldest oldest_used

  export CARGO_INCREMENTAL=0
  env_line CARGO_INCREMENTAL=0
  if [[ ${LIBRA_IS_FORK_PR:-} == true || ( $phase == post && ${LIBRA_CI_EPHEMERAL_LANE:-} == "$lane" ) ]]; then
    ephemeral
    return
  fi
  local ref=${GITHUB_REF:-}
  if [[ $ref == refs/* ]] && git check-ref-format "$ref"; then
    case ${GITHUB_EVENT_NAME:-} in
      push|schedule|workflow_dispatch)
        if [[ $ref == refs/heads/main || $ref == refs/heads/release/* ]]; then
          # Protected main/release builds share the self-hosted runner OS
          # account with PR jobs today; keep them ephemeral (no cross-job
          # target reuse) until a dedicated write-isolated runner pool exists.
          ephemeral
          return
        fi
        if [[ ${GITHUB_EVENT_NAME:-} == workflow_dispatch && $ref == refs/heads/* ]]; then
          trust=i
        fi ;;
      pull_request)
        if [[ ${LIBRA_IS_FORK_PR:-} == false && $ref =~ ^refs/pull/[1-9][0-9]*/merge$ ]]; then trust=i; fi ;;
    esac
  fi
  if [[ $trust == ephemeral ]]; then
    warn 'Unrecognized or incomplete workflow context; using an ephemeral Cargo target'
    ephemeral
    return
  fi

  if ! workspace=$(posix_path "${GITHUB_WORKSPACE:-}") || [[ $workspace != /* ]] ||
     ! workspace=$(physical_dir "$workspace") || [[ $workspace == / ]]; then
    fallback 'Cannot resolve GITHUB_WORKSPACE'
    return
  fi
  cache_root="${workspace%/*}/.lct"
  domain="$cache_root/$trust"
  target="$domain/$lane"
  if [[ $cache_root == "$workspace" || $cache_root == "$workspace/"* ]] ||
     [[ -L $cache_root || -L $domain || -L $target ]] ||
     ! mkdir -p -- "$cache_root" || [[ $(physical_dir "$cache_root") != "$cache_root" ]] ||
     ! mkdir -p -- "$domain" || [[ $(physical_dir "$domain") != "$domain" ]] ||
     ! mkdir -p -- "$target" || ! safe_lane "$target"; then
    fallback 'Unsafe persistent Cargo target path'
    return
  fi
  if [[ ! $max_gib =~ ^(0|[1-9][0-9]{0,8})$ || ! $min_gib =~ ^(0|[1-9][0-9]{0,8})$ ]] || ! measure; then
    fallback 'Cannot measure Cargo cache or disk space (or invalid disk budget); skipping eviction'
    return
  fi

  if [[ $phase == prepare ]]; then
    if ! fingerprint=$(if [[ ${LIBRA_CI_RUSTC_VV+x} ]]; then printf '%s' "$LIBRA_CI_RUSTC_VV"; else rustc -Vv; fi) ||
       [[ -z $fingerprint ]]; then
      fallback 'Cannot determine rustc fingerprint'
      return
    fi
    if [[ -L $target/.rustc-vv || ! -f $target/.rustc-vv || $(< "$target/.rustc-vv") != "$fingerprint" ]]; then
      reset=true
    else
      cache_hit=true
    fi
    now=${LIBRA_CI_NOW_EPOCH:-$(date +%s)}
    if [[ ! $now =~ ^[1-9][0-9]{0,17}$ ]]; then
      fallback 'Cannot determine current time'
      return
    fi
    for source in Cargo.toml Cargo.lock build.rs src/cli.rs; do
      if ! mtime=$(stat -c %Y -- "$workspace/$source") || [[ ! $mtime =~ ^-?[0-9]{1,18}$ ]]; then
        fallback "Cannot read mtime for $source"
        return
      fi
      if (( mtime > now + 60 )); then
        warn "$source has a future mtime; resetting Cargo target lane $lane"
        reset=true
      fi
    done
  elif [[ ${LIBRA_CI_CARGO_CACHE_HIT:-} == true ]]; then
    cache_hit=true
  fi

  if [[ -L $target/.last-used || ( -e $target/.last-used && ! -f $target/.last-used ) ]]; then
    fallback 'Unsafe Cargo cache timestamp'
    return
  fi
  touch -- "$target/.last-used"

  while over_budget; do
    oldest='' oldest_used=0
    for candidate in "$cache_root"/[pi]/{clippy,wc,sqlite,redb,sg,rg}; do
      [[ $candidate != "$target" ]] && safe_lane "$candidate" || continue
      used=0
      if [[ ! -L $candidate/.last-used && -f $candidate/.last-used ]]; then
        used=$(stat -c %Y -- "$candidate/.last-used") || used=0
      fi
      if [[ -z $oldest ]] || (( used < oldest_used )); then
        oldest=$candidate oldest_used=$used
      fi
    done
    [[ -n $oldest ]] || break
    safe_lane "$oldest" || break
    printf 'Evicting Cargo target lane %q\n' "${oldest#"$cache_root/"}"
    rm -rf -- "$oldest"
    if ! measure; then
      fallback 'Cannot remeasure Cargo cache or disk space; stopping eviction'
      return
    fi
  done
  if over_budget || [[ $reset == true ]]; then
    wipe_lane
    cache_hit=false
    touch -- "$target/.last-used"
  fi
  if ! measure; then
    fallback 'Cannot remeasure Cargo cache or disk space; stopping eviction'
    return
  fi
  if [[ $phase == prepare ]]; then
    if over_budget; then
      fallback 'Cargo cache or disk space remains over budget after eviction'
      return
    fi
    # A matching fingerprint is left intact on hits.
    if [[ $cache_hit == false ]]; then printf '%s\n' "$fingerprint" > "$target/.rustc-vv"; fi
  fi
  target_env "$target"
  if [[ $phase == prepare ]]; then env_line "LIBRA_CI_CARGO_CACHE_HIT=$cache_hit"; fi
  summary
}

main
