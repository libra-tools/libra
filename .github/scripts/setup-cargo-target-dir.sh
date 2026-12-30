#!/usr/bin/env bash
# Only for base.yml. Do not use this cache for release.yml or GC14.
set -euo pipefail
export LC_ALL=C

if [[ $# != 2 || ! $1 =~ ^(prepare|post)$ || ! $2 =~ ^(clippy|wc|sqlite|redb)$ ]]; then
  echo "Usage: $0 {prepare|post} {clippy|wc|sqlite|redb}" >&2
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
  local output next_free next_root next_lane
  output=$("${LIBRA_CI_DF_CMD:-df}" -Pk -- "$cache_root") || return 1
  next_free=$(awk 'NR == 2 {print $4}' <<< "$output")
  [[ $next_free =~ ^(0|[1-9][0-9]{0,17})$ ]] || return 1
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
  case "${GITHUB_EVENT_NAME:-}:${GITHUB_REF:-}" in
    push:refs/heads/main|push:refs/heads/release/?*|workflow_dispatch:refs/heads/main|workflow_dispatch:refs/heads/release/?*)
      trust=p ;;
    pull_request:*)
      if [[ ${LIBRA_IS_FORK_PR:-} == false ]]; then trust=i; fi ;;
    workflow_dispatch:refs/heads/?*) trust=i ;;
  esac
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
    for candidate in "$cache_root"/[pi]/{clippy,wc,sqlite,redb}; do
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
