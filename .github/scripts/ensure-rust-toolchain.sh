#!/usr/bin/env bash
# Ensure rustup and cargo are discoverable in PATH across self-hosted GitHub
# Actions runners (including systemd-managed runners whose service environment
# omits ~/.cargo/bin or shell-profile PATH/CARGO_HOME/mise settings), and
# preserve RUSTUP_HOME/CARGO_HOME before later steps switch to an isolated HOME.
set -euo pipefail

to_runner_path() {
  local path="$1"
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -m "$path"
  else
    printf '%s\n' "$path"
  fi
}

to_posix_path() {
  local path="$1"
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -u "$path"
  else
    printf '%s\n' "$path"
  fi
}

add_path_dir() {
  local dir="$1"
  local posix_dir
  posix_dir="$(to_posix_path "$dir")"
  if [ -n "$dir" ] && [ -d "$posix_dir" ]; then
    case ":$PATH:" in
      *":$posix_dir:"*) ;;
      *) PATH="$posix_dir:$PATH" ;;
    esac
    if [ -n "${GITHUB_PATH:-}" ]; then
      to_runner_path "$posix_dir" >> "$GITHUB_PATH"
    fi
  fi
}

adopt_probe_output() {
  local output="$1"
  local line val
  while IFS= read -r line; do
    case "$line" in
      LIBRA_PROBE_RUSTUP_HOME=*)
        val="${line#LIBRA_PROBE_RUSTUP_HOME=}"
        if [ -z "${RUSTUP_HOME:-}" ] && [ -n "$val" ]; then
          RUSTUP_HOME="$val"
        fi
        ;;
      LIBRA_PROBE_CARGO_HOME=*)
        val="${line#LIBRA_PROBE_CARGO_HOME=}"
        if [ -z "${CARGO_HOME:-}" ] && [ -n "$val" ]; then
          CARGO_HOME="$val"
        fi
        ;;
      LIBRA_PROBE_RUSTUP_DIR=*)
        add_path_dir "${line#LIBRA_PROBE_RUSTUP_DIR=}"
        ;;
      LIBRA_PROBE_CARGO_DIR=*)
        add_path_dir "${line#LIBRA_PROBE_CARGO_DIR=}"
        ;;
    esac
  done <<< "$output"
}

echo "Runner identity: user=$(id -un 2>/dev/null || whoami) host=$(hostname 2>/dev/null || echo unknown) HOME=${HOME:-<unset>}"

# 1. Check standard candidate bin directories first (without overwriting any
#    already-set RUSTUP_HOME/CARGO_HOME).
for dir in \
  "${CARGO_HOME:-$HOME/.cargo}/bin" \
  "$HOME/.cargo/bin" \
  "$HOME/.local/share/cargo/bin" \
  "$HOME/.local/share/mise/shims" \
  "$HOME/.local/bin" \
  "/usr/local/cargo/bin" \
  "/home/linuxbrew/.linuxbrew/bin" \
  "$HOME/.nix-profile/bin" \
  "$HOME/.asdf/shims"; do
  add_path_dir "$dir"
done

# 2. If rustup or cargo is still missing, ask `mise` directly if installed.
if ! command -v rustup >/dev/null 2>&1 || ! command -v cargo >/dev/null 2>&1; then
  for mise_bin in "$(command -v mise 2>/dev/null || true)" /usr/bin/mise /usr/local/bin/mise "$HOME/.local/bin/mise"; do
    if [ -n "$mise_bin" ] && [ -x "$mise_bin" ]; then
      for tool in rustup cargo; do
        tool_path="$("$mise_bin" which "$tool" 2>/dev/null || true)"
        if [ -n "$tool_path" ] && [ -x "$tool_path" ]; then
          add_path_dir "$(dirname "$tool_path")"
        fi
      done
      break
    fi
  done
fi

# 3. If still missing, probe interactive/login user shells (bash -ic bypasses
#    `[[ $- != *i* ]] && return` guards in ~/.bashrc; also try zsh and fish)
#    using distinct tagged lines so empty fields never shift and interactive
#    motd/banner text never interferes.
if ! command -v rustup >/dev/null 2>&1 || ! command -v cargo >/dev/null 2>&1; then
  probe_cmd='
    rustup_bin="$(command -v rustup 2>/dev/null || true)"
    cargo_bin="$(command -v cargo 2>/dev/null || true)"
    printf "\nLIBRA_PROBE_RUSTUP_HOME=%s\nLIBRA_PROBE_CARGO_HOME=%s\nLIBRA_PROBE_RUSTUP_DIR=%s\nLIBRA_PROBE_CARGO_DIR=%s\n" \
      "${RUSTUP_HOME:-}" \
      "${CARGO_HOME:-}" \
      "${rustup_bin:+$(dirname "$rustup_bin")}" \
      "${cargo_bin:+$(dirname "$cargo_bin")}"
  '
  for shell_spec in "bash:-lic" "bash:-ic" "bash:-lc" "zsh:-lic" "zsh:-ic"; do
    sh_bin="${shell_spec%%:*}"
    sh_flags="${shell_spec#*:}"
    if ! command -v "$sh_bin" >/dev/null 2>&1; then
      continue
    fi
    probe_out="$("$sh_bin" "$sh_flags" "$probe_cmd" </dev/null 2>/dev/null || true)"
    if [ -n "$probe_out" ]; then
      adopt_probe_output "$probe_out"
      if command -v rustup >/dev/null 2>&1 && command -v cargo >/dev/null 2>&1; then
        break
      fi
    fi
  done
fi

if ! command -v rustup >/dev/null 2>&1 || ! command -v cargo >/dev/null 2>&1; then
  if command -v fish >/dev/null 2>&1; then
    probe_out="$(
      fish -l -c '
        set r (command -s rustup 2>/dev/null)
        set c (command -s cargo 2>/dev/null)
        set rd ""
        set cd ""
        if test -n "$r"; set rd (dirname "$r"); end
        if test -n "$c"; set cd (dirname "$c"); end
        printf "\nLIBRA_PROBE_RUSTUP_HOME=%s\nLIBRA_PROBE_CARGO_HOME=%s\nLIBRA_PROBE_RUSTUP_DIR=%s\nLIBRA_PROBE_CARGO_DIR=%s\n" \
          "$RUSTUP_HOME" "$CARGO_HOME" "$rd" "$cd"
      ' </dev/null 2>/dev/null || true
    )"
    if [ -n "$probe_out" ]; then
      adopt_probe_output "$probe_out"
    fi
  fi
fi

# 4. Also scan mise rust installs directly if shims were not active.
if ! command -v cargo >/dev/null 2>&1 && [ -d "$HOME/.local/share/mise/installs/rust" ]; then
  for dir in "$HOME/.local/share/mise/installs/rust"/*/bin; do
    add_path_dir "$dir"
  done
fi

RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
if command -v cygpath >/dev/null 2>&1; then
  RUSTUP_HOME="$(cygpath -m "$RUSTUP_HOME")"
  CARGO_HOME="$(cygpath -m "$CARGO_HOME")"
fi
export RUSTUP_HOME CARGO_HOME

# 5. If rustup or cargo is genuinely absent on this runner after all probes,
#    bootstrap rustup non-interactively with the default profile. Serialize
#    with flock when available so two concurrent runners on the same host do
#    not race rustup-init against the same CARGO_HOME/RUSTUP_HOME.
bootstrap_rustup() {
  add_path_dir "$CARGO_HOME/bin"
  if command -v rustup >/dev/null 2>&1 && command -v cargo >/dev/null 2>&1; then
    return 0
  fi
  echo "Rust toolchain not found in PATH ($PATH); bootstrapping rustup into CARGO_HOME=$CARGO_HOME RUSTUP_HOME=$RUSTUP_HOME"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --no-modify-path --profile default --default-toolchain stable
  add_path_dir "$CARGO_HOME/bin"
}

if ! command -v rustup >/dev/null 2>&1 || ! command -v cargo >/dev/null 2>&1; then
  if command -v flock >/dev/null 2>&1; then
    lock_file="${TMPDIR:-/tmp}/libra-ensure-rust-toolchain-$(id -u).lock"
    exec 9>"$lock_file"
    flock -w 300 9
    bootstrap_rustup
    exec 9>&-
  else
    bootstrap_rustup
  fi
fi

if [ -n "${GITHUB_ENV:-}" ]; then
  echo "RUSTUP_HOME=$RUSTUP_HOME" >> "$GITHUB_ENV"
  echo "CARGO_HOME=$CARGO_HOME" >> "$GITHUB_ENV"
fi

echo "Using RUSTUP_HOME=$RUSTUP_HOME CARGO_HOME=$CARGO_HOME"
echo "Using rustup: $(command -v rustup) ($(rustup --version))"
echo "Using cargo:  $(command -v cargo) ($(cargo --version))"
echo "Using rustc:  $(command -v rustc) ($(rustc --version))"
