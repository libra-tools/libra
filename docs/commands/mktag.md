# `libra mktag`

Create a tag object with extra validation (`git mktag`).

## Synopsis

```bash
libra mktag [OPTIONS]
```

## Description

`libra mktag` reads raw tag object text from standard input (capped at `16 MiB`), validates the tag header structure and (by default under `--strict`) checks Git fsck rules and the target object, writes the resulting `tag` object verbatim into the repository object store, and prints its object ID to stdout.

- Under `--strict` (default), enforces framing (`object <oid>`, `type <commit|tree|blob|tag>`, `tag <name>`, NUL-free headers, body separation), validates tag names via `git check-ref-format`, validates `tagger <ident>` headers and timestamps (`fsck_ident`), rejects unexpected extra headers, and verifies that the target object exists in the repository object store with a matching declared type.
- Under `--no-strict`, preserves core framing checks while disabling strict `fsck` ident/tag-name checks and target object existence/type verification (emitting a stderr warning unless `-q`/`--quiet` is active), enabling replace/lenient tag workflows (for example `t6050-replace`).
- `--strict` and `--no-strict` override each other on a last-one-wins basis.
- Preserves raw payload bytes verbatim so the resulting object ID matches stock `git mktag` across SHA-1, SHA-256, and BLAKE3 repositories and across both SQLite and Redb backends.

Related commands: [`libra tag`](tag.md), [`libra hash-object`](hash-object.md), and [`libra verify-commit`](verify-commit.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `--strict` | | Enable strict validation of tag headers and target object | On (default) |
| `--no-strict` | | Disable strict fsck header and target object existence/type checks | Off |
| `-q, --quiet` | `-q` | Suppress standard stdout output; keep warnings/errors on stderr | Off |
| `--json` | `-J` | Emit structured JSON envelope to stdout (`pretty`, `compact`, `ndjson`) | Off |
| `--machine` | | Strict machine NDJSON mode (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
# Validate and store a tag object from stdin
libra mktag < tag.txt

# Bypass strict fsck and target checks
libra mktag --no-strict < tag.txt

# Last flag wins when toggling strictness
libra mktag --no-strict --strict < tag.txt

# Emit structured JSON with the created tag object ID
libra --json mktag < tag.txt
```

## Structured Output

With `--json` or `--machine`:

```json
{
  "ok": true,
  "command": "mktag",
  "data": {
    "tag": "d6602ec5194c87b0fc87103ca4d67251c76f233a"
  }
}
```

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Read raw tag object from stdin & write OID | `libra mktag` | `git mktag` | N/A |
| `--strict` (default) fsck + target validation | Supported | Supported | N/A |
| `--no-strict` lenient creation (`t6050-replace`) | Supported | Supported | N/A |
| Verbatim byte hashing across SHA-1/SHA-256 | Supported (+ BLAKE3) | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Tag object validated and written | — | `0` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Malformed header framing or strict `fsck` / `tagger` / tag-name rejection | `LBR-CLI-002` | `128` |
| Target object does not exist in strict mode | `LBR-CLI-003` | `128` |
| Target object type mismatch or corrupt object | `LBR-REPO-002` | `128` |
| Standard input read failure or input exceeds 16 MiB | `LBR-IO-001` | `128` |
| Failed to store tag object | `LBR-IO-002` | `128` |
