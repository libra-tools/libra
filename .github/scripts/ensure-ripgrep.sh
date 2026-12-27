#!/usr/bin/env bash
# Ensure ripgrep is available on Linux, macOS, and Git Bash runners.
set -euo pipefail

to_runner_path() {
  local path="$1"
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -m "$path"
  else
    printf '%s\n' "$path"
  fi
}

if command -v rg >/dev/null 2>&1; then
  rg --version
  exit 0
fi

SUDO=""
if [ "$(id -u)" -ne 0 ] && command -v sudo >/dev/null 2>&1; then
  SUDO="sudo"
fi

if command -v apt-get >/dev/null 2>&1; then
  $SUDO apt-get update
  $SUDO apt-get install -y ripgrep
elif command -v dnf >/dev/null 2>&1; then
  $SUDO dnf install -y ripgrep
elif command -v yum >/dev/null 2>&1; then
  $SUDO yum install -y ripgrep
elif command -v brew >/dev/null 2>&1; then
  brew install ripgrep
else
  cargo install ripgrep --locked
  cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
  if command -v cygpath >/dev/null 2>&1; then
    cargo_bin="$(cygpath -u "$cargo_bin")"
  fi
  PATH="$cargo_bin:$PATH"
  export PATH
  hash -r 2>/dev/null || true
  if [ -n "${GITHUB_PATH:-}" ]; then
    to_runner_path "$cargo_bin" >> "$GITHUB_PATH"
  fi
fi

command -v rg
rg --version
