#!/usr/bin/env bash
# Prepare isolated HOME and scratch paths for offline test jobs.
set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "usage: $0 <home-name> <scratch-prefix>" >&2
  exit 2
fi

to_runner_path() {
  local path="$1"
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -m "$path"
  else
    printf '%s\n' "$path"
  fi
}

home_name="$1"
scratch_prefix="$2"
runner_temp="${RUNNER_TEMP:?RUNNER_TEMP must be set}"
home_dir="$runner_temp/$home_name"

mkdir -p "$home_dir/.config"
chmod 700 "$home_dir" "$home_dir/.config" 2>/dev/null || true

# Keep the scratch root out of RUNNER_TEMP: repair-path tests validate the
# target's ancestor permissions, while the runner work tree may inherit a
# group-writable umask. The platform temp directory is isolated and sticky on
# Unix; Git Bash maps /tmp to the current user's Windows temp directory.
scratch_root="${TMPDIR:-/tmp}"
scratch="$(mktemp -d "$scratch_root/${scratch_prefix}.XXXXXXXX")"
scratch="$(cd "$scratch" && pwd -P)"
chmod 700 "$scratch" 2>/dev/null || true

scratch_env="$(to_runner_path "$scratch")"
if [ -n "${GITHUB_ENV:-}" ]; then
  echo "LIBRA_TEST_SCRATCH_DIR=$scratch_env" >> "$GITHUB_ENV"
  echo "LIBRA_TEST_FIXTURE_CACHE_DIR=$scratch_env/cli-fixtures" >> "$GITHUB_ENV"
else
  echo "LIBRA_TEST_SCRATCH_DIR=$scratch_env"
  echo "LIBRA_TEST_FIXTURE_CACHE_DIR=$scratch_env/cli-fixtures"
fi
