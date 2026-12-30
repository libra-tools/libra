# Libra CLI Error Codes

Libra now exposes failures through a stable three-layer contract:

1. `exit code`
   Fast shell/CI branching. `0` means success. Any non-zero value is a failure.
2. `stable error code`
   A machine-stable identifier for agents, wrappers, and higher-level UX.
3. `structured JSON report`
   When structured mode is enabled, the last stderr line is JSON and carries category, message, hints, and details.

This contract is implemented in [`src/utils/error.rs`](../src/utils/error.rs).

A rejected or failed `revision import --manifest` uses `LBR-IO-002` (exit 128). Verify the frozen manifest, repository identity, local object closure and base; retry in a fresh base-specific repository. A failure preserves committed change facts and Memory projection rows.

## Output Contract

On failure, Libra always writes a human-readable error block to `stderr`.

When `stderr` is **not** a TTY, Libra additionally writes:

1. An `Error-Code: ...` line
2. A final JSON line with the structured report

This keeps interactive terminal output readable while preserving structured data
for shell pipelines, CI, and wrappers that capture `stderr`.

To force structured output even in an interactive terminal, set:

```bash
LIBRA_ERROR_JSON=1
```

Example:

```text
fatal: not a libra repository (or any of the parent directories): .libra
Error-Code: LBR-REPO-001
Hint: run 'libra init' to create a repository in the current directory.
{"ok":false,"error_code":"LBR-REPO-001","category":"repo","exit_code":128,"severity":"fatal","message":"not a libra repository (or any of the parent directories): .libra","hints":["run 'libra init' to create a repository in the current directory."]}
```

Warnings and progress messages remain plain text. Only failures participate in this contract.

Status-only probes are an explicit exception. `libra cat-file -e` preserves Git-compatible
silent `0`/`1` behavior and does not emit the human-readable block or trailing JSON report
when the object is missing.

## Exit Codes

| Exit | Meaning | Primary automation use |
| --- | --- | --- |
| `0` | Success | Continue |
| `9` | Warnings emitted (`--exit-code-on-warning`) | Review warnings |
| `128` | Fatal runtime error | Check `error_code` for category |
| `129` | Usage / invalid target | Fix CLI invocation |

Set `LIBRA_FINE_EXIT_CODES=1` to re-enable the legacy fine-grained exit codes (2-8) described in the migration section below. When this variable is unset or `0`, Libra uses the Git-standard codes shown above.

### Per-command exit-code overrides

`CliError::with_exit_code` wins over both the Git-standard 128/129 mapping and `LIBRA_FINE_EXIT_CODES=1`. The stable `error_code` is unchanged.

- `branch -d` / `--delete` refusals (not fully merged, missing branch, currently checked-out branch) exit **1**. Codes stay `LBR-REPO-003` or `LBR-CLI-003`.
- `branch --column` combined with `-v`/`--verbose` when column mode is actually enabled exits **128** (Git `die` parity); the stable code remains `LBR-CLI-002`. `--no-column`, `--column=never`, and non-TTY `--column=auto` do not trigger the override.
- `grep -O` / `--open-files-in-pager` combined with `--cached`, `--tree`, or positional `<rev>` exits **128** (`--open-files-in-pager only works on the worktree`, `GR-26`); `grep --no-index` / `--untracked` with positional `<rev>` or outside-worktree usage (`GR-05`/`GR-06`) and invalid `color.grep.*` config slots (`GR-22`) also exit **128**; the stable code remains `LBR-CLI-002`.
- `commit` refusals for nothing to commit (clean tree, untracked-only, unstaged tracked changes, or no tracked files) exit **1** like Git; the stable code remains `LBR-REPO-003`.
- `push` refusals for a non-fast-forward update (single-ref or partial multi-ref), a stale `--force-with-lease`, or an unintegrated `--force-if-includes` tip exit **1** like Git; the stable code remains `LBR-CONFLICT-002`.
- `push` with explicit refspecs that select no refs exits **1** like Git (`No refs in common and none specified`); the stable code remains `LBR-CLI-003`. Ordinary up-to-date pushes and an empty-repository `--all` push still exit **0**.

The MCP front end (`libra agent mcp`) reuses `LBR-AGENT-022..038` as tool errors (`result.isError` with `structuredContent.stable_code`). It does not allocate new stable codes. The trigger for each code under MCP is in the agent command docs.

Bridge `LBR-AGENT-024..038` errors are **frame errors**: `libra agent bridge --stdio` answers them as JSON-RPC 2.0 error frames on stdout and keeps serving the next NDJSON line — the bridge process does not exit with `128`. Their exit-code column is marked `frame` accordingly. `LBR-AGENT-039..040` remain in `StableErrorCode` for retired controlled-fix outcomes; the removed `review --fix` and `investigate fix` paths no longer emit them. Their former CLI exit mapping was `128`.

## Migration From Fine-Grained Exit Codes

Libra previously used fine-grained exit codes (2-8) to distinguish failure categories.
The current default aligns with Git-standard exit codes: `128` for fatal errors,
`129` for usage errors, and `9` for warnings. The stable symbolic `error_code` field
in the JSON report continues to provide fine-grained classification.

This is an intentional migration from fine-grained exit codes (2-8) to Git-standard
exit codes (128/129), improving compatibility with Git-aware tooling and CI systems.

| Fine-grained behavior | Fine-grained exit | Git-standard contract |
| --- | --- | --- |
| Usage / invalid target | `2` | `129` + same `LBR-CLI-*` code |
| Fatal runtime errors (repo, config, conflict, network, auth, I/O, internal) | `3`-`8` | `128` + same `LBR-*` code |
| Warnings emitted | `9` | Unchanged `9` |
| `cat-file -e` missing object probe | `1` | Still `1` with no stderr output |

If you have existing scripts that branch on fine-grained exit codes (2-8), you can
set `LIBRA_FINE_EXIT_CODES=1` to preserve the old behavior. Otherwise, migrate your
scripts to branch on `128`/`129` and use the JSON `error_code` field for fine-grained
classification. If your automation allocates a TTY, set `LIBRA_ERROR_JSON=1` so the
structured report is always present.

## Complete Stable Code Table

| Exit | Stable code | Category | Meaning | Typical examples |
| --- | --- | --- | --- | --- |
| `129` | `LBR-CLI-001` | `cli` | Unknown command | `libra wat` |
| `129` | `LBR-CLI-002` | `cli` | Invalid or missing CLI arguments | missing required flag, conflicting flags, `init` targeting the per-user Libra home as repository storage; `update-ref` fatals exit `128` instead, and `branch --column` + `-v` / `branch -m` with no branch name (`fatal: branch name required`, `BR-08`) / `grep -O` with `--cached`/`--tree`/`<rev>` (`GR-26`), `grep --no-index`/`--untracked` rev or outside-tree guards (`GR-05`/`GR-06`), and invalid `color.grep.*` slots (`GR-22`) exit `128` — see the notes below the table |
| `129` | `LBR-CLI-003` | `cli` | Invalid object, revision, pathspec, or move target | bad ref, invalid pathspec, outside-repo move target, `update-ref <newvalue>` naming an unresolvable revision, a non-commit object for `HEAD`/`refs/heads/*`/`refs/remotes/*`, or a missing/malformed/dangling tag target for `refs/tags/*` ; `update-ref` fatals exit `128` instead (except out-of-scope `--stdin` refs/`symref-*` which exit `129`), and `symbolic-ref` missing/non-symbolic reads exit `128` (`1` under `-q`/`--quiet`) — see the notes below the table |
| `128` | `LBR-REPO-001` | `repo` | Not inside a Libra repository | running repo commands outside `.libra` |
| `128` | `LBR-REPO-002` | `repo` | Repository metadata is corrupt or incompatible | missing DB, corrupted metadata, missing/corrupt nested HEAD tree in `status` (affected OID and `libra fsck`/object-restoration hint; no partial status), `init` non-directory storage path collision (`.libra` for non-bare; `objects`/`info`/`hooks` for bare — bare `libra.db` is a file by design; exit 128 before reinit banner/writes, `IN-03`), `init` re-initialization on a repository with an unknown stored `core.objectformat` (read-only no-migration check before layout top-up; never falls back to `sha1`, `IN-13`), initialized SQLite FTS5 memory index maintenance failure during projection write or `libra memory rebuild` (write rolls back; pause writes/migration, preserve originals and logs, verify a copy on a supported FTS5 build, never delete the index) |
| `128` / `1` | `LBR-REPO-003` | `repo` | Repository state blocks the operation | source build resolves protected checkout storage, no commits yet, detached state mismatch, missing configured remote, re-initializing an existing repository with a different `--object-format` (`attempt to reinitialize repository with different hash`, `IN-02`); `commit` with nothing to commit (clean, untracked-only, unstaged tracked changes, or no tracked files) exits **1** like Git |
| `128` | `LBR-WORKTREE-001` | `repo` | Pagination cursor is malformed, foreign, or expired | `libra worktree doctor --cursor <garbage>` |
| `128` | `LBR-WORKTREE-002` | `repo` | A worktree/workspace scope is corrupt or unreadable, so the diagnosis would be incomplete | `libra worktree doctor` where a `workspace_record` row or the worktree registry cannot be read |
| `128` | `LBR-CONFIG-001` | `config` | Required Global/System config has a future configuration schema or unsupported migration receipt (read-only guidance; no install command is published) | `pull`, `push`, `fetch`, `clone`, or `cloud` must not silently ignore unsupported defaults; `configuration_schema_versions` is role-scoped and known Repository receipts / valid configuration barriers are accepted |
| `128` | `LBR-UPGRADE-001` | `config` | Reserved upgrade settings file (`{LIBRA_HOME}/upgrade/settings.json`) is unreadable or corrupt; keep the file intact for approved recovery (unsupported `upgrade.*` config spellings are usage errors, `LBR-CLI-002`) | `libra config get --global upgrade.mode` on a hand-edited, non-JSON settings file |
| `128` | `LBR-CLOUD-001` | `config` | Cloud backup is not configured; required D1/R2 keys are missing from both the environment and `vault.env.*` | running `libra cloud sync` or `libra cloud restore` without configuring D1/R2 keys |
| `128` / `1` | `LBR-CONFLICT-001` | `conflict` | Unresolved conflict is present | merge/rebase conflict still unresolved; `revert` also uses it to refuse a staged index before writing (`your local changes would be overwritten by revert`); `cherry-pick` (including `-n`) conflict and empty replay stop use Git exit code `1` |
| `128` / `1` / `2` | `LBR-CONFLICT-002` | `conflict` | Operation blocked to avoid overwriting state | merge/pull conflict exits **1**; a fast-forward dirty/untracked refusal exits **1** and a three-way dirty/untracked refusal exits **2**; `push` refusals for non-fast-forward (single-ref or partial multi-ref), stale `--force-with-lease`, or unintegrated `--force-if-includes` exit **1** like Git; other failures such as an unsafe state remain **128** |
| `128` | `LBR-POLICY-001` | `conflict` | Branch policy (protect/archive metadata) blocked the ref update | `branch reset`, `branch -f`, or `update-ref` on a protected or archived branch |
| `128` | `LBR-CASE-001` | `conflict` | Paths that differ only by case collide on a case-insensitive filesystem | `add`/`checkout`/`switch`/`mv` under `core.casehandling=error` |
| `128` | `LBR-LAYER-001` | `conflict` | A layer overlay path collided with tracked content, or a layer path was staged | `layer apply` collision / `add` of a layer overlay path (lore.md 2.4) |
| `128` | `LBR-OBLITERATE-001` | `repo` | No payload found for the object to obliterate | `file obliterate` on an absent/unknown OID (lore.md 2.5) |
| `128` | `LBR-OBLITERATE-002` | `repo` | Object exists only inside a packfile; v1 cannot rewrite packs | `file obliterate` on a packed-only object (lore.md 2.5) |
| `128` | `LBR-OBLITERATE-003` | `conflict` | Obliteration not confirmed; it is irreversible and requires --yes | `file obliterate` without `--yes` (lore.md 2.5) |
| `128` | `LBR-NET-001` | `network` | Remote unreachable or transport unavailable | DNS, timeout, TLS, connection refused |
| `128` | `LBR-NET-002` | `network` | Protocol, negotiation, or pack failure | detected packet-line framing / empty discovery response, sideband, unpack/ref update protocol errors, unexpected receive-pack status lines / missing status-report flush |
| `128` | `LBR-AUTH-001` | `auth` | Missing identity, token, or credentials | missing commit identity, missing API key, missing SSH material, `rebase` replay signing failure (`SA-08j`), external `gpg.program` signing failure (`CS-03a`/`CS-03j`), `gpg.format=ssh` missing `user.signingkey` / agent-less public key (`CS-03b`/`CS-03e`), or `merge`/`pull --verify-signatures` untrusted (`UntrustedMergeSignature`) / bad (`BadMergeSignature`) commit signature (`MP2-12`) |
| `128` | `LBR-AUTH-002` | `auth` | Remote rejected authentication or authorization; exact cause not established | SSH public-key rejection, forbidden push, insufficient scope |
| `128` | `LBR-IO-001` | `io` | Read/open/load failure | failed to open pack, failed to read index, failed to read `core.sharedRepository` / `init.templateDir` / `init.defaultObjectFormat` (`IN-06`/`IN-07`/`IN-08`/`IN-09`), `update-index --remove --again` `stat` permission error (`UX-04`), `reset` pathspec stat/content/racy refresh I/O error (`I660-19`/`I660-22`/`I660-23`) |
| `128` | `LBR-IO-002` | `io` | Write/save/update/remove failure | failed to write index, failed to remove file, failed to register its cloud object-index repair marker, `grep -O` pager command spawn failure (`GR-02`/`GR-26`), failed to adjust shared permissions on pack/idx, database, index, `COMMIT_EDITMSG`, `info/operation-pointer.json`, lease dirs, `maintenance.lock`, or object-index repair markers (`IN-06`/`IN-07`) |
| `128` | `LBR-INTERNAL-001` | `internal` | Unexpected internal invariant failure | invariant break, unclassified internal failure |
| `128` | `LBR-BISECT-001` | `repo` | `bisect view` / `bisect run` invoked outside an active bisect session | running `bisect view` before `bisect start` |
| `128` | `LBR-BISECT-002` | `internal` | `bisect run` command exited with code ≥ 128 or was killed by a signal | run script aborted via SIGINT, exit 130 |
| `128` | `LBR-BISECT-003` | `repo` | `bisect run` cannot advance because no candidate commits remain | bisect already converged when `run` is invoked |
| `128` | `LBR-ADD-001` | `cli` | `libra add` invoked with no matched paths and nothing already staged | `libra add nonexistent.txt` on an empty index |
| `128` | `LBR-MERGE-001` | `cli` | Merge shortlog commit scan exceeded the 100,000-commit safety cap; reduce the merge range and retry | `libra merge --log` over a side branch exceeding 100,000 commits |
| `128` | `LBR-UNSUPPORTED-001` | `internal` | Operation declined because the requested mode is intentionally unsupported in this batch | requesting a Git feature explicitly declined in `docs/development/commands/_compatibility.md`, such as a `merge`/`rebase`/`cherry-pick` that would have to arbitrate a `160000` gitlink (`D24`), invoking top-level `libra sparse-checkout` (`D10`, default exit `128` / fine exit `8`, `SC-01`) or `libra submodule` (`D1`, default exit `128` / fine exit `8`, `SM-01`/`SM-05`), or passing `clone --recurse-submodules`/`--recursive` (`D4`, `CLN-08`) |
| `128` | `LBR-AGENT-001` | `internal` | AI agent run exceeded a configured budget dimension (tokens, tool calls, wall-clock, source calls, or cost) | a sub-agent ran 500 tool calls when `max_tool_calls = 200` |
| `128` | `LBR-AGENT-002` | `internal` | External `libra-agent-*` agents are disabled (`agent.external_agents.enabled` defaults to `false`) | `libra agent rpc invoke` before opting in to external discovery |
| `128` | `LBR-AGENT-003` | `internal` | External agent binary negotiated an incompatible protocol version | a `libra-agent-*` binary answers `info` with an unsupported `protocol_version` |
| `128` | `LBR-AGENT-004` | `internal` | Method not declared in the external agent's negotiated capabilities | invoking `read_transcript` when the binary's `capabilities` omit it |
| `128` | `LBR-AGENT-005` | `internal` | External agent binary failed provenance revalidation (untrusted, or sha256/device/inode/mtime changed since trust); explicit OpenCode native-origin registration also refuses missing/drifted exporter trust, invalid installation/build/challenge/observer binding, registry corruption, output budget or epoch conflict; combined OpenCode untrust refuses invalid registry, epoch/capacity or atomic write failure | the trusted binary at `~/.libra/agents/libra-agent-foo` was replaced after `libra agent rpc trust` |
| `128` | `LBR-AGENT-006` | `internal` | External `libra-agent-*` binary tried to impersonate a built-in agent slug | a PATH binary named `libra-agent-claude-code` |
| `128` | `LBR-AGENT-007` | `internal` | External agent IO exceeded hard caps or failed redaction; output withheld fail-closed | a binary floods stderr past the 64 KiB cap |
| `128` | `LBR-AGENT-008` | `internal` | Hook envelope failed validation before checkpoint persistence | a provider hook posts malformed JSON to `libra agent hooks` |
| `128` | `LBR-AGENT-009` | `internal` | Agent checkpoint store inconsistent across ref/DB/object-index | `agent_checkpoint` row points at a missing traces object; run `libra agent doctor` |
| `128` | `LBR-AGENT-012` | `internal` | External agent RPC transport failed (invoke timeout, broken pipe/unexpected exit, or malformed JSON-RPC frame); invocation withheld fail-closed | a trusted `libra-agent-*` binary exits before answering the invoked method |
| `128` | `LBR-AGENT-013` | `internal` | Raw (un-redacted) checkpoint access/export denied without `--allow-raw`; redacted `--detail`/`--transcript` output stays available; the refusal is audited in `agent_audit_log` | `libra agent checkpoint export --raw` (or equivalent) without `--allow-raw` |
| `128` | `LBR-AGENT-014` | `internal` | A `review`/`investigate` run was refused because the shared run queue is full — more than `agent.max_concurrent_runs` runs are active and the wait queue is at its cap (10) | starting an 11th queued `libra review`/`libra investigate` run while the concurrency budget is saturated |
| `128` | `LBR-AGENT-015` | `internal` | Historical transcript belongs to another repository or conflicts with the selected provider identity | importing a Claude session whose verified `cwd` is a different Libra repository |
| `128` | `LBR-AGENT-016` | `internal` | Historical transcript has no single verifiable working directory | importing a transcript with no `cwd`, or with events from two repositories |
| `129` | `LBR-AGENT-017` | `cli` | Requested `libra agent` schema version is unsupported | requesting `libra agent list --schema-version 3` |
| `128` | `LBR-AGENT-018` | `internal` | Historical import completed only partially; failed selections remain retryable | a bounded batch containing one valid session and one fenced or malformed session |
| `128` | `LBR-AGENT-019` | `internal` | Local anti-resurrection tombstone blocked historical import | re-importing a provider session after local session erasure without an explicit audited restore |
| `128` | `LBR-AGENT-020` | `internal` | Transcript source lacks a valid provider-root or trusted-export authorization proof | attempting to import through a symlink or an untrusted exporter |
| `128` | `LBR-AGENT-021` | `internal` | Requested captured-agent session is absent from both the session catalog and local erasure tombstones | `libra agent graph unknown-session` |
| `128` | `LBR-AGENT-022` | `internal` | Agent workspace lease refused: another live workspace record already claims the linked worktree identity or the canonical directory | two agents requesting a writable lease on the same linked worktree, or on an alias of an already-leased path |
| `128` | `LBR-AGENT-023` | `internal` | Workspace lease owner/fence is stale — the lease was reclaimed with a higher fence or already settled | renewing or releasing after the expired lease was reclaimed with a higher fence by its workspace owner |
| `frame` | `LBR-AGENT-024` | `internal` | Bridge protocol frame failed JSON parsing (JSON-RPC `-32700`) | a peer writes a non-JSON NDJSON line to `libra agent bridge --stdio` |
| `frame` | `LBR-AGENT-025` | `internal` | Bridge request is not a valid JSON-RPC 2.0 object (JSON-RPC `-32600`) | a peer sends a frame missing `jsonrpc`/`method`, or with an unsupported `jsonrpc` version |
| `frame` | `LBR-AGENT-026` | `internal` | Bridge method is not in this build's method allowlist (JSON-RPC `-32601`) | invoking `create_intent` or another low-level method over the bridge |
| `frame` | `LBR-AGENT-027` | `internal` | Bridge method params failed schema/limit validation (JSON-RPC `-32602`) | `event.append` with a batch over 64 events or 256 KiB |
| `frame` | `LBR-AGENT-028` | `internal` | Bridge request exceeded the v1 frame byte cap (256 KiB) and was refused; an MCP tool result over 256 KiB uses this code; an MCP read worker memory limit uses `worker_memory_limit` | a peer writes an NDJSON line larger than 256 KiB, an MCP tool result exceeds 256 KiB, or read worker memory is exhausted |
| `frame` | `LBR-AGENT-029` | `internal` | Bridge connection already has the maximum in-flight requests (64), or an MCP tool call exceeded the process rate limit (10 calls/s refill, burst 20) | a peer floods requests without waiting for responses, or MCP `tools/call` requests exceed the rate limit |
| `frame` | `LBR-AGENT-030` | `internal` | Bridge method is allowlisted but not implemented by this build | invoking a session/workspace method before its card (LB-03..LB-06) ships |
| `frame` | `LBR-AGENT-031` | `internal` | Bridge protocol major mismatch — the peer's declared major differs from this build's, so every request is refused | a peer speaks protocol `2.x` against this `1.x` bridge |
| `frame` | `LBR-AGENT-032` | `internal` | Bridge scope conflict — a self-reported/stale repository, worktree, workspace or actor disagrees with the trusted handshake/context (fail-closed) | a peer self-reports a repository id that differs from the bridge's trusted repo |
| `frame` | `LBR-AGENT-033` | `internal` | Bridge payload digest conflict — a duplicate `(session_id,event_seq)` or `operation_id` carried a different payload hash | a peer replays an event sequence with altered payload |
| `frame` | `LBR-AGENT-034` | `internal` | Bridge redaction or payload-size validation could not be satisfied; the original payload was refused (no raw fallback) | a peer sends a payload that cannot be safely redacted |
| `frame` | `LBR-AGENT-035` | `internal` | Bridge or MCP mutating operation denied by policy, approval, quarantine, or `write_quota` (10,000 groups, 512 MiB payload, 256 KiB result reservation) | `checkpoint.restore` without the required approval, replaying a quarantined MCP operation, or exceeding `write_quota` |
| `frame` | `LBR-AGENT-036` | `internal` | Bridge request exceeded its deadline (default 30 s); an MCP tool result whose read exceeds 30 s uses this code | a `commit.create` that stalls past the request deadline, or an MCP read tool that exceeds 30 s |
| `frame` | `LBR-AGENT-037` | `internal` | Bridge internal error (JSON-RPC `-32603`) — a database/VCS/generic failure that cannot be attributed to the peer; an MCP read worker stopped by the Windows OS memory limit may also use this code | the bridge's SQLite store returns a transient error during `event.append`, or a Windows MCP read worker exits at its OS memory limit before the sampler detects an overage |
| `frame` | `LBR-AGENT-038` | `internal` | Bridge mutation fence drifted — HEAD moved, or the index/worktree is dirty where the operation requires a clean one; refused **before** any write | `commit.create` with a stale `expected_head`, or `checkpoint.restore` against a dirty working tree |
| `128` | `LBR-AGENT-039` | `internal` | Reserved historical outcome: a removed controlled-fix path was denied at a Code-runtime tool or sandbox approval gate; no patch was applied | former `review --fix` / `investigate fix` denial |
| `128` | `LBR-AGENT-040` | `internal` | Reserved historical outcome: a removed controlled-fix path stopped without a clean patch or deterministic repair result | former invalid terminal response, later denial after a patch, or controlled-execution timeout |
| `128` | `LBR-AGENT-046` | `internal` | Realtime capture queue is full: on Redb (official release default), `capture-queue/{priority,normal,quarantine}` hit the 256 MiB total cap or 256-segment rotation cap; on SQLite (including repositories rolled back via `libra-migrate --to sqlite`), `ready/` plus `quarantine/` already hold 1024 files or 256 MiB, or `tmp/` already holds 64 in-flight files. The hook wrote no queued entry | many parallel agent hooks while the capture consumer is stopped; retry after `libra __capture-queue-drain` (Redb) or `libra __capture-spool-drain` (SQLite) stores the queue |
| `128` | `LBR-AGENT-047` | `internal` | Capture database (`.libra/private/capture.db` on SQLite or `.libra/private/capture.gen-*.redb` on Redb) stayed busy past the consumer's wait window. Queued events stay durable for the next consumer | `libra __capture-spool-drain` / `libra __capture-queue-drain` while another process holds a long capture write transaction; also `libra agent doctor` when it cannot open the busy capture database |
| `128` | `LBR-AGENT-048` | `internal` | Capture database (`.libra/private/capture.db` on SQLite or `.libra/private/capture.gen-*.redb` on Redb) was written by a newer Libra. Only the capture database is refused; queued events stay durable | `libra __capture-spool-drain` / `libra __capture-queue-drain` run by an older binary after a newer one upgraded the capture database; also `libra agent doctor` from such a binary (a damaged database is `LBR-IO-001` instead) |
| `128` | `LBR-AGENT-049` | `internal` | Another process held the realtime capture queue lock (`capture-spool/capacity.lock` on SQLite or `capture-queue/append.lock` on Redb) for the hook's whole wait window (its remaining capture budget, at most 30 seconds). The hook wrote no queued entry | many hooks publishing at once on a slow filesystem; retry the hook |
| `diag` | `LBR-AGENT-050` | `internal` | Redb capture queue recovery isolated damaged uncommitted tail or orphan segment bytes into `.libra/private/capture-queue/quarantine/`; committed frames and DB highwaters remain intact | reported by `libra agent doctor` (human `Capture queue` line and JSON `capture_queue.redb_queue.quarantine_diagnostic_code`) when `quarantine/` holds one or more isolated artifacts after a producer crash |
| `128` | `LBR-MEMORY-001` | `repo` | Memory projection is stale and refuses to answer (ADR-DM-10 fail-closed) | `libra memory status`/`list`/`show` after a commit/change advanced beyond the last rebuild; pass `--allow-stale` to read anyway |
| `128` | `LBR-MEMORY-002` | `repo` | Requested memory episode id is absent from the current window projection | `libra memory show <id>` with an unknown episode id |
| `129` | `LBR-MEMORY-003` | `cli` | Memory search query is empty, contains NUL, or exceeds query bounds (4 KiB / 256 B per term / 32 terms) | `libra memory search ""` or an oversized query |
| `128` | `LBR-MEMORY-004` | `repo` | SQLite FTS5 full-text search index is unavailable for search (`status`, `list`, `show`, and `recall` remain available) | `libra memory search <q>` on a Redb repository or when FTS5 capability is unavailable (ordinary projection writes do not create FTS and an absent index may remain absent during rebuild; maintaining an already-built FTS index requires a supported FTS5 build and transactional maintenance failure rolls back with `LBR-REPO-002`) |
| `9` | `LBR-WARN-001` | `warning` | Command completed with warnings | `--exit-code-on-warning` |

> **update-ref exit-code exception** — `src/command/update_ref.rs:107-113` stamps **every**
> `update-ref` fatal with exit code **128** (matching Git's `fatal:` convention), including
> `LBR-CLI-002` and `LBR-CLI-003`, which the table above lists as `129` for every other command
> except the documented `branch --column` + `-v` exit-128 override.
> Reproduce in a repository with one commit: `libra update-ref refs/heads/x HEAD` prints
> `Error-Code: LBR-CLI-002` and exits `128`; `libra update-ref refs/heads/x 1111111111111111111111111111111111111111`
> prints `Error-Code: LBR-CLI-003` and exits `128`. Aligning the implementation with the table
> would change an already-published exit-code contract, so the table records the exception instead.
>
> **reset pathspec-conflict and fatal exit-code exception** — `src/command/reset.rs` stamps the six Git
> `die()` pathspec option-conflict diagnostics (`options '--pathspec-from-file' and '--patch'
> cannot be used together`, `the option '--pathspec-file-nul' requires '--pathspec-from-file'`,
> `'--pathspec-from-file' and pathspec arguments cannot be used together`, `Cannot do soft reset
> with paths.`, `Cannot do hard reset with paths.`, `Cannot do <merge|keep> reset with paths.`),
> alongside `--no-auto-advance`/`--auto-advance` requires `--patch`, `-N`/`--intent-to-add` with
> non-mixed modes, invalid targets (`InvalidRevision`), empty pathspec `""` (`EmptyPathspec`),
> invalid `core.bare` (`InvalidCoreBare`), and `--end-of-options --hard`, with
> `LBR-CLI-002` / `LBR-CLI-003` and exit code **128** via `CliError::with_exit_code(128)` (matching Git's `fatal:`
> convention; unmatched pathspecs exit `0` per `GAW-02`). Per the `with_exit_code` rule above, these remain **128** under
> `LIBRA_FINE_EXIT_CODES=1` (`RS-10`, `GAW-02`).
>
> **cat-file D-type exit-code exception** — `cat-file` content/type errors that correspond to Git
> `die()` (exit `128`) use `LBR-CLI-002` with exit code **128** (instead of `129` used for U-type
> CLI usage errors). Currently covered: `invalid object type "<type>"` in `<type> <object>` mode
> (`CF-01`), the six `--batch-command` input errors (`empty command in input`, `whitespace
> before command: '<line>'`, `unknown command: '<line>'`, `info requires arguments` / `contents
> requires arguments`, `flush takes no arguments`, and `flush is only for --buffer mode`, `CF-05`),
> and invalid/unterminated batch format strings (`bad cat-file format: %(foo)` and
> `bad cat-file format: element '(objectname' does not end in ')'`, `CF-08`).
>
> **update-index exit-code exception** — `update-index` fatal errors and legacy `--cacheinfo`
> content/validation errors using `LBR-CLI-002` / `LBR-CLI-003` exit **128** (e.g.,
> `libra update-index --cacheinfo 100644 badid a.txt` prints `fatal: git update-index: --cacheinfo
> cannot add badid` with exit `128`), whereas CLI grammar errors (`--cacheinfo` with too few tokens,
> `--cacheinfo=<value>`, `-`-prefixed legacy `--cacheinfo` `<object>`/`<path>` operands, and
> `--stdin`/`--index-info` not being the last argument) exit **129** before index selection (`UX-01`).
> Pre-save null object-id refusal across stages 0–3 also uses `LBR-CLI-003` with exit **128** (e.g.,
> `libra update-index --cacheinfo 100644,0000000000000000000000000000000000000000,file` prints
> `fatal: Unable to write new index file: cache entry has null sha1: file` with a
> `--force-remove -- <path>...` recovery hint, leaving the index unchanged, `UX-02`).
> `--again=<value>` exits **129** (`LBR-CLI-002`, ``option `again' takes no value``), whereas
> `--again` empty pathspec (`LBR-CLI-003`), `--again` pathspec errors (`LBR-CLI-002`/`LBR-CLI-003`),
> `--remove --again` `stat` failures (`LBR-IO-001`), and unreadable local `HEAD` commit/tree objects
> (`LBR-REPO-002`) exit **128** with the index byte-identical (`UX-04`).
>
> **symbolic-ref exit-code exception** — `src/command/symbolic_ref.rs` stamps missing/non-symbolic
> ref reads (`ref <name> is not a symbolic ref`), dangling/non-symbolic `-d` deletions
> (`Cannot delete <name>, not a symbolic ref`, `deleting 'HEAD' is not allowed`), and
> cyclic/depth-exceeded symbolic-ref chains with `LBR-CLI-003` and exit code **128** (matching
> Git's `fatal:` convention); under `-q`/`--quiet`, missing/non-symbolic reads exit **1** (silent
> in human mode; empty stdout + structured JSON error envelope on stderr under `--json -q`,
> `SY-02`/`SY-08`).

## Stable Codes By Category

### CLI

| Stable code | Meaning |
| --- | --- |
| `LBR-CLI-001` | Unknown command |
| `LBR-CLI-002` | Invalid or missing CLI arguments |
| `LBR-CLI-003` | Invalid object, revision, pathspec, or move target |
| `LBR-ADD-001` | `libra add` matched no paths and nothing already staged |
| `LBR-MERGE-001` | Merge shortlog commit scan exceeded the maximum scan limit (100,000 commits); reduce the merge range and retry |
| `LBR-MEMORY-003` | The memory search query is empty, malformed, or exceeds the allowed limits (4 KiB total, 256 B per term, 32 terms max). |

### Repository

| Stable code | Meaning |
| --- | --- |
| `LBR-REPO-001` | Not inside a Libra repository |
| `LBR-REPO-002` | Repository metadata is corrupt or incompatible. Includes opening a repository whose `schema_versions` tip is newer than this binary (`UnsupportedFuture` — refuse before SeaORM SELECT), managed storage snapshot/restore integrity verification failures (`INTEGRITY_MISMATCH`: tampered seal, `manifest_root`, `object_map_digest`, chunk/file/loose-object OID, SQLite integrity/FK check, symlink escape, or path collision), and transactional maintenance failure of an already-built SQLite FTS5 memory index during projection write or `libra memory rebuild` (the write rolls back; pause projection writes and migration, preserve the original database and logs, verify a copy on a supported SQLite FTS5 build before retrying, and do not delete the index). **Minimum client for `ai_index_task_run.base_commit_ref` (B3-16):** Libra ≥ 0.27.1. **Minimum client for cloud `object_format` metadata restore (REL-B3-02 / B3-14):** Libra ≥ 0.28.0. |
| `LBR-REPO-003` | Repository state blocks the operation (including managed snapshot `SOURCE_UNSUPPORTED` refusals for non-empty capture spool, unresolved worktree remove intent, active merge/rebase/bisect/sequencer, external alternates, shallow boundary, special files/bits, or missing atomic snapshot boundary) |
| `LBR-WORKTREE-001` | The pagination cursor is malformed or expired; drop it and re-read the first page |
| `LBR-WORKTREE-002` | A worktree/workspace scope is corrupt or unreadable; repair it before trusting any diagnostic report |
| `LBR-MEMORY-001` | The memory projection is stale and refuses to answer (ADR-DM-10); run `libra memory rebuild` or pass `--allow-stale` |
| `LBR-MEMORY-002` | The requested memory episode id is absent from the current window projection |
| `LBR-MEMORY-004` | The SQLite FTS5 full-text search index is unavailable for this repository (`status`, `list`, `show`, and `recall` remain available). Ordinary projection writes never create FTS and an absent index may remain absent during rebuild. Maintaining an already-built FTS index requires a supported FTS5 build; transactional maintenance failures roll back and are reported as `LBR-REPO-002`. |

`config set --plaintext` refuses an existing encrypted value with `LBR-REPO-003`
(exit 128), including ASCII case fallback. Clear that ordinary key with
`config unset --all` using its stored spelling and scope, then set the new value
explicitly. A concurrent encryption-state change also rejects a stale plaintext
assignment and rolls back its configuration transaction; check the current state
before retrying. No configuration value is included in this error.

### Config

| Stable code | Meaning |
| --- | --- |
| `LBR-CONFIG-001` | Global config database schema is newer than this Libra binary supports (or a required Global/System store carries an unsupported receipt). Keep this binary, its configuration stores, and every repository exactly as they are, confirm the original install source of this binary before changing anything, then ask a trusted Libra support channel for a separately approved version change or recovery; no install command is published for this state. Never edit SQLite receipts manually. Use `--offline` / `LIBRA_READ_POLICY=offline` / `LIBRA_READ_POLICY=local` only for intentional local-only object access, not remote synchronization. Existing JSON fields remain stable; `config_scope`, `schema_ledger`, and `schema_reason` identify the issue without values or untrusted receipt names. |
| `LBR-UPGRADE-001` | The reserved upgrade settings file (`{LIBRA_HOME}/upgrade/settings.json`) is unreadable or corrupt. Keep the file and the current install exactly as they are, confirm the original install and settings source, then ask a trusted Libra support channel for a separately approved recovery; do not rewrite, regenerate, or delete the file to clear this error. Unsupported `upgrade.*` config spellings are usage errors (`LBR-CLI-002`). |
| `LBR-CLOUD-001` | Cloud backup is not configured because required D1/R2 keys are missing from both the environment and `vault.env.*`. Configure the missing keys before retrying cloud backup/restore, or use `libra cloud status` for local-only status. |

`libra config doctor --global-schema` is a read-only diagnostic, so an
unsupported/unreadable classification is a successful report, not
`LBR-CONFIG-001`. Check `data.classification` in JSON (`report_version=1`),
not only the exit code. `repair_eligible` is always false: even recognized
`2026090801` does not attest its writer. Invalid doctor arguments use
`LBR-CLI-002`. Missing WAL sidecars cause a conservative `unreadable` report
without creating them; see [the doctor contract](commands/config.md#read-only-global-schema-doctor)
for live-file race limits. Do not manually edit migration receipts.

The separate explicit `doctor --global-schema --repair --confirm <canonical-path>`
workflow uses `LBR-CLI-002` for invalid confirmation, `LBR-CONFIG-001` for
ineligible format/path/permissions or changed attestation, and `LBR-IO-002` for
lock, consistent-backup and transaction failures. Unsupported platforms reject
before repair side effects. Errors are controlled and never forward raw SQLite
schema text or configuration values. A retained `backup.sqlite` is not proof of
a committed repair: inspect verification/commit state and preserve recovery
evidence on uncertainty. See [repair recovery](commands/config.md#confirmed-legacy-global-schema-repair).

### Conflict

| Stable code | Meaning |
| --- | --- |
| `LBR-CONFLICT-001` | Unresolved conflict is present, or `revert` refused a staged index before writing (a conflicted `cherry-pick` / `cherry-pick -n` or empty replay stop exits `1`) |
| `LBR-CONFLICT-002` | Operation blocked to avoid overwriting state (including managed cloud storage server conflicts and gate/quota blocks: `SESSION_CLOSED`, `STALE_EPOCH`, `INCARNATION_CHANGED`, `BASE_CHANGED`, `RETIREMENT_PENDING`, `IDEMPOTENCY_CONFLICT`, `QUOTA_EXCEEDED`, `LIMIT_EXCEEDED`, `WRITE_CLOSED`, `DRILL_SUBJECT_DENIED`, `CAPACITY_BUSY`, `RESULT_EXPIRED`, `LEASE_EXPIRED`, `LEASE_LIMIT`, `PUT_PENDING`, `REPOSITORY_NAME_INVALID`, `REPOSITORY_NAME_TAKEN`) |
| `LBR-POLICY-001` | Branch policy (protect/archive metadata) blocked the ref update. |
| `LBR-CASE-001` | Paths that differ only by case collide on a case-insensitive filesystem. |
| `LBR-LAYER-001` | A layer overlay path collided with tracked content; a layer may only add untracked paths. |
| `LBR-OBLITERATE-001` | No payload was found for the object to obliterate. |
| `LBR-OBLITERATE-002` | The object exists only inside a packfile; v1 obliteration cannot rewrite packs. |
| `LBR-OBLITERATE-003` | Obliteration was not confirmed; it is irreversible and requires --yes. |

### Network

| Stable code | Meaning |
| --- | --- |
| `LBR-NET-001` | Remote unreachable / transport unavailable |
| `LBR-NET-002` | Protocol, negotiation, or pack failure |

### Auth

| Stable code | Meaning |
| --- | --- |
| `LBR-AUTH-001` | Missing identity, token, or credential material |
| `LBR-AUTH-002` | Remote rejected authentication or authorization; exact cause not established |

### I/O

| Stable code | Meaning |
| --- | --- |
| `LBR-IO-001` | Read/open/load failure |
| `LBR-IO-002` | Write/save/update/remove failure |

### Internal

| Stable code | Meaning |
| --- | --- |
| `LBR-INTERNAL-001` | Unexpected internal invariant failure |
| `LBR-AGENT-001` | AI agent run exceeded a configured budget dimension (tokens, tool calls, wall-clock, source calls, or cost) |
| `LBR-AGENT-002` | External `libra-agent-*` agents are disabled (`agent.external_agents.enabled` defaults to `false`) |
| `LBR-AGENT-003` | External agent binary negotiated an incompatible protocol version |
| `LBR-AGENT-004` | Method not declared in the external agent's negotiated capabilities |
| `LBR-AGENT-005` | External agent binary failed provenance revalidation (untrusted, or sha256/device/inode/mtime changed since trust) |
| `LBR-AGENT-006` | External `libra-agent-*` binary tried to impersonate a built-in agent slug |
| `LBR-AGENT-007` | External agent IO exceeded hard caps or failed redaction; output withheld fail-closed |
| `LBR-AGENT-008` | Hook envelope failed validation before checkpoint persistence |
| `LBR-AGENT-009` | Agent checkpoint store inconsistent across ref/DB/object-index |
| `LBR-AGENT-012` | External agent RPC transport failed (invoke timeout, broken pipe/unexpected exit, or malformed JSON-RPC frame); invocation withheld fail-closed |
| `LBR-AGENT-013` | Raw (un-redacted) checkpoint access/export denied without `--allow-raw`; redacted `--detail`/`--transcript` output stays available; the refusal is audited in `agent_audit_log` |
| `LBR-AGENT-014` | A `review`/`investigate` run was refused because the shared run queue is full (over `agent.max_concurrent_runs` active and the wait queue at its cap) |
| `LBR-AGENT-015` | Historical transcript belongs to another repository or conflicts with the selected provider identity |
| `LBR-AGENT-016` | Historical transcript has no single verifiable working directory |
| `LBR-AGENT-017` | Requested `libra agent` schema version is unsupported |
| `LBR-AGENT-018` | Historical import completed only partially; failed selections remain retryable |
| `LBR-AGENT-019` | Local anti-resurrection tombstone blocked historical import until an explicit audited restore |
| `LBR-AGENT-020` | Transcript source lacks a valid provider-root or trusted-export authorization proof |
| `LBR-AGENT-021` | Requested captured-agent session does not exist in this repository |
| `LBR-AGENT-022` | Another live workspace record already leases this linked worktree or directory |
| `LBR-AGENT-023` | The presented workspace lease owner/fence is stale; the lease was reclaimed or already released |
| `LBR-AGENT-024` | Bridge protocol frame failed JSON parsing |
| `LBR-AGENT-025` | Bridge request is not a valid JSON-RPC 2.0 object |
| `LBR-AGENT-026` | Bridge method is not in this build's method allowlist |
| `LBR-AGENT-027` | Bridge method params failed schema/limit validation |
| `LBR-AGENT-028` | Bridge request exceeded the v1 frame byte cap (256 KiB) and was refused; an MCP tool result over 256 KiB uses this code; an MCP read worker memory limit uses `worker_memory_limit` |
| `LBR-AGENT-029` | Bridge connection already has the maximum in-flight requests (64), or an MCP tool call exceeded the process rate limit (10 calls/s refill, burst 20) |
| `LBR-AGENT-030` | Bridge method is allowlisted but not implemented by this build |
| `LBR-AGENT-031` | Bridge protocol major mismatch; every request is refused |
| `LBR-AGENT-032` | Bridge scope conflict; a self-reported/stale scope disagrees with the trusted context |
| `LBR-AGENT-033` | Bridge payload digest conflict on a duplicate `(session_id,event_seq)` or `operation_id` |
| `LBR-AGENT-034` | Bridge redaction or payload-size validation could not be satisfied; payload refused |
| `LBR-AGENT-035` | Bridge or MCP mutating operation denied by policy, approval, quarantine, or `write_quota` |
| `LBR-AGENT-036` | Bridge request exceeded its deadline; an MCP tool result whose read exceeds 30 s uses this code |
| `LBR-AGENT-037` | Bridge internal error (DB/VCS/generic failure); an MCP read worker stopped by the Windows OS memory limit may also use this code |
| `LBR-AGENT-038` | Bridge mutation fence drifted (HEAD moved or the index/worktree is dirty); refused before any write |
| `LBR-AGENT-039` | Reserved historical controlled-fix approval denial; the removed `review --fix` / `investigate fix` paths no longer emit it |
| `LBR-AGENT-040` | Reserved historical controlled-fix failure without a clean patch or deterministic repair result; the removed paths no longer emit it |
| `LBR-AGENT-046` | Realtime capture queue is full (SQLite `capture-spool/` or Redb `capture-queue/`); the hook did not queue its event |
| `LBR-AGENT-047` | Capture database busy (`capture.db` or `capture.gen-*.redb`); queued events stay durable and are retried |
| `LBR-AGENT-048` | Capture database schema is newer than this binary; only `capture.db` / `capture.gen-*.redb` is refused |
| `LBR-AGENT-049` | Realtime capture queue lock (`capacity.lock` or `append.lock`) stayed busy for the hook's wait window; the hook did not queue its event |
| `LBR-AGENT-050` | Redb capture queue recovery isolated damaged uncommitted tail/orphan bytes in `.libra/private/capture-queue/quarantine/` (surfaced by `libra agent doctor`) |

### Unsupported

| Stable code | Meaning |
| --- | --- |
| `LBR-UNSUPPORTED-001` | Operation declined because the requested mode is intentionally unsupported in this batch (see `docs/development/commands/_compatibility.md`). Includes the ADR-MG-01 gitlink guard: a `merge`/`rebase`/`cherry-pick` whose three-way inputs record different `160000` submodule pointers is refused before any write, naming the path (`D24`). Also returned when invoking top-level `libra sparse-checkout` (refused outside the `Commands` enum under `D10` without working-tree materialization or repository writes; default exit `128` / fine exit `8`, `SC-01`) |

Reportable internal failures (`CliError::internal`, explicit
`InternalInvariant` mappings, and legacy `internal error` / `panic` /
`invariant` / `unexpected` messages) include the Libra GitHub Issues URL in
human and JSON output so users and automation have a stable report destination.

### Bisect

The `LBR-BISECT-*` codes are emitted exclusively by `libra bisect` and its
subcommands. They use existing categories (`repo` for state issues, `internal`
for run-script failures) so generic `LBR-REPO-*` / `LBR-INTERNAL-*` shell
patterns continue to match them.

| Stable code | Category | Meaning |
| --- | --- | --- |
| `LBR-BISECT-001` | `repo` | `bisect view` or `bisect run` invoked outside an active bisect session |
| `LBR-BISECT-002` | `internal` | `bisect run` command exited with code ≥ 128 or was killed by a signal |
| `LBR-BISECT-003` | `repo` | `bisect run` cannot advance because no candidate commits remain |

### Warning

| Stable code | Meaning |
| --- | --- |
| `LBR-WARN-001` | Command completed with warnings (`--exit-code-on-warning`) |

## Historical Code UI And Control Wire Codes

The Code UI and `code --control stdio` were removed in `0.23.0`. This table
records their former wire errors for interpreting archived responses and older
client integrations. They used `{ error: { code, message } }` instead of CLI
`LBR-*` stable codes; the former control JSON-RPC client exposed HTTP failures
as `-32000` with `data.status` and `data.code`. The current
`libra agent bridge --stdio` has its own `LBR-AGENT-024..038` frame errors above.

| Wire code | HTTP | Meaning |
| --- | --- | --- |
| `SESSION_BUSY` | `409` | A turn was already running, no turn existed for the requested cancel, or a fresh explicit-direct command arrived while IntentSpec revision authority was active. Exact terminal retries and matching live `commandId` retries were idempotent exceptions. A non-exact `/intent cancel` received this 409 while revision remained pending. |
| `INVALID_QUERY_PARAM` | `400` | Query or interaction-response validation failed. Oversized IntentSpec Modify notes and `/intent modify <changes>` suffixes were rejected at the 16 KiB (16,384 UTF-8 byte) limit before Claiming, Runtime admission, or workflow append, leaving revision authority pending. |
| `PHASE1_WORKSPACE_CHANGED` | `409` | Execute's exact checkout identity/content no longer matched the reviewed Plan, or Libra could not verify/recapture it. A metadata-only `workspaceWarning` could pass the exact recheck. No mutation started; the pending gate remained. Modify could regenerate for a new HEAD in the same repository, while a different repository required Cancel and a new review. |
| `PLAN_EXECUTION_NOT_AVAILABLE` | `409` | Earlier Web 409 while confirmed-plan execution was unwired. After W2-04, Network Allow queued execution instead of producing this code; older clients could still decode it. |
| `PLAN_REVISION_NOTE_REQUIRED` | `400` | The message after Plan Modify was empty or whitespace-only. Revision authority stayed pending and unconsumed until a non-empty change description or Cancel arrived. |
| `PLAN_REPAIR_RETRY_LIMIT_REACHED` | `409` | A plan-repair Continue request did not raise the exhausted automatic retry cap. Code UI/control clients could retry with a higher `maxAttempts`, supply manual revision guidance, or cancel the repair. |
| `REDACTION_FAILED` | `500` | Session, diagnostics, or SSE projection could not apply the secret redactor (empty rules or serialization failure). The former HTTP body or SSE payload omitted unredacted content. |
| `INVALID_WIRE_VERSION` | `400` | `GET /api/code/events` received a `wire` query or `Accept;libra-wire=` value other than `2`/`v2`. Wire v1 had been removed in `0.22.0`; the error named `v0.21.29` as the last release serving it. |
| `WIRE_V2_REQUIRES_DURABLE_SESSION` | `503` | SSE wire v2 was requested without a SessionStore-backed workflow hub mounted. |
| `WIRE_V2_CURSOR_AHEAD` | `409` | `?cursor=` was ahead of the durable workflow tail; clients had to drop the cursor and resync to avoid skipping live events. |
| `WIRE_V2_RESYNC_REQUIRED` | SSE `event: resync` then stream end | Transport backlog exceeded 1,024 events or 8 MiB on bootstrap or lagged catch-up. Clients had to fetch a session snapshot before reconnecting at its durable tail. |
| `WIRE_V2_REPLAY_FAILED` | `500` / SSE `event: error` | Durable workflow replay for wire v2 failed for a non-capacity reason (gap or I/O); clients could retry from a known-good cursor or use a projection checkpoint. |

## How To Use Codes

### Shell And CI

Use `exit code` for coarse branching:

```bash
if libra push; then
  echo "ok"
else
  case "$?" in
    128) echo "fatal error (check error_code for details)" ;;
    129) echo "fix CLI invocation" ;;
    9)   echo "warnings emitted" ;;
  esac
fi
```

For fine-grained classification, parse the JSON report from stderr:

```bash
output="$(libra push 2>&1)" || {
  json_line="$(printf '%s\n' "$output" | tail -n 1)"
  code="$(printf '%s\n' "$json_line" | jq -r '.error_code')"
  case "$code" in
    LBR-REPO-*)     echo "repository problem" ;;
    LBR-NET-*)      echo "network problem" ;;
    LBR-AUTH-*)     echo "auth problem" ;;
    LBR-CONFLICT-*) echo "conflict" ;;
    LBR-IO-*)       echo "I/O problem" ;;
    LBR-CLI-*)      echo "usage problem" ;;
    *)              echo "other: $code" ;;
  esac
}
```

### Agents And Wrappers

Use the final stderr JSON line for precise handling. The recommended order is:

1. Check `exit_code` to decide coarse recovery.
2. Check `error_code` to classify the exact failure family.
3. Use `message`, `hints`, and `details` to build the next user-facing prompt.

Example extraction:

```bash
stderr="$(libra add missing.txt 2>&1 >/dev/null)" || true
json_line="$(printf '%s\n' "$stderr" | tail -n 1)"
printf '%s\n' "$json_line" | jq '.error_code, .message, .hints'
```

If the wrapper runs Libra under a pseudo-terminal, export `LIBRA_ERROR_JSON=1`
to force the structured report.

### Interactive Discovery

Libra exposes the table directly through help:

```bash
libra help error-codes
```

Alias:

```bash
libra help errors
```

## JSON Schema

Every structured failure report includes:

| Field | Type | Meaning |
| --- | --- | --- |
| `ok` | `bool` | Always `false` for error reports |
| `error_code` | `string` | Stable code such as `LBR-REPO-001` |
| `category` | `string` | `cli`, `repo`, `conflict`, `network`, `auth`, `io`, `internal`, `warning` |
| `exit_code` | `number` | Shell-facing exit code |
| `severity` | `string` | `error` or `fatal` |
| `message` | `string` | User-facing error summary without prefix |
| `usage` | `string?` | Optional usage text for CLI errors |
| `hints` | `string[]` | Optional actionable hints |
| `details` | `object` | Optional structured context |

## Command-specific details

Once a release ships a `details` key, the key is part of the public contract.
Commands that populate `details` document their keys here.

### Scoped checkpoint resume

`investigate continue` and `review --checkpoint` do not add a stable code for scoped revalidation. A paused `investigate continue` whose catalog cannot be opened, queried or closed returns the existing investigate store failure without changing its saved state or input. A spec with an ordinary role mismatch, an altered or unproven closed artifact tuple, an unknown/duplicate path or a typed blob integrity failure is refused before clearing input. An exact manifest/tree artifact tuple in an old full-list spec is excluded, without a body read. Review setup deadline remains the infrastructure error; actual cancellation remains cancelled. `LBR-IO-002` is not reused for that refusal.

Scoped `review clean` / `investigate clean` preserve existing store-error mappings. Unproven own-kind terminal lifecycle, linked roots/metadata, metadata conflicts, input limits or failed I/O return the existing actionable store failure (exit 128), with no successful-removal count. Keep the run and inspect its metadata, bounded input and filesystem access before retrying. A specifically named corrupt/missing state requires a valid own terminal manifest; bulk leaves corrupt or foreign candidates alone. Input cleanup may be partial after mutation begins; error does not imply rollback. No new stable code is allocated. A proved own-kind terminal state remains cleanable when its matching manifest has no terminal marker after an interrupted state-first finalization. Identity/schema/common-field conflicts and differing non-null terminal values remain refused. Bulk qualification I/O, link or size refusals return an error; already-removed earlier runs are not rolled back. A proved own-kind terminal state also remains cleanable when its manifest is missing. A terminal review infrastructure failure may have no reviewer outcome rows while its manifest retains the requested reviewers; that supported shape is cleanable. An unparseable manifest is still refused even beside a proved terminal state: preserve the run and repair its metadata before retrying.

### `mega2 browser`

Every failure of a Mega2 HTTP request adds these keys, so automation can tell
HTTP statuses apart without parsing `message`. The stable code, message, hints
and exit code of the failure do not change. Failures before any request is
sent (an invalid URL, path or name) carry none of them.

| Key | Type | Present when | Meaning |
| --- | --- | --- | --- |
| `method` | `string` | the request was sent | `GET`, `POST` or `DELETE` |
| `route` | `string` | the request was sent | Route template such as `/api/v1/tree` or `/api/v1/tags/{name}`; never a concrete name, query or URL |
| `http_status` | `number` | a response status arrived | The status received; also set when a `2xx` body is invalid and when the connection drops while the body is read |
| `transport` | `string` | no response status arrived | `timeout`, `connect` or `request` |

Each failure carries exactly one of `http_status` and `transport`. The values
come only from fixed route templates and the status code; they never contain
the response body, `err_message`, the server URL or a token.

Interactive file previews use the same diagnostics with route `/api/v1/blob`.
Preview errors remain visible in the TUI instead of ending the session:
`LBR-NET-001` covers connection/timeout failures, `LBR-NET-002` covers invalid,
missing or oversized wire responses, `LBR-AUTH-002` covers HTTP 401/403, and
`LBR-UNSUPPORTED-001` covers binary content or text above the 256 KiB preview limit.
No new non-interactive operation or JSON payload is introduced.

### Managed cloud storage (`cloud sync --managed`, `cloud restore --managed`, `cloud delete`)

Managed repository storage commands attach `details.component = "cloud.managed"`,
`details.operation`, and (for server/protocol/integrity blocks) `details.managed_code`
without allocating new `LBR-*` stable codes:

| Stable code | Exit | Managed storage meaning |
| --- | --- | --- |
| `LBR-CONFLICT-002` | `128` | Preserves the server's exact `400`/`409`/`413`/`422`/`503` wire code in `details.managed_code` (`SESSION_CLOSED`, `STALE_EPOCH`, `INCARNATION_CHANGED`, `BASE_CHANGED`, `RETIREMENT_PENDING`, `IDEMPOTENCY_CONFLICT`, `QUOTA_EXCEEDED`, `LIMIT_EXCEEDED`, `WRITE_CLOSED`, `DRILL_SUBJECT_DENIED`, `CAPACITY_BUSY`, `RESULT_EXPIRED`, `LEASE_EXPIRED`, `LEASE_LIMIT`, `PUT_PENDING`, `REPOSITORY_NAME_INVALID`, `REPOSITORY_NAME_TAKEN`) and forwards sanitized `reason`, `scope`, and quota fields (`limit_bytes`, `used_bytes`, `reserved_bytes`) in the message. A repository name refusal (`REPOSITORY_NAME_INVALID`, `REPOSITORY_NAME_TAKEN`) also carries the `reason` of the server's answer, when it has one, in `details.reason`. |
| `LBR-NET-002` | `128` | `PROTOCOL_UNSUPPORTED` / `DIALECT_UNSUPPORTED`, unfrozen server capability (`frozen_doc_sha256: null`) on managed write sync, refused HTTP redirects, oversized JSON/error bodies, mismatched negotiate/stage responses, or discovery pagination cursor cycles / >1,024 pages. |
| `LBR-NET-001` | `128` | Transport, TLS, connect, or streaming idle timeout failures. When bounded retries are exhausted, diagnostics include only opaque `upload_id` and/or `idempotency_key` (never bearer tokens or local secret paths). |
| `LBR-REPO-002` | `128` | `INTEGRITY_MISMATCH` (including `stage_digest` or `seal` `manifest_root` mismatch, object length change during streaming PUT, or restore verification failure). |
| `LBR-AUTH-001` / `LBR-AUTH-002` | `128` | Missing, expired, or revoked website CLI login session (`LBR-AUTH-001`) versus subject role or account authorization denial (`ROLE_REQUIRED`, `FORBIDDEN`, `ACCOUNT_DISABLED`; `LBR-AUTH-002`). |
| `LBR-CLI-002` | `129` | Invalid or missing CLI flags, or missing explicit confirmation (`EXTERNAL_WRITES_NOT_CONFIRMED`, `CONFIRM_DELETE_REQUIRED`, `CONFIRM_ACTIVATE_REQUIRED`). A `--display-name` that breaks the managed repository naming rule is refused here before any capture or request, with the broken part of the rule (`length`, `characters`, `hyphen_edge` or `reserved_prefix`) in `details.reason`. |

## Architecture

The design has four layers:

1. `CliError`
   Owns stable code, exit code, hints, details, and rendering.
2. `execute_safe(...) -> CliResult<()>`
   CLI-facing command entrypoints return structured errors instead of printing ad hoc text.
3. `emit_legacy_stderr(...)`
   Compatibility bridge for legacy commands that still produce `fatal:` / `error:` strings.
4. `main`
   Exits with `err.exit_code()` and keeps success at `0`.

This lets Libra migrate incrementally without breaking the stable external contract.

## How To Change Codes

Stable codes are part of Libra's public CLI contract. Changing them requires compatibility discipline.

### Rules

1. Never reuse an existing stable code for a different failure meaning.
2. Do not change an existing code's `exit code` or `category` unless the old mapping is clearly wrong and the migration is intentional.
3. Prefer adding a new stable code over silently repurposing an existing one.
4. Keep the human-readable `message` flexible, but treat `error_code`, `category`, and `exit_code` as stable.
5. When heuristics classify legacy text, update the classifier so old code paths still map to the same stable contract.

### Required Change Steps

When adding or changing a code:

1. Update [`src/utils/error.rs`](../src/utils/error.rs):
   add the `StableErrorCode` variant, its string, category, exit-code mapping, and description.
2. Update classification:
   adjust the legacy inference helpers so old `fatal:` / `error:` messages still map correctly.
3. Update command mapping:
   when a command has a precise failure mode, set the stable code explicitly instead of relying only on heuristics.
4. Update documentation:
   keep this file and `libra help error-codes` output in sync.
5. Update tests:
   assert both human-readable stderr and parsed JSON fields.

### Compatibility Guidance

- Adding a new stable code is backward compatible if old codes keep their meaning.
- Reclassifying a failure from one existing stable code to another is externally visible and should be treated like a CLI contract change.
- If a change affects automation, wrappers, or agents, note it in release notes or migration notes.

## Testing

Integration tests run Libra with captured `stderr`, so structured mode is enabled by default.
They parse the final JSON stderr line and assert both:

- human-readable text still makes sense
- machine-readable fields are stable

Shared helpers live in [`tests/command/mod.rs`](../tests/command/mod.rs).

### SSH advertisement framing

SSH advertisement lengths `0001` through `0003`, incomplete headers (including
zero-byte EOF), and truncated payloads return `LBR-NET-002`. The fixed protocol
reason and marker are retained without captured SSH stdout/stderr.

An incomplete required discovery header has two prioritized exceptions. A recognized host-key
diagnostic with local SSH exit status 255 returns fixed verification guidance and
`LBR-NET-001`; this does not verify the remote fingerprint. A complete
`Permission denied (<method-list>)` diagnostic containing the exact `publickey`
method, direct exit status 255 and no stdout bytes returns the fixed public-key
message with `LBR-AUTH-002`. Because stderr can be forged, this code does not prove
why access was denied. All other missing advertisements remain `LBR-NET-002`, and
original SSH diagnostic text is hidden.

For at least 30 days after v0.24.1 is released and through at least the next
patch release, whichever is later, automation should accept `LBR-AUTH-002` plus
legacy `LBR-NET-001` for online `remote show`/`set-head --auto` or legacy
`LBR-NET-002` for the other affected command surfaces.

After an incomplete required header, Libra allows up to 100 milliseconds to
observe the SSH exit status, then requests termination if needed. Other read
errors request termination immediately. The status window, direct-child reap and
output collection share a two-second cleanup deadline. Protocol, typed host-trust
and public-key authentication errors take precedence over secondary cleanup warnings. Ordinary IO
and timeout errors keep their transport classification and may include a fixed
local cleanup warning. Termination can change the observed exit status. This
does not promise cleanup of arbitrary descendant processes.

Clone places targeted host-verification guidance in its structured hints. The
other command boundaries retain fixed host guidance in the message and their
existing `LBR-NET-001` network hint. Human, JSON and machine diagnostics omit raw
captured remote stderr in either case.

The `git://` discovery and object-fetch paths preserve the listed frame errors as
`LBR-NET-002`. All asynchronous readers reject non-ASCII/non-hexadecimal headers
with fixed protocol reasons. HTTP(S) discovery/advertisement framing is unchanged.

SSH output-limit failures use `LBR-NET-001`. See the command SSH authentication
and captured-diagnostics sections for the 64 KiB stderr retention limit, 16 MiB
advertisement/receive-pack limits, `BatchMode=yes` and `ssh.strictHostKeyChecking`.

### SSH host identity and diagnostic collection

SSH host identity changes retain a distinct fixed warning: the change may
indicate interception or legitimate key rotation. Verify the new fingerprint
through a trusted channel before replacing an existing known_hosts entry; do not
bypass host-key checking. Unknown and changed host keys both use LBR-NET-001,
but their fixed messages and guidance differ.

In an interactive human terminal with an effective `ask` policy
(`ssh.strictHostKeyChecking` unset or `ask`), an unknown host key enters a
Git-compatible fingerprint confirmation before the batch transport: accepting it
writes the host key to the user's OpenSSH known-hosts destination and retries,
while rejecting, EOF or a changed key fails closed at `LBR-NET-001`. JSON,
machine and non-TTY callers never prompt and never invoke `ssh-keyscan`; they
keep the existing fixed unknown-key error. Prompt bytes are built locally from
verified host-key metadata; no raw remote stderr, banner or control sequence is
rendered. Unreadable or invalid `ssh.strictHostKeyChecking` policy sources
(env / `-c` / local / global / system) fail closed before any SSH or
`ssh-keyscan` subprocess starts: storage read failures map to `LBR-IO-001` and
invalid values map to `LBR-CLI-002`, omitting raw values, secrets, and private
paths (`SHK-04`).

A stderr collection timeout does not by itself discard complete protocol output
and an observed local exit status. Non-zero exit status and primary read errors
still fail the operation. Unavailable diagnostics produce only a fixed debug
notice, without fabricated empty-stream counts or digests. Stdout collection or
process-wait failures retain their normal error handling.

For host-key discovery failures, clone uses the fixed message and separate hints.
Other command messages retain the fixed label `SSH host trust needs confirmation:`
or `SSH host identity changed:` before the guidance; neither label contains remote
stderr. Existing command-specific network hints are unchanged.

### SSH limits and host-classification boundaries

These fixed 16 MiB advertisement and receive-pack response limits apply only to
Libra's SSH transport. The HTTPS and Git transports do not impose this particular
cap. If the server provides an HTTPS endpoint, use its HTTPS remote URL when an
SSH advertisement exceeds the cap; this does not require a read-only user to
change the server's refs. Otherwise, ask the repository maintainer to reduce the
advertised ref set. The streamed fetch pack remains outside this aggregate cap.

Host-trust classification requires an incomplete first header with no stdout
bytes observed, local exit 255 and a recognized retained stderr pattern. Once
any stdout byte arrives, including a partial header, host-like stderr cannot
select host-specific guidance. Failures after a complete advertisement retain
fixed generic diagnostics. The pre-advertisement pattern remains a diagnostic
heuristic, not fingerprint verification.

A successful discovery whose child waits for a request normally incurs the full
100 ms native-exit observation window, once per discovery operation. This is
separate from the two-second direct-child cleanup budget; no benchmark or
arbitrary-descendant cleanup guarantee is implied.

### Strict pkt-line headers

A pkt-line header must contain exactly four ASCII hexadecimal digits (`0`–`9`,
`a`–`f` or `A`–`F`). Fetch streaming, `git://` advertisements and SSH advertisements
reject leading signs such as `+004`, whitespace, non-hexadecimal text and invalid
UTF-8. These failures return `LBR-NET-002` (exit 128), with fixed reasons that do
not echo the header or payload. A peer that previously sent a signed or otherwise
nonconforming header must send four hexadecimal digits before retrying.

Git discovery also preserves protocol classification for lengths `0001`–`0003`,
missing or partial required headers and truncated payloads. The same discovery
classification reaches clone, fetch, pull, ls-remote and push. Check the remote
Git service or proxy response. Their existing structured error fields remain;
push retains its own protocol hint and the other commands retain theirs.

Flush `0000`, empty-data `0004` and maximum-length `ffff` frames keep their existing
meaning. Ordinary network errors and timeouts retain their existing categories.
An empty fetch data stream before any complete pack remains a network failure;
EOF after a completed pack keeps the existing success behavior. The SSH host-trust
exception, captured-diagnostic limits and cleanup deadlines described above remain.

## Remote push rejection messages

When receive-pack reports `ng <refname> <reason>`, Libra first checks that the
refname is one of the local refs submitted for this push. A rejection for any
other ref fails with `LBR-NET-002` (exit 128) and the fixed reason
`receive-pack rejected an unexpected ref`; the unrecognized name and its reason
are not echoed. Its hint asks you to check the remote Git service or proxy.

For a recognized ref, the remote rejection remains readable. Both its name and
reason use the same sanitizer: Unicode control characters, including C0, DEL,
and C1/CSI, become literal escape text. Each displayed field is limited to 200
Unicode characters after escaping, plus `…` when truncated. An escape sequence
or UTF-8 character is never split, so the visible prefix can be shorter than 200
characters. Ordinary short rejection text is unchanged. These rules apply before
human, JSON, and machine rendering, including the decoded JSON message.

Known-ref rejection still returns `LBR-NET-002` / exit 128 with the existing branch
protection hint. JSON keeps the existing message/hints envelope; a separate
structured reason field is not introduced. Readable remote text is not a trusted
local assertion. A rejected response leaves local tracking refs unchanged; it
does not prove that the server rolled back a partial remote update. Inspect the
remote state before retrying when the server's result is uncertain.

## Empty-repository discovery framing

An HTTP(S) advertisement that declares an empty repository still has all remaining
pkt-line frames checked. A malformed header, an unsupported length 1..3, or a truncated
payload after the zero object ID returns `LBR-NET-002` (exit 128), with a fixed
reason that does not echo the remote bytes. It is no longer reported as a
successful empty response. Check the remote Git service or proxy response before
retrying. Valid empty repositories, supported SHA-1/SHA-256 advertisements,
existing command hints and structured error fields retain their behavior.


Explicit native-origin registration uses `LBR-AGENT-005` (exit 128) with a fixed actionable refusal. Keep capture partial, preserve the registry and installation, inspect the current epoch before retrying, and use a fresh reviewed private installation rather than reactivating an existing issuer. No descriptor, private key or raw child output is included in the diagnostic.


Combined OpenCode native-origin untrust also returns `LBR-AGENT-005` (exit 128) when no Libra repository is available, its repository cannot be opened, or its bounded writer, canonical registry or atomic update fails. Preserve the installation and all issuer records, inspect exporter trust and the local registry, then retry when the writer/configuration is available. Failure does not mean either half was revoked; successful idempotent untrust reports the resulting native epoch and newly revoked count. No private key, descriptor or child output is disclosed.



RG-03 opaque reasoning export: `LBR-AGENT-013` refuses missing/blank authorization or output, a malformed lowercase SHA-256, mixed `--raw`, or a platform without the owner-only file permission primitive. A `reasoning_artifact_export` denial audit is appended before checkpoint lookup. Audit persistence failure stops before any artifact body read or output. `LBR-AGENT-009` refuses invalid role/object identity/digest/declared byte length or the 32 MiB cap without reflecting payload. Undeclared selectors and destination/write/publication failures carry actionable errors; grants record attempts and remain after later failures. Libra preserves provider-encrypted bytes; it neither owns nor guesses decryption keys. No new stable error code; ordinary raw transcript action remains unchanged.

pattern unset with no match exits 5.

invalid get pattern exits 6.

config file read exit-code exception.

invalid unset pattern exits 6.

config unrecognized type exit-code exception.

get prints the last value matching the pattern.

invalid key pattern exits 6.

key without a section exits 1.

missing key get-all exits 1.

key without a section exits 1 or 2.

config set exit-code exception.

missing key unset exits 5.

scoped regexp keeps upgrade.mode fail-closed only for global.
