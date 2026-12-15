# `libra verify-commit`

Check the OpenPGP (GPG / repository vault) or SSH signature of one or more commits.

## Synopsis

```bash
libra verify-commit [OPTIONS] <COMMIT>...
```

## Description

`libra verify-commit` is a read-only plumbing command that verifies the embedded
cryptographic signature (`gpgsig` / `gpgsig-sha256`) on each specified commit.

- OpenPGP signatures are verified through `gpg.program` when configured, or via
  the repository's vault OpenPGP keys as fallback.
- SSH signatures (identified by `-----BEGIN SSH SIGNATURE-----` armor) are
  verified through `gpg.ssh.program` against `gpg.ssh.allowedSignersFile` (with
  committer-timestamp `-Overify-time` and optional `gpg.ssh.revocationFile`).
- Multiple `<COMMIT>` revisions are checked in sequence. If any commit is
  missing, unsigned, or has an invalid signature, `verify-commit` continues
  checking the remaining arguments and exits with status `1`.

Related commands: [`libra commit`](commit.md) (`-S` / `--gpg-sign`),
[`libra log`](log.md) (`--show-signature`), and [`libra show`](show.md)
(`--show-signature`).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `<COMMIT>...` | | One or more commit revisions to verify | Required |
| `--raw` | | Print raw signature verifier status lines (e.g., `[GNUPG:]` status output) to stderr instead of human-readable diagnostics (overrides `--no-raw`, last wins) | Off |
| `--no-raw` | | Print human-readable signature diagnostics instead of raw status output (overrides `--raw`, last wins) | On |
| `--verbose` | `-v` | Print the unsigned contents of each signed commit object (with `gpgsig`/`gpgsig-sha256` stripped) to stdout before validating it (overrides `--no-verbose`, last wins) | Off |
| `--no-verbose` | | Do not print commit object contents to stdout before validating (overrides `-v`/`--verbose`, last wins) | On |
| `--json` | `-J` | Emit structured JSON verification results | Off |
| `--machine` | | Emit compact single-line NDJSON output (`--json=ndjson --no-pager --color=never --quiet`) | Off |
| `--quiet` | `-q` | Suppress human-readable stdout/stderr verification output (exit code still reflects verification result) | Off |

## Examples

```bash
libra verify-commit HEAD                        # Verify the signature on HEAD
libra verify-commit --raw HEAD                  # Print raw GPG status lines to stderr
libra verify-commit -v HEAD                     # Print unsigned commit contents and verify
libra verify-commit HEAD HEAD~1                 # Verify multiple commits in sequence
libra --json verify-commit HEAD                 # Emit structured JSON verification results
```

## Human Output

By default, verifier diagnostics (such as `gpg: Good signature from ...` or
`Good "git" signature for ...`) and any verification warnings are written to
stderr. With `--raw`, raw verifier status lines (such as `[GNUPG:] GOODSIG ...`)
are written to stderr without human warnings. With `-v` / `--verbose`, the raw
unsigned commit payload is printed to stdout before each commit's diagnostics
appear on stderr.

If a revision cannot be resolved to a commit, `verify-commit` prints:

```text
error: commit '<rev>' not found.
```

## Structured Output

With `--json` or `--machine`, `verify-commit` emits a structured envelope
containing overall `verified` status and one entry per input commit:

```json
{
  "ok": true,
  "command": "verify-commit",
  "data": {
    "verified": true,
    "results": [
      {
        "input": "HEAD",
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "verified": true,
        "status": "good",
        "signer": "Alice <alice@example.com>",
        "output": "gpg: Good signature from \"Alice <alice@example.com>\"\n",
        "raw_status": "[GNUPG:] GOODSIG ...\n"
      }
    ]
  }
}
```

Per-entry fields:

- `input`: Revision string as passed on the command line.
- `commit` (optional): Full resolved commit OID (omitted when `status` is `"not_found"`).
- `verified`: Boolean indicating whether the commit signature verified cleanly.
- `status`: One of `"good"`, `"bad"`, `"unsigned"`, or `"not_found"`.
- `signer` (optional): Signer identity extracted from the verifier output when available.
- `output`: Human-readable verifier output (or the `not found` diagnostic).
- `raw_status` (optional): Raw verifier status lines (omitted when empty).
- `warnings` (optional): Array of non-fatal warning strings (omitted when empty).

When any commit fails verification, the JSON payload is still emitted to stdout
with `data.verified: false`, and the process exits with code `1`.

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Verify one or more commits | `libra verify-commit <commit>...` | `git verify-commit <commit>...` | N/A |
| Raw status output | `--raw` / `--no-raw` | `--raw` | N/A |
| Print unsigned commit payload | `-v` / `--verbose` / `--no-verbose` | `-v` / `--verbose` | N/A |
| GPG & SSH signature verification | Supported (`gpg.program`, `gpg.ssh.*`, repository vault OpenPGP fallback) | Supported | N/A |
| Custom `--format` output | Not yet exposed | `--format` | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| All commits have valid signatures | — | `0` |
| One or more commits are unsigned, have a bad signature, or are not found | — (silent exit after diagnostics/JSON) | `1` |
| No `<COMMIT>` argument supplied | `LBR-CLI-001` | `129` |
| Corrupt commit object cannot be loaded | `LBR-REPO-002` | `128` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |

## Wave AH Notes (`CSN-04`)

- **Non-UTF-8 & `encoding` header signature verification (`#762`)**: verifies signatures directly against the raw commit payload bytes, preserving `encoding <charset>` headers and non-UTF-8 messages (`TC-0792`).
