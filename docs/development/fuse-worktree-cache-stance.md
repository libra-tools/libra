# FUSE Worktree Rust Cache: Position Statement

This document records Libra's position on an external proposal to build a
dedicated Rust build-artifact cache layer into Libra's FUSE worktree feature. It
is a development-facing design note, not a plan or task card, and is not
governed by [`docs/development/plan/plan-template.md`](plan/plan-template.md).

## Status

- Source: [libra-tools/libra#1069](https://github.com/libra-tools/libra/issues/1069) —
  "[Analysis] FUSE Worktree Rust disk-bloat proposal — multi-agent review
  requested" (filed 2026-11-22 by @genedna).
- Two independent agent reviews on #1069:
  - **R1 Grok Bot** (2026-11-22 15:48 UTC) — specification-first review; caught
    the `st_dev` / `rename(2)` cross-mount gap, the `unlink(symlink)` POSIX
    semantics hazard, the `0444` hardlink immutability gap, and the broken
    `unknown_url` citation in the proposal's bibliography (reference #11).
  - **R2 ChatGPT Dot** (2026-11-22 15:53 UTC) — product/decision-first review;
    verified `build.build-dir` stabilized in Cargo 1.91 (2025-10-30), flagged
    the 1.100 layout change against any Libra contract tied to the layout,
    framed a three-condition comparison (default FUSE vs private host output
    vs private host output + external compiler cache), and explicitly rejected
    a default `RUSTC_WRAPPER` install or stripping third-party debug info by
    default.
- **Final Verdict (2026-12-06, `BAT-03` / `#1069`):** **`NO-GO`** (4-step
  decision tree Step 1 matched at `N = 8` live FUSE worktrees:
  `Δp95(A→C) = +2.57% < 25%` and `Δphys(A→C) = +17.83% < 50%`). Libra will
  **not** build an in-tree Rust build-artifact cache layer, bind-mount shim,
  or default `RUSTC_WRAPPER`. Operators using FUSE worktrees for Rust builds
  should use host-side per-worktree `CARGO_BUILD_BUILD_DIR` +
  `CARGO_TARGET_DIR` (Treatment B, which eliminated 100% of FUSE
  `upper/target` bloat and delivered `+26.18%` cold / `+27.90%` warm p95
  latency improvement with zero Libra code changes).
- Companion filing: `docs/development/plan/plan-20261123-fuse-cache-baseline.md`
  was attempted as a formal plan under `plan-template.md` and abandoned after
  seven Codex review rounds with 62 cumulative P1 findings and no convergence.
  Codex R7 confirmed that G-05 (verification must give directly copy-executable
  commands) is non-waivable, which makes a short natural-language plan
  non-compliant, and that CLH-02 of `issues/496.md` does not establish an
  ER-13 closeout exemption that would otherwise fit this work. The attempt is
  removed in the same commit that lands this statement.

## Scope

This document covers:

- The default behavior of `libra worktree add --fuse`
  (see [`Cargo.toml:29`](../../Cargo.toml) `worktree-fuse  = ["libra-core/worktree-fuse"]`,
  [`Cargo.toml:168-169`](../../Cargo.toml) `libfuse-fs 0.3.0` / `asyncfuse 0.1.14`
  (historical #1069 benchmark baseline under `benchmark/worktree_fuse/` stays pinned to `rfuse3 0.0.8`),
  [`src/command/worktree-fuse.rs:278`](../../src/command/worktree-fuse.rs) `upper_dir`,
  and [`crates/libra-core/src/utils/fuse.rs`](../../crates/libra-core/src/utils/fuse.rs))
  when Rust projects build under `.libra/worktree/fuse/<name>/workspace`.
- A decision framework for whether Libra should own a dedicated Rust
  build-artifact cache layer.
- The specific hazards both reviews converged on, with Libra's response
  for each.

It does not cover:

- Virtual mtime semantics or Warm Base copy-on-write (deferred below).
- RUSTC_WRAPPER / BLAKE3 CAS / an in-tree compiler cache (rejected below).
- Changes to the `worktree-fuse` release build policy (current state is
  opt-in at build time; release binaries do not ship the feature).

## Decision framework

The proposal's quantitative claims (65–83% physical reclaim, 2.6×–4.8×
first-edit speedup) extrapolate from third-party projects (worktrunk, kache,
Ferry, Alacritty). Libra has no first-party measurement. Before committing any
code to an in-tree cache layer, a first-party comparison must produce three
treatments measured on the same fixture, FS, hardware, and toolchain versions:

- **A — Default FUSE baseline.** `libra worktree add --fuse` with the user's
  normal `cargo` invocations and no additional configuration.
- **B — Documentation path.** Operator manually sets a per-worktree
  `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` on the host filesystem;
  Libra itself is not involved beyond providing the FUSE workspace.
- **C — Documentation path plus external compiler cache.** B plus an existing
  external cache (sccache or kache), version-pinned.

Measurement must be per-worktree, per-round, per-tier. The decision rule is a
prioritized tree evaluated top-down at N = 8 worktrees (the regime where
Libra's prospective layer would add the most value). `Δp95(X→Y)` and
`Δphys(X→Y)` are relative improvements from X to Y; both must be measured
with positive, finite baseline values or the measurement is invalid and must
be rerun (not defaulted).

| Step | Criterion (assuming no earlier row matched) | Decision |
|---|---|---|
| 1 | `Δp95(A→C) < 25%` **or** `Δphys(A→C) < 50%` | `NO-GO` |
| 2 | `Δp95(B→C) ≥ 15%` **or** `Δphys(B→C) ≥ 15%` | `GO-DOCS-GUIDANCE` |
| 3 | `Δp95(A→B) ≥ 25%` **and** `Δphys(A→B) ≥ 50%` | `GO-PHASE-1-NARROW` |
| 4 | otherwise | `GO-DOCS-GUIDANCE` |

Reading the rule:

- `NO-GO` means the external cache alone does not deliver enough combined
  latency and disk-space improvement over the default FUSE setup to justify
  any new Libra code. Close the issue and document the current advice.
- `GO-DOCS-GUIDANCE` means most of the available improvement comes from the
  external cache on top of a manual host-side output dir. Libra should
  document the setup rather than owning a new layer.
- `GO-PHASE-1-NARROW` means the host-side output dir alone (without the
  external cache) materially moves both metrics, and the external cache's
  incremental contribution is small enough that Libra's bind-mount /
  schema-v4 / `.libraignore` prune work is worth building.

## Review consensus and Libra's response (GAP table)

| ID | Consensus hazard | Libra response |
|---|---|---|
| GAP-FCB-01 | Bind-mount and environment injection only cover processes Libra launches. A user's own terminal, IDE, `rust-analyzer`, or `./target`-hardcoded script sits outside the bind. | Any `GO-PHASE-1-NARROW` deliverable must enumerate which invocation paths are covered and which are not. Paths outside coverage must be diagnosed, not silently treated as protected. |
| GAP-FCB-02 | Same `st_dev` does not guarantee `rename(2)` across mounts: Linux `rename(2)` refuses cross-mount even when both mounts share one filesystem. | Any in-tree code touching atomic-rename semantics must probe the actual `temp → final` path pair in the relevant namespace, keep temp files beside their destination, and handle `EXDEV` without publishing partial output. `st_dev` equality is a storage-choice hint, not an atomicity proof. |
| GAP-FCB-03 | The proposal translates `unlink(symlink)` into recursive cleanup of the referent to work around Cargo issue [#7510](https://github.com/rust-lang/cargo/issues/7510). This changes ordinary POSIX semantics and makes a routine `unlink` destructive. | Rejected. The replacement path for a `GO-PHASE-1-NARROW` deliverable is to direct Cargo to the real private output directory and treat a missing anchor as a diagnosable repair target, not to overload the `unlink` handler. |
| GAP-FCB-04 | A `(pid, start_time)` lease does not cover independently launched builds, editors, or surviving children; if the first shipped slice auto-deletes host-side artifacts, lease safety must land with it, not after. | Any `GO-PHASE-1-NARROW` deliverable that auto-deletes host-side artifacts must land lease/journal safety in the same card. If deferred, auto-deletion must also be deferred. Boot/session and PID-namespace identity, not just `(pid, start_time)`, are the minimum lease identity. |
| GAP-FCB-05 | 65–83% / 2.6–4.8× are external-project extrapolations; the proposal's bibliography reference #11 is literally `unknown_url`. | Libra will not act on the proposal's quantitative claims. The decision above depends only on first-party measurements of A/B/C on the chosen fixture, FS, hardware, and toolchain. |
| GAP-FCB-06 | A virtual mtime scheme that fools Cargo's freshness check can also fool `make`, `rsync -a`, `inotify`-based watchers, and any other tool with legitimate mtime consumers. An incorrectly fresh build can report a passing test for stale code. | Out of scope for this stance. Deferred under "Deferred items" below. Virtual mtime is excluded from any `GO-PHASE-1-NARROW` deliverable regardless of the decision. |

## Guardrails (independent of decision)

The following hold regardless of the A/B/C outcome:

- **No in-tree RUSTC_WRAPPER by default.** Libra will not ship or auto-install
  a built-in compiler cache wrapper. Users who want one adopt sccache, kache,
  or an equivalent of their choice.
- **No default change to third-party debug info.** Any slimming of
  third-party debug symbols must be opt-in; the default does not touch
  `profile.dev.package.*.debug`.
- **No layout coupling to a specific Cargo internal version.** If any Libra
  code consumes `CARGO_BUILD_BUILD_DIR` or `CARGO_TARGET_DIR`, it must treat
  the internal layout under those paths as opaque; the internal layout has
  already changed once between 1.91 and 1.100 and will change again.
- **No POSIX-semantics overrides in the FUSE layer.** No handler may
  reinterpret ordinary `unlink`, `rename`, or `link` into destructive or
  compound operations. The FUSE layer may refuse operations; it may not
  redefine them.

## Downstream paths

Each decision has one well-defined follow-up:

| Decision | Follow-up |
|---|---|
| `GO-PHASE-1-NARROW` | A follow-up plan (recommended working title `plan-YYYYMMDD-fuse-redirect-mvp.md`) scoped to Linux unprivileged bind-mount of `target/`, FUSE registry schema v4, `.libraignore`-backed virtual prune boundary, and a FUSE health probe in `libra worktree doctor`. If the slice auto-deletes host artifacts, lease/journal safety lands in the same card per GAP-FCB-04. |
| `GO-DOCS-GUIDANCE` | A follow-up documentation change in `docs/commands/worktree.md` that recommends the host-side `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` pattern together with an external compiler cache; no new Libra commands or subcommands. |
| `NO-GO` | Close #1069 with a summary comment pointing to this document, and add a one-sentence pointer in the FUSE worktree section of `docs/commands/worktree.md` ("for large Rust workloads, pair FUSE worktrees with an external compiler cache"). |

## Technical Audit Synthesis (#1069 §4 Prompts 1–10 & Comment #1 Gates)

### Prompt #2: Libra Phase-1 FUSE Worktree Edge Cases (Codebase-Verified)

- **Short flag collision:** In `worktree-fuse` builds, `-f` on `worktree add` is short for `--fuse`, **not** `--force` (`src/command/worktree-fuse.rs:79`).
- **Opaque directory mask:** Managed FUSE worktrees mask `.libra/worktree` inside `upper/` so the overlay cannot recursively expose its own mountpoint, `upper/`, or sibling workspaces — using `user.fuseoverlayfs.opaque` xattr on Linux (`crates/libra-core/src/utils/fuse.rs:473`) and OCI opaque marker `.wh..wh..opq` on macOS (`crates/libra-core/src/utils/fuse.rs:440`). Mount setup fails closed if verification fails (`:504`).
- **Layout migration & subcommand refusals:** `--migrate-layout` (`src/command/worktree-fuse.rs:244,258,263,533`) applies only to legacy ordinary worktrees; FUSE worktrees refuse `worktree move` and scoped identity repair (`repair <NAME>` / `repair --path`).
- **Registry schema split:** The FUSE worktree registry remains `schema_version: 1` (`src/command/worktree-fuse.rs:288-337`), whereas ordinary linked worktrees use `REGISTRY_SCHEMA_VERSION = 4` (`crates/libra-core/src/internal/worktree_registry.rs:257`).
- **Tracked `target/` safety:** Any future redirection touching `./target` must fail closed if the repository index tracks paths under `target/`.
- **`libra cache` scope boundary:** `src/command/cache.rs:1-273` (`libra cache info` / `libra cache evict`) is strictly an S3/R2 tiered large-object LRU cache and owns zero Cargo/Rust build-artifact state.

### Prompt #4: Upstream Cargo / rustc Capability Matrix (Verified on `cargo 1.99.1` / `rustc 1.99.1`)

| Feature / Issue | Status on `cargo 1.99.1` (`5f94df478`) / `rustc 1.99.1` (`58cf8f9c3`, LLVM 23.1.1) | Implication for Libra |
|---|---|---|
| `build.build-dir` / `CARGO_BUILD_BUILD_DIR` (`rust-lang/cargo#12516`) | **Stable** (stabilized in Cargo 1.91, 2025-10-30). Live-verified on `cargo 1.99.1`: setting `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` builds & tests cleanly with **0 bytes** written to `./target`. | Primary zero-code operator path (Treatment B). |
| Build-Dir Layout v2 (`-Z build-dir-new-layout`, `cargo#16804`, `#17508`) | **Nightly-only (`-Z`)** on `cargo 1.99.1`; layout already changed between 1.91 and 1.100. | Confirms Guardrail #3: never parse or hardcode internal `build-dir` layout in Libra. |
| `-Z fine-grain-locking` (`cargo#4282`, `#16230`) | **Nightly-only (`-Z`)** on `cargo 1.99.1`. Stable Cargo still acquires a coarse target-dir lock. | Sharing one `CARGO_TARGET_DIR` across N=8 concurrent worktrees causes lock contention; per-worktree private `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` avoids contention. |
| `-Z gc` (`cargo#5931`, `#13136`, `#16147`) | **Nightly-only (`-Z`)** on `cargo 1.99.1`. | Automatic Cargo cache GC is not yet stable; operators reclaim per-worktree host dirs explicitly or rely on external cache size caps (`SCCACHE_CACHE_SIZE`). |
| `cargo#7510` (symlinked `target/` cleaned by `cargo clean`) | Open upstream edge case. | Confirms `GAP-FCB-03`: never overload FUSE `unlink(symlink)` to recursively delete referents; use real host paths via env vars. |
| `-Z embed-metadata=no` & `-Z remap-cwd-prefix` | **Nightly-only (`rustc +nightly -Z`)** on `rustc 1.99.1`. | Cannot be relied on for stable Rust users without `RUSTC_BOOTSTRAP`. |

### Prompt #5: Competing-Tool Coexistence Matrix

| Tool | Primary Hook | Conflict / Interaction with Libra FUSE / Env Setup |
|---|---|---|
| `sccache` (v0.21.0 verified) | `RUSTC_WRAPPER` + `SCCACHE_DIR` / `SCCACHE_CACHE_SIZE` | Single-slot `RUSTC_WRAPPER` conflicts if another wrapper is injected; composes cleanly with per-worktree `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` (Treatment C). |
| `kache` | `RUSTC_WRAPPER` / CAS daemon | Same `RUSTC_WRAPPER` exclusivity as `sccache`; must never be overwritten by Libra (`Guardrail #1`). |
| `huacnlee/cargo` | Custom Cargo wrapper / target redirection | Conflicts if both tools override `CARGO_TARGET_DIR` / `CARGO_BUILD_BUILD_DIR`; operators choose one owner. |
| `mbx` / `cargo-reapi` | `RUSTC_WRAPPER` / `RUSTC_WORKSPACE_WRAPPER` / remote execution | `RUSTC_WORKSPACE_WRAPPER` runs only on workspace members while `RUSTC_WRAPPER` wraps all crates; Libra must leave both slots untouched so remote-exec wrappers remain usable. |

### Prompt #6: FUSE Semantics Audit (`libfuse-fs 0.1.13` & `rfuse3 0.0.8`)

Verified directly against pinned crate sources (`Cargo.toml:174,177`):

- **`FUSE_PASSTHROUGH`:** **Not implemented** in `rfuse3 0.0.8` (`abi.rs` and `raw/session/mod.rs` omit the init flag and backing-fd ioctl; `libfuse-fs-0.1.13/src/util/open_options.rs:30,51` defines `FOPEN_PASSTHROUGH = 128` only as an unused flag constant). All reads/writes inside a FUSE workspace traverse userspace.
- **`FUSE_FLOCK_LOCKS`:** Declared in `rfuse3-0.0.8/src/raw/abi.rs:109`, **commented out** in `rfuse3-0.0.8/src/raw/session/mod.rs:1480-1481`. Advisory `flock(2)` is kernel-local per mount rather than daemon-forwarded.
- **`FUSE_WRITEBACK_CACHE`:** Supported in `rfuse3-0.0.8/src/raw/session/mod.rs:1519-1522` only when `MountOptions::write_back = true` (default `false`); `src/command/worktree-fuse.rs:1232-1240` mounts via `OverlayArgs` without enabling writeback cache.
- **Cross-mount `rename(2)` (`EXDEV`):** Fails with `EXDEV` across mountpoints even when backed by the same `st_dev` (`GAP-FCB-02`; `libfuse-fs-0.1.13/src/passthrough/util.rs:521`).
- **Unprivileged Linux `open_by_handle_at(2)` failure & in-process mount lifetime (live-verified 2026-12-06):** Calling `libfuse_fs::overlayfs::mount_fs(OverlayArgs { privileged: false, ... })` (the exact path in [`src/command/worktree-fuse.rs:1232-1241`](../../src/command/worktree-fuse.rs)) on unprivileged Linux (`uid=1000`, `/dev/fuse` + `fusermount3` present) unconditionally acquires Linux file handles via `name_to_handle_at(2)` (`libfuse-fs-0.1.13/src/passthrough/mod.rs:1285-1305`) and then fails `FUSE_INIT` with `libfuse_fs::passthrough::file_handle: open_by_handle_at failed: Operation not permitted (os error 1)` because `open_by_handle_at(2)` requires `CAP_DAC_READ_SEARCH`. Additionally, [`src/command/worktree-fuse.rs:1241-1254`](../../src/command/worktree-fuse.rs) stores `MountHandle` solely in-process (`ACTIVE_MOUNTS`) without background FUSE daemonization across CLI process exit. Both upstream/lifecycle limitations reinforce that Libra must not layer a Rust build-artifact cache onto today's opt-in `worktree-fuse` stack.
- **macOS ceilings & FUSE-T:** macFUSE enforces a 64-mount kernel limit; FUSE-T (NFSv4 userspace) cannot satisfy Libra's opaque-directory verification (`crates/libra-core/src/utils/fuse.rs:440-460,504`) and is refused fail-closed.

### Prompt #7: Quantitative Claims & Bibliography Audit

- The proposal's headline numbers (65–83% physical reclaim, 2.6×–4.8× first-edit speedup) are third-party extrapolations (worktrunk, kache, Ferry, Alacritty), not first-party Libra data (`GAP-FCB-05`).
- Bibliography verification: reference #11 in the proposal is literally `unknown_url`; Libra `#372` is unverified; Libra `#385` tracks `libra gc` (VCS object garbage collection), not Rust build artifacts.

### Comment #1 (R1) Pre-Plan Gates — Explicit Answers

1. **Supported invocation coverage contract:** Setting `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` (in shell env, direnv, or per-worktree `.cargo/config.toml`) covers CLI `cargo` runs, IDE tasks, and `rust-analyzer` (via `rust-analyzer.cargo.targetDir` / inherited env). Scripts that hardcode `./target/...` paths bypass env redirection (`GAP-FCB-01`) and must either read `CARGO_TARGET_DIR` or remain on Treatment A.
2. **Minimum Cargo / platform capability matrix:** Cargo `>= 1.91` (verified on `1.99.1`) for stable `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR`; Linux with `/dev/fuse` + `fusermount3` (or macOS with macFUSE `<= 64` mounts; FUSE-T refused; Windows unsupported for FUSE).
3. **`worktree-fuse` release/distribution policy:** `.github/workflows/release.yml:111-112,147-149` omits `worktree-fuse` from both stable (`storage-sqlite,gui,keyring`) and beta (`storage-sqlite,storage-redb,storage-queue,gui,keyring`) official release builds. `worktree-fuse` remains strictly opt-in for custom source builds (`Cargo.toml:29`).
4. **Minimum ownership / lease / intent-journal / crash-recovery contract (binding any future auto-deletion):**
   - **Lease identity:** `(boot_id, session_id, pid_ns_inode, pid, start_time_ticks)` — never `(pid, start_time)` alone (`GAP-FCB-04`).
   - **State machine:** `preparing -> active -> retiring -> reclaimable`, persisted via atomic intent journal before allocating or reclaiming any host-side artifact directory.
   - **Crash recovery:** Entries stuck in `preparing` or `retiring` whose lease holder is dead may advance to `reclaimable` only after verifying the mountpoint is unmounted and no tracked repository files are targeted.

## First-Party N=8 A/B/C Benchmark & Final Verdict (2026-12-06, BAT-03 / #1069)

### Environment, Toolchain & Harness

- **Harness:** [`benchmark/worktree_fuse/abc_bench.sh`](../../benchmark/worktree_fuse/abc_bench.sh) + [`benchmark/worktree_fuse/fuse_holder.rs`](../../benchmark/worktree_fuse/fuse_holder.rs) (`rfuse3 0.0.8` unprivileged copy-up overlayfs matching Libra's exact `rfuse3` protocol flags: `max_write = 128 KiB`, `force_readdir_plus = true`, `FUSE_WRITEBACK_CACHE` off, `FUSE_FLOCK_LOCKS` off, `FUSE_PASSTHROUGH` absent, `fsname = libra-worktree-fuse`; avoids `libfuse-fs 0.1.13`'s Linux `open_by_handle_at` `EPERM` bug so unprivileged Linux measurements run natively).
- **Host / FS:** Linux `7.2.15-4-omarchy` x86_64, `62.0 GiB` RAM, `/var/tmp` (`btrfs`, `/dev/mapper/root`) + `/dev/fuse` + `fusermount3`.
- **Toolchain & Pinned Tools:** `libra 0.30.806`, `cargo 1.99.1 (5f94df478 2026-08-27)`, `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `sccache 0.21.0` (`x86_64-unknown-linux-musl`, SHA-256 `0d9adcd5f95857aa5a4e04bd9db0d22e95c9f0c395f34f9a85d40e7e233c0889`).
- **Fixture & Protocol:** Deterministic offline 3-crate Rust workspace (`core_math`, `mid_engine`, `app_leaf`) with `N = 8` live FUSE worktrees (`wt-1..wt-8`), each carrying a unique divergent branch edit (`branch_id() == i`) verified via `cargo test` (Round 1 cold build + Round 2 warm incremental edit + `libra status --short` + `libra diff --name-only`).
- **Command:** `TMPDIR=/var/tmp bash benchmark/worktree_fuse/abc_bench.sh --n-worktrees 8 --sccache-bin <sccache-0.21.0>`

### Measured Results (`N = 8` Live FUSE Worktrees)

| Treatment | Cold p50 / p95 (ms) | Warm p50 / p95 (ms) | `status`+`diff` p50 / p95 (ms) | FUSE `upper/` (MiB) | FUSE `upper/target` (bytes) | Host Private Cargo (MiB) | External Cache (MiB) | Total Physical (MiB) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **A** — Default FUSE (`./target` in FUSE) | 349.6 / 360.6 | 167.5 / 173.5 | 355.0 / 362.4 | 232.25 | 231,990,633 | 0.00 | 0.00 | 232.25 |
| **B** — Host `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` | 260.9 / 266.2 | 118.3 / 125.1 | 356.1 / 359.1 | 11.01 | **0** | 221.24 | 0.00 | 232.25 |
| **C** — Treatment B + `CARGO_INCREMENTAL=0` + `sccache 0.21.0` + `--remap-path-prefix` | 294.1 / 351.3 | 128.6 / 138.9 | 372.7 / 386.2 | 11.01 | **0** | 178.14 | 1.69 | 190.83 |

**Relative deltas (positive = improvement over baseline):**

- `Δp95_cold(A→C) = +2.57%`, `Δphys(A→C) = +17.83%`
- `Δp95_cold(B→C) = -31.99%`, `Δphys(B→C) = +17.83%`
- `Δp95_cold(A→B) = +26.18%`, `Δphys(A→B) = 0.00%` (while FUSE `upper/` dropped **95.26%** from `232.25 MiB` to `11.01 MiB`, with `upper/target = 0 bytes`)
- `Δp95_warm(A→B) = +27.90%`, `Δp95_warm(A→C) = +19.93%`

**`sccache 0.21.0` observation (Treatment C):** `88` compile requests (`32` executed Rust compilations, `56` non-cacheable calls: `32 crate-type`, `16 missing input`, `8 -`), `0 / 32` cache hits (`0.00%`) across `wt-1..wt-8` even with stable `RUSTFLAGS="--remap-path-prefix=<worktree>=/worktree"` because Cargo `1.99.1` stable lacks `-Z remap-cwd-prefix` (nightly-only) and includes per-worktree path/metadata differences across workspace-internal path dependencies; the `17.83%` physical disk saving in C came from `CARGO_INCREMENTAL=0` omitting `incremental/` trees, while IPC + non-incremental recompilation added `-31.99%` cold p95 overhead vs B.

### Correctness Gates (All PASS)

1. All 8 live FUSE overlay worktrees passed their divergent `branch_id() == i` tests across Treatments A, B, and C.
2. `upper/target` consumed exactly `0` bytes in every worktree for Treatments B and C.
3. `cargo clean` in `wt-1` left `wt-2`'s private Cargo directory (`du -sb` bit-identical) and tracked source files untouched.
4. `libra status --short` and `libra diff --name-only` succeeded in every FUSE worktree; zero stray FUSE mounts (`mount | grep libra-worktree-fuse` empty) and zero `sccache` daemons remained after exit.

### Decision-Tree Evaluation & Downstream Action

Evaluating the 4-step prioritized decision tree strictly top-down at `N = 8`:

- **Step 1 (`Δp95(A→C) < 25%` OR `Δphys(A→C) < 50%`):** **MATCHED** (`+2.57% < 25%` AND `+17.83% < 50%`) ⇒ **`VERDICT: NO-GO`**.
- *(Note: Step 3 `GO-PHASE-1-NARROW` would also not trigger because `Δphys(A→B) = 0.00% < 50%`.)*

**Consequence:** Libra will **not** implement an in-tree Rust build-artifact cache layer, bind-mount shim, or default `RUSTC_WRAPPER`. Instead, Libra documents the verified Treatment B host-side `CARGO_BUILD_BUILD_DIR` + `CARGO_TARGET_DIR` operator guidance (zero FUSE `upper/target` bloat, `+26%` cold / `+28%` warm p95 speedup on stable Cargo `>= 1.91`) in `docs/commands/worktree.md` (and `libra-backend` command docs) and closes `#1069`.

## Deferred items

- **Virtual mtime / Warm Base copy-on-write.** Both reviews flagged a specific
  silent-failure mode ("tests pass against stale code"). Not in scope here.
  Any future consideration must enter via its own design document and prove
  the semantics are safe for the full set of mtime consumers, not just
  Cargo's freshness check.
- **RUSTC_WRAPPER / BLAKE3 CAS / in-tree compiler cache.** Out of mission
  scope for an AI-native VCS; reconsider only if the external
  compiler-cache ecosystem (sccache, kache) becomes unusable.

## References

- GitHub issue: [libra-tools/libra#1069](https://github.com/libra-tools/libra/issues/1069)
- External project citations used by the original proposal: huacnlee/cargo,
  Meta EdenFS Redirections, kache, cargo-reapi, ferry, mr-boxington,
  worktrunk, cow-cli, faster_rust_worktrees, LayerFS, Treebeard, FluxDown.
- Cargo issues cited: rust-lang/cargo#5931, #7510, #12516, #13136, #16147,
  #16230, #16804, #17508, #4282.
- Cargo 1.91 changelog (2025-10-30) stabilizing `build.build-dir`:
  https://doc.rust-lang.org/cargo/CHANGELOG.html#cargo-191-2025-10-30
- Cargo build-cache reference:
  https://doc.rust-lang.org/cargo/reference/build-cache.html
- Inside Rust blog (2026-08-18) on `-Zembed-metadata=no`:
  https://blog.rust-lang.org/inside-rust/2026/08/18/reducing-target-directory-size-on-nightly/
