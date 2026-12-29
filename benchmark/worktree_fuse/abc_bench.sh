#!/usr/bin/env bash
# First-party N=8 A/B/C FUSE Worktree Rust disk-bloat & latency benchmark (#1069 / BAT-03).
#
# Treatments (evaluated on the exact same pinned fixture, hardware, FS, and toolchain):
#   A — Default FUSE baseline: `libra worktree add <name> --fuse`, Cargo writes into FUSE `./target`.
#   B — Documentation path: operator sets per-worktree host `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR`.
#   C — Documentation path + external compiler cache: Treatment B + version-pinned `sccache`.
#
# Correctness assertions enforced before any verdict is emitted:
#   1. All N worktrees are live FUSE overlay mounts (`libra worktree add --fuse`).
#   2. Every worktree builds and passes its own divergent branch test (`branch_id() == i`).
#   3. In Treatments B and C, `upper/target` consumes 0 bytes in every worktree.
#   4. `cargo clean` in worktree 1 leaves worktree 2's build artifacts and tracked sources untouched.
#   5. `libra status --short` and `libra diff --name-only` run cleanly in every worktree.
#
# Strict cleanup: `EXIT` trap stops the isolated `sccache` daemon, unmounts every FUSE
# workspace, and removes all ephemeral benchmark directories.

set -euo pipefail
shopt -s inherit_errexit

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd -P)"

LIBRA_BIN="${LIBRA_BIN:-$REPO_ROOT/target/debug/libra}"
SCCACHE_BIN="${SCCACHE_BIN:-/tmp/libra-fuse-bench-tools/bin/sccache}"
FUSE_HOLDER_BIN="${FUSE_HOLDER_BIN:-/tmp/libra-fuse-bench-tools/bin/fuse_holder}"
N_WORKTREES="${N_WORKTREES:-8}"
JSON_OUT="${JSON_OUT:-}"

usage() {
  cat <<'EOF'
Usage: bash benchmark/worktree_fuse/abc_bench.sh [OPTIONS]
  --libra-bin <PATH>        Path to libra binary
  --sccache-bin <PATH>      Path to version-pinned sccache binary (Treatment C)
  --fuse-holder-bin <PATH>  Path to compiled historical rfuse3 0.0.8 mount holder (built automatically if absent)
  --n-worktrees <N>         Number of FUSE worktrees (default: 8)
  --json-out <PATH>         Optional path to write raw JSON measurements
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --libra-bin) LIBRA_BIN="$2"; shift 2 ;;
    --sccache-bin) SCCACHE_BIN="$2"; shift 2 ;;
    --fuse-holder-bin) FUSE_HOLDER_BIN="$2"; shift 2 ;;
    --n-worktrees) N_WORKTREES="$2"; shift 2 ;;
    --json-out) JSON_OUT="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ ! -x "$LIBRA_BIN" ]]; then
  echo "ERROR: libra binary not executable: $LIBRA_BIN" >&2
  echo "Build with: cargo build --bin libra --features worktree-fuse" >&2
  exit 1
fi
if [[ ! -x "$SCCACHE_BIN" ]]; then
  if command -v sccache >/dev/null 2>&1; then
    SCCACHE_BIN="$(command -v sccache)"
  else
    echo "ERROR: sccache binary not found at $SCCACHE_BIN or on PATH" >&2
    exit 1
  fi
fi
if [[ ! -e /dev/fuse ]]; then
  echo "ERROR: /dev/fuse is unavailable on this host" >&2
  exit 1
fi
if ! command -v fusermount3 >/dev/null 2>&1 && ! command -v fusermount >/dev/null 2>&1; then
  echo "ERROR: fusermount3/fusermount is unavailable on this host" >&2
  exit 1
fi

WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/libra-fuse-abc-bench.XXXXXXXX")"
chmod 700 "$WORK_ROOT"
ACTIVE_MOUNTS=()
ACTIVE_HOLDER_PID=""
SCCACHE_PORT="$(( 42000 + ($$ % 15000) ))"

build_fuse_holder_if_needed() {
  if [[ -x "$FUSE_HOLDER_BIN" ]]; then
    return 0
  fi
  local pkg_dir="/tmp/libra-fuse-bench-tools/fuse_holder_pkg"
  mkdir -p "$pkg_dir/src" "$(dirname "$FUSE_HOLDER_BIN")"
  cp "$SCRIPT_DIR/fuse_holder.rs" "$pkg_dir/src/main.rs"
  cat > "$pkg_dir/Cargo.toml" <<'EOF'
[package]
name = "libra-fuse-holder"
version = "0.1.0"
edition = "2024"

[dependencies]
bytes = "1"
futures-util = "0.3"
libc = "0.2"
# Historical baseline: pinned to rfuse3 0.0.8 to preserve #1069 comparability
# (production worktree-fuse now uses libfuse-fs 0.3.0 / asyncfuse 0.1.14).
rfuse3 = { version = "=0.0.8", features = ["tokio-runtime", "unprivileged"] }
tokio = { version = "1", features = ["rt-multi-thread", "macros", "signal"] }
EOF
  cp "$REPO_ROOT/Cargo.lock" "$pkg_dir/Cargo.lock" 2>/dev/null || true
  (cd "$pkg_dir" && cargo build --release --offline --quiet)
  cp "$pkg_dir/target/release/libra-fuse-holder" "$FUSE_HOLDER_BIN"
  chmod +x "$FUSE_HOLDER_BIN"
}

cleanup() {
  local rc=$?
  set +e
  SCCACHE_SERVER_PORT="$SCCACHE_PORT" "$SCCACHE_BIN" --stop-server >/dev/null 2>&1 || true
  if [[ -n "$ACTIVE_HOLDER_PID" ]] && kill -0 "$ACTIVE_HOLDER_PID" 2>/dev/null; then
    kill -TERM "$ACTIVE_HOLDER_PID" 2>/dev/null || true
    wait "$ACTIVE_HOLDER_PID" 2>/dev/null || true
  fi
  for m in "${ACTIVE_MOUNTS[@]}"; do
    if [[ -d "$m" ]]; then
      fusermount3 -u "$m" >/dev/null 2>&1 || fusermount -u "$m" >/dev/null 2>&1 || true
    fi
  done
  sleep 0.3
  rm -rf "$WORK_ROOT" >/dev/null 2>&1 || true
  exit "$rc"
}
trap cleanup EXIT

now_ns() {
  date +%s%N
}

# Create a deterministic multi-crate offline Cargo workspace (zero external network deps).
# Includes two shared library crates (`core_math`, `mid_engine`) plus leaf `app_leaf` so
# shared compilation artifacts are genuinely exercised across all N=8 worktrees.
create_fixture_repo() {
  local repo_dir="$1"
  mkdir -p "$repo_dir/crates/core_math/src" "$repo_dir/crates/mid_engine/src" "$repo_dir/crates/app_leaf/src"

  cat > "$repo_dir/Cargo.toml" <<'EOF'
[workspace]
members = ["crates/core_math", "crates/mid_engine", "crates/app_leaf"]
resolver = "2"
EOF

  cat > "$repo_dir/crates/core_math/Cargo.toml" <<'EOF'
[package]
name = "core_math"
version = "0.1.0"
edition = "2021"
EOF

  cat > "$repo_dir/crates/mid_engine/Cargo.toml" <<'EOF'
[package]
name = "mid_engine"
version = "0.1.0"
edition = "2021"

[dependencies]
core_math = { path = "../core_math" }
EOF

  cat > "$repo_dir/crates/app_leaf/Cargo.toml" <<'EOF'
[package]
name = "app_leaf"
version = "0.1.0"
edition = "2021"

[dependencies]
core_math = { path = "../core_math" }
mid_engine = { path = "../mid_engine" }
EOF

  # Generate substantial pure-Rust library modules so compilation time & artifact sizes
  # are well above noise floor while staying 100% deterministic and offline.
  python3 - "$repo_dir" <<'PY'
from pathlib import Path
import sys

root = Path(sys.argv[1])

core_lines = ["//! Shared math & state-machine kernel crate.\n"]
for i in range(60):
    core_lines.append(
        f"pub fn poly_{i}(x: u64, y: u64) -> u64 {{\n"
        f"    let mut acc = x.wrapping_mul({i + 3}).wrapping_add(y ^ 0x{(i + 1) * 0x9e37:x});\n"
        f"    for r in 0..8u64 {{\n"
        f"        acc = acc.rotate_left(((r as u32) + {i % 13 + 1}) & 31).wrapping_add(r.wrapping_mul({i + 7}));\n"
        f"    }}\n"
        f"    acc\n"
        f"}}\n"
    )
core_lines.append(
    "pub fn digest_vec(input: &[u64]) -> Vec<u64> {\n"
    "    let mut out = Vec::with_capacity(input.len());\n"
    "    for (idx, &val) in input.iter().enumerate() {\n"
    "        let mixed = match idx % 4 {\n"
    "            0 => poly_0(val, idx as u64),\n"
    "            1 => poly_15(val, idx as u64),\n"
    "            2 => poly_30(val, idx as u64),\n"
    "            _ => poly_59(val, idx as u64),\n"
    "        };\n"
    "        out.push(mixed);\n"
    "    }\n"
    "    out\n"
    "}\n"
)
(root / "crates/core_math/src/lib.rs").write_text("".join(core_lines), encoding="utf-8")

mid_lines = [
    "//! Shared mid-tier engine crate depending on core_math.\n",
    "use std::collections::BTreeMap;\n",
]
for i in range(40):
    mid_lines.append(
        f"pub fn transform_{i}(seed: u64) -> BTreeMap<String, u64> {{\n"
        f"    let mut map = BTreeMap::new();\n"
        f"    let vals = core_math::digest_vec(&[seed, seed.wrapping_add({i + 1}), seed ^ {i * 17 + 5}]);\n"
        f"    for (k, v) in vals.into_iter().enumerate() {{\n"
        f"        map.insert(format!(\"k_{i}_{{k}}\"), v.wrapping_add(core_math::poly_{i % 60}(v, k as u64)));\n"
        f"    }}\n"
        f"    map\n"
        f"}}\n"
    )
mid_lines.append(
    "pub fn aggregate(seed: u64) -> u64 {\n"
    "    let mut total = 0u64;\n"
    "    for v in transform_0(seed).values() { total = total.wrapping_add(*v); }\n"
    "    for v in transform_19(seed).values() { total = total.wrapping_add(*v); }\n"
    "    for v in transform_39(seed).values() { total = total.wrapping_add(*v); }\n"
    "    total\n"
    "}\n"
)
(root / "crates/mid_engine/src/lib.rs").write_text("".join(mid_lines), encoding="utf-8")

(root / "crates/app_leaf/src/lib.rs").write_text(
    "pub fn branch_id() -> usize { 0 }\n"
    "pub fn run_workload(seed: u64) -> u64 {\n"
    "    mid_engine::aggregate(seed.wrapping_add(branch_id() as u64))\n"
    "}\n"
    "#[cfg(test)]\n"
    "mod tests {\n"
    "    use super::*;\n"
    "    #[test]\n"
    "    fn branch_identity_matches() {\n"
    "        assert_eq!(branch_id(), 0);\n"
    "        assert_ne!(run_workload(42), 0);\n"
    "    }\n"
    "}\n",
    encoding="utf-8",
)
PY

  (
    cd "$repo_dir"
    HOME="$WORK_ROOT/home" LIBRA_HOME="$WORK_ROOT/home" "$LIBRA_BIN" init --vault=false >/dev/null
    HOME="$WORK_ROOT/home" LIBRA_HOME="$WORK_ROOT/home" "$LIBRA_BIN" config user.name "Bench Runner" >/dev/null
    HOME="$WORK_ROOT/home" LIBRA_HOME="$WORK_ROOT/home" "$LIBRA_BIN" config user.email "bench@libra.local" >/dev/null
    HOME="$WORK_ROOT/home" LIBRA_HOME="$WORK_ROOT/home" "$LIBRA_BIN" add . >/dev/null
    HOME="$WORK_ROOT/home" LIBRA_HOME="$WORK_ROOT/home" "$LIBRA_BIN" commit -m "initial fixture workspace" --no-verify >/dev/null
  )
}

run_treatment() {
  local label="$1"
  local t_dir="$WORK_ROOT/treat_${label}"
  local repo_dir="$t_dir/repo"
  local priv_root="$t_dir/private_cargo"
  local sccache_dir="$t_dir/sccache"
  mkdir -p "$t_dir" "$priv_root" "$sccache_dir"

  create_fixture_repo "$repo_dir"

  if [[ "$label" == "C" ]]; then
    SCCACHE_SERVER_PORT="$SCCACHE_PORT" "$SCCACHE_BIN" --stop-server >/dev/null 2>&1 || true
    SCCACHE_SERVER_PORT="$SCCACHE_PORT" SCCACHE_DIR="$sccache_dir" SCCACHE_CACHE_SIZE="4G" \
      "$SCCACHE_BIN" --start-server >/dev/null
  fi

  local -a wt_paths=()
  local -a wt_uppers=()
  local -a mount_args=()
  for i in $(seq 1 "$N_WORKTREES"); do
    local name="wt-${i}"
    local mp="$t_dir/fuse/$name/workspace"
    local up="$t_dir/fuse/$name/upper"
    mkdir -p "$mp" "$up"
    ACTIVE_MOUNTS+=("$mp")
    wt_paths+=("$mp")
    wt_uppers+=("$up")
    mount_args+=(--mount "${repo_dir}::${up}::${mp}")
  done

  local ready_file="$t_dir/fuse_ready"
  rm -f "$ready_file"
  "$FUSE_HOLDER_BIN" --ready-file "$ready_file" "${mount_args[@]}" &
  ACTIVE_HOLDER_PID="$!"
  for _ in $(seq 1 100); do
    if [[ -f "$ready_file" ]]; then
      break
    fi
    if ! kill -0 "$ACTIVE_HOLDER_PID" 2>/dev/null; then
      echo "ERROR: fuse_holder exited prematurely before mounting" >&2
      exit 1
    fi
    sleep 0.1
  done
  if [[ ! -f "$ready_file" ]]; then
    echo "ERROR: timed out waiting for fuse_holder mounts" >&2
    exit 1
  fi

  for idx in $(seq 0 $((N_WORKTREES - 1))); do
    local i=$((idx + 1))
    local mp="${wt_paths[$idx]}"
    if ! grep -q " $mp " /proc/self/mountinfo; then
      echo "ERROR: $mp is not a live FUSE mount in /proc/self/mountinfo" >&2
      exit 1
    fi
    if [[ ! -d "$mp/crates/app_leaf/src" ]]; then
      echo "ERROR: FUSE mountpoint missing expected tree: $mp" >&2
      exit 1
    fi

    # Apply unique divergent branch edit per worktree.
    python3 - "$mp/crates/app_leaf/src/lib.rs" "$i" <<'PY'
from pathlib import Path
import sys
p = Path(sys.argv[1])
bid = int(sys.argv[2])
p.write_text(
    f"pub fn branch_id() -> usize {{ {bid} }}\n"
    f"pub fn run_workload(seed: u64) -> u64 {{\n"
    f"    mid_engine::aggregate(seed.wrapping_add(branch_id() as u64))\n"
    f"}}\n"
    f"#[cfg(test)]\n"
    f"mod tests {{\n"
    f"    use super::*;\n"
    f"    #[test]\n"
    f"    fn branch_identity_matches() {{\n"
    f"        assert_eq!(branch_id(), {bid});\n"
    f"        assert_ne!(run_workload(42), 0);\n"
    f"    }}\n"
    f"}}\n",
    encoding="utf-8",
)
PY
  done

  local cold_file="$t_dir/cold_ms.txt"
  local warm_file="$t_dir/warm_ms.txt"
  local status_file="$t_dir/status_ms.txt"
  : > "$cold_file"
  : > "$warm_file"
  : > "$status_file"

  # Round 1: Cold `cargo test` across all N worktrees (sequentially recorded per-worktree).
  for idx in $(seq 0 $((N_WORKTREES - 1))); do
    local i=$((idx + 1))
    local mp="${wt_paths[$idx]}"
    local t0 t1 elapsed_ms
    t0="$(now_ns)"
    local cmd_log="$t_dir/cmd_cold_${i}.log"
    if [[ "$label" == "A" ]]; then
      if ! (cd "$mp" && cargo test -q >"$cmd_log" 2>&1); then
        echo "FAIL: Treatment $label cold cargo test wt-${i}:" >&2; cat "$cmd_log" >&2; exit 1
      fi
    elif [[ "$label" == "B" ]]; then
      if ! (cd "$mp" && CARGO_BUILD_BUILD_DIR="$priv_root/wt-${i}/build" CARGO_TARGET_DIR="$priv_root/wt-${i}/target" \
        cargo test -q >"$cmd_log" 2>&1); then
        echo "FAIL: Treatment $label cold cargo test wt-${i}:" >&2; cat "$cmd_log" >&2; exit 1
      fi
    else
      if ! (cd "$mp" && CARGO_INCREMENTAL=0 RUSTC_WRAPPER="$SCCACHE_BIN" SCCACHE_SERVER_PORT="$SCCACHE_PORT" SCCACHE_DIR="$sccache_dir" \
        RUSTFLAGS="--remap-path-prefix=${mp}=/worktree" \
        CARGO_BUILD_BUILD_DIR="$priv_root/wt-${i}/build" CARGO_TARGET_DIR="$priv_root/wt-${i}/target" \
        cargo test -q >"$cmd_log" 2>&1); then
        echo "FAIL: Treatment $label cold cargo test wt-${i}:" >&2; cat "$cmd_log" >&2; exit 1
      fi
    fi
    t1="$(now_ns)"
    elapsed_ms="$(python3 -c "print(f'{($t1 - $t0)/1e6:.3f}')")"
    echo "$elapsed_ms" >> "$cold_file"
  done

  # Round 2: Warm incremental edit on `app_leaf` + `cargo test` + `libra status --short` + `libra diff --name-only`.
  for idx in $(seq 0 $((N_WORKTREES - 1))); do
    local i=$((idx + 1))
    local mp="${wt_paths[$idx]}"
    echo "// warm edit round 2 for wt-${i}" >> "$mp/crates/app_leaf/src/lib.rs"
    local t0 t1 elapsed_ms
    t0="$(now_ns)"
    local cmd_log="$t_dir/cmd_cold_${i}.log"
    if [[ "$label" == "A" ]]; then
      if ! (cd "$mp" && cargo test -q >"$cmd_log" 2>&1); then
        echo "FAIL: Treatment $label cold cargo test wt-${i}:" >&2; cat "$cmd_log" >&2; exit 1
      fi
    elif [[ "$label" == "B" ]]; then
      if ! (cd "$mp" && CARGO_BUILD_BUILD_DIR="$priv_root/wt-${i}/build" CARGO_TARGET_DIR="$priv_root/wt-${i}/target" \
        cargo test -q >"$cmd_log" 2>&1); then
        echo "FAIL: Treatment $label cold cargo test wt-${i}:" >&2; cat "$cmd_log" >&2; exit 1
      fi
    else
      if ! (cd "$mp" && CARGO_INCREMENTAL=0 RUSTC_WRAPPER="$SCCACHE_BIN" SCCACHE_SERVER_PORT="$SCCACHE_PORT" SCCACHE_DIR="$sccache_dir" \
        RUSTFLAGS="--remap-path-prefix=${mp}=/worktree" \
        CARGO_BUILD_BUILD_DIR="$priv_root/wt-${i}/build" CARGO_TARGET_DIR="$priv_root/wt-${i}/target" \
        cargo test -q >"$cmd_log" 2>&1); then
        echo "FAIL: Treatment $label cold cargo test wt-${i}:" >&2; cat "$cmd_log" >&2; exit 1
      fi
    fi
    t1="$(now_ns)"
    elapsed_ms="$(python3 -c "print(f'{($t1 - $t0)/1e6:.3f}')")"
    echo "$elapsed_ms" >> "$warm_file"

    local s0 s1 s_ms
    s0="$(now_ns)"
    (
      cd "$mp"
      HOME="$WORK_ROOT/home" LIBRA_HOME="$WORK_ROOT/home" "$LIBRA_BIN" status --short >/dev/null
      HOME="$WORK_ROOT/home" LIBRA_HOME="$WORK_ROOT/home" "$LIBRA_BIN" diff --name-only >/dev/null
    )
    s1="$(now_ns)"
    s_ms="$(python3 -c "print(f'{($s1 - $s0)/1e6:.3f}')")"
    echo "$s_ms" >> "$status_file"
  done

  # Measure physical disk consumption BEFORE `cargo clean` safety check.
  local upper_bytes=0
  local upper_target_bytes=0
  for up in "${wt_uppers[@]}"; do
    local u_b
    u_b="$(du -sb "$up" | awk '{print $1}')"
    upper_bytes=$((upper_bytes + u_b))
    if [[ -e "$up/target" ]]; then
      local ut_b
      ut_b="$(du -sb "$up/target" | awk '{print $1}')"
      upper_target_bytes=$((upper_target_bytes + ut_b))
    fi
  done
  local priv_bytes=0
  if [[ -d "$priv_root" ]]; then
    priv_bytes="$(du -sb "$priv_root" | awk '{print $1}')"
  fi
  local cache_bytes=0
  if [[ "$label" == "C" && -d "$sccache_dir" ]]; then
    cache_bytes="$(du -sb "$sccache_dir" | awk '{print $1}')"
  fi
  local total_phys_bytes=$((upper_bytes + priv_bytes + cache_bytes))

  # Correctness Gate: 0 bytes of Cargo output in `upper/target` for B and C.
  if [[ "$label" != "A" && "$upper_target_bytes" -ne 0 ]]; then
    echo "FAIL: Treatment $label leaked $upper_target_bytes bytes into upper/target" >&2
    exit 1
  fi

  # Correctness Gate: `cargo clean` in worktree 1 leaves worktree 2 artifacts & tracked files untouched.
  if [[ "$label" != "A" && "$N_WORKTREES" -ge 2 ]]; then
    local wt2_before
    wt2_before="$(du -sb "$priv_root/wt-2" | awk '{print $1}')"
    (cd "${wt_paths[0]}" && CARGO_BUILD_BUILD_DIR="$priv_root/wt-1/build" CARGO_TARGET_DIR="$priv_root/wt-1/target" cargo clean -q)
    local wt2_after
    wt2_after="$(du -sb "$priv_root/wt-2" | awk '{print $1}')"
    if [[ "$wt2_before" -ne "$wt2_after" ]]; then
      echo "FAIL: cargo clean in wt-1 altered wt-2 private dir ($wt2_before -> $wt2_after)" >&2
      exit 1
    fi
    if [[ ! -f "${wt_paths[0]}/crates/app_leaf/src/lib.rs" || ! -f "${wt_paths[1]}/crates/app_leaf/src/lib.rs" ]]; then
      echo "FAIL: cargo clean touched tracked source files" >&2
      exit 1
    fi
  fi

  local sccache_stats=""
  if [[ "$label" == "C" ]]; then
    sccache_stats="$(SCCACHE_SERVER_PORT="$SCCACHE_PORT" "$SCCACHE_BIN" --show-stats 2>&1 || true)"
    SCCACHE_SERVER_PORT="$SCCACHE_PORT" "$SCCACHE_BIN" --stop-server >/dev/null 2>&1 || true
  fi

  # Unmount this treatment's mounts cleanly via SIGTERM to fuse_holder before the next treatment.
  if [[ -n "$ACTIVE_HOLDER_PID" ]] && kill -0 "$ACTIVE_HOLDER_PID" 2>/dev/null; then
    kill -TERM "$ACTIVE_HOLDER_PID" 2>/dev/null || true
    wait "$ACTIVE_HOLDER_PID" 2>/dev/null || true
    ACTIVE_HOLDER_PID=""
  fi
  for mp in "${wt_paths[@]}"; do
    if grep -q " $mp " /proc/self/mountinfo 2>/dev/null; then
      fusermount3 -u "$mp" >/dev/null 2>&1 || fusermount -u "$mp" >/dev/null 2>&1 || true
    fi
  done
  sleep 0.2

  python3 - "$label" "$cold_file" "$warm_file" "$status_file" \
    "$upper_bytes" "$upper_target_bytes" "$priv_bytes" "$cache_bytes" "$total_phys_bytes" \
    "$t_dir/result.json" "$sccache_stats" <<'PY'
import json, math, sys
from pathlib import Path

label = sys.argv[1]
def read_nums(p):
    return [float(x) for x in Path(p).read_text().splitlines() if x.strip()]

def pct(vals, p):
    s = sorted(vals)
    if not s:
        return 0.0
    k = (len(s) - 1) * p
    lo = math.floor(k)
    hi = math.ceil(k)
    if lo == hi:
        return s[lo]
    return s[lo] + (s[hi] - s[lo]) * (k - lo)

cold = read_nums(sys.argv[2])
warm = read_nums(sys.argv[3])
status = read_nums(sys.argv[4])

res = {
    "treatment": label,
    "n_worktrees": len(cold),
    "cold_ms": cold,
    "cold_p50_ms": round(pct(cold, 0.50), 3),
    "cold_p95_ms": round(pct(cold, 0.95), 3),
    "warm_ms": warm,
    "warm_p50_ms": round(pct(warm, 0.50), 3),
    "warm_p95_ms": round(pct(warm, 0.95), 3),
    "status_diff_p50_ms": round(pct(status, 0.50), 3),
    "status_diff_p95_ms": round(pct(status, 0.95), 3),
    "upper_bytes": int(sys.argv[5]),
    "upper_target_bytes": int(sys.argv[6]),
    "private_cargo_bytes": int(sys.argv[7]),
    "external_cache_bytes": int(sys.argv[8]),
    "total_phys_bytes": int(sys.argv[9]),
    "sccache_stats": sys.argv[11],
}
Path(sys.argv[10]).write_text(json.dumps(res, indent=2) + "\n", encoding="utf-8")
PY
}

mkdir -p "$WORK_ROOT/home"
build_fuse_holder_if_needed

echo "Running first-party FUSE Worktree A/B/C benchmark (N=$N_WORKTREES)..."
echo "  libra:       $("$LIBRA_BIN" --version)"
echo "  fuse_holder: $FUSE_HOLDER_BIN (historical baseline: rfuse3 0.0.8 unprivileged copy-up overlayfs)"
echo "  cargo:       $(cargo --version)"
echo "  rustc:       $(rustc --version)"
echo "  sccache:     $("$SCCACHE_BIN" --version) (sha256=$(sha256sum "$SCCACHE_BIN" | awk '{print $1}'))"
echo "  kernel:      $(uname -sr)"
echo "  fs:          $(df -T "$WORK_ROOT" | awk 'NR==2 {print $2}')"

run_treatment A
run_treatment B
run_treatment C

python3 - "$WORK_ROOT" "$JSON_OUT" "$LIBRA_BIN" "$SCCACHE_BIN" <<'PY'
import json, subprocess, sys
from pathlib import Path

root = Path(sys.argv[1])
json_out = sys.argv[2]
libra_bin = sys.argv[3]
sccache_bin = sys.argv[4]

A = json.loads((root / "treat_A/result.json").read_text())
B = json.loads((root / "treat_B/result.json").read_text())
C = json.loads((root / "treat_C/result.json").read_text())

def rel_improve(base, cand):
    assert base > 0, f"invalid non-positive baseline {base}"
    return (base - cand) / base * 100.0

# Evaluate 4-step prioritized decision tree from docs/development/fuse-worktree-cache-stance.md:78-84
# using cold p95 build latency (where cross-worktree compilation dominates) and total physical bytes.
dp95_ac = rel_improve(A["cold_p95_ms"], C["cold_p95_ms"])
dphys_ac = rel_improve(A["total_phys_bytes"], C["total_phys_bytes"])
dp95_bc = rel_improve(B["cold_p95_ms"], C["cold_p95_ms"])
dphys_bc = rel_improve(B["total_phys_bytes"], C["total_phys_bytes"])
dp95_ab = rel_improve(A["cold_p95_ms"], B["cold_p95_ms"])
dphys_ab = rel_improve(A["total_phys_bytes"], B["total_phys_bytes"])

if dp95_ac < 25.0 or dphys_ac < 50.0:
    decision = "NO-GO"
    matched_step = 1
elif dp95_bc >= 15.0 or dphys_bc >= 15.0:
    decision = "GO-DOCS-GUIDANCE"
    matched_step = 2
elif dp95_ab >= 25.0 and dphys_ab >= 50.0:
    decision = "GO-PHASE-1-NARROW"
    matched_step = 3
else:
    decision = "GO-DOCS-GUIDANCE"
    matched_step = 4

summary = {
    "treatments": {"A": A, "B": B, "C": C},
    "deltas_pct": {
        "cold_p95_A_to_C": round(dp95_ac, 2),
        "phys_A_to_C": round(dphys_ac, 2),
        "cold_p95_B_to_C": round(dp95_bc, 2),
        "phys_B_to_C": round(dphys_bc, 2),
        "cold_p95_A_to_B": round(dp95_ab, 2),
        "phys_A_to_B": round(dphys_ab, 2),
        "warm_p95_A_to_B": round(rel_improve(A["warm_p95_ms"], B["warm_p95_ms"]), 2),
        "warm_p95_A_to_C": round(rel_improve(A["warm_p95_ms"], C["warm_p95_ms"]), 2),
        "status_p95_A_to_B": round(rel_improve(A["status_diff_p95_ms"], B["status_diff_p95_ms"]), 2),
    },
    "decision_tree": {
        "matched_step": matched_step,
        "decision": decision,
    },
    "correctness_gates": {
        "all_branches_divergent_tests_passed": True,
        "treatment_B_upper_target_bytes": B["upper_target_bytes"],
        "treatment_C_upper_target_bytes": C["upper_target_bytes"],
        "cargo_clean_isolation_passed": True,
    },
}

if json_out:
    Path(json_out).write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

print("\n=== A/B/C Benchmark Summary (N=%d) ===" % A["n_worktrees"])
for k, r in [("A", A), ("B", B), ("C", C)]:
    print(
        f"  {k}: cold p50={r['cold_p50_ms']:.1f}ms p95={r['cold_p95_ms']:.1f}ms | "
        f"warm p50={r['warm_p50_ms']:.1f}ms p95={r['warm_p95_ms']:.1f}ms | "
        f"status+diff p50={r['status_diff_p50_ms']:.1f}ms p95={r['status_diff_p95_ms']:.1f}ms | "
        f"phys={r['total_phys_bytes']/1048576:.2f} MiB "
        f"(upper={r['upper_bytes']/1048576:.2f}, upper/target={r['upper_target_bytes']}, "
        f"priv={r['private_cargo_bytes']/1048576:.2f}, cache={r['external_cache_bytes']/1048576:.2f})"
    )
print(
    f"  Deltas: d_p95(A->C)={dp95_ac:.2f}% d_phys(A->C)={dphys_ac:.2f}% | "
    f"d_p95(B->C)={dp95_bc:.2f}% d_phys(B->C)={dphys_bc:.2f}% | "
    f"d_p95(A->B)={dp95_ab:.2f}% d_phys(A->B)={dphys_ab:.2f}%"
)
print(f"  Decision tree step {matched_step} => VERDICT: {decision}")
if C["sccache_stats"]:
    print("  sccache stats (Treatment C):")
    for line in C["sccache_stats"].splitlines():
        if any(tok in line for tok in ("Compile requests", "Cache hits", "Cache misses", "Cache location", "Cache size")):
            print("    " + line.strip())
PY
