# `libra check-mailmap`

Resolve `Name <email>` contacts through repository mailmap sources (`.mailmap`,
`mailmap.blob`, and `mailmap.file`) — a focused subset of `git check-mailmap`.

## Synopsis

```
libra check-mailmap [--stdin] [<contact>...]
```

## Description

check-mailmap --stdin resolves positional contacts before stdin lines.
bare email contacts are resolved from arguments and standard input.
With --stdin, empty input and no positional contacts exits 0 without output.

For each contact passed as positional arguments and, when `--stdin` is set,
each `\n`-delimited line from stdin (including blank lines), `check-mailmap`
parses the contact using Git's rules: if `<` is followed by `>`, the name is
the text before the first `<` with trailing whitespace trimmed (leading
whitespace preserved) and the email is the verbatim text between `<` and the
first following `>`; otherwise the name is empty and the entire input is treated
verbatim as the email (without trimming). No contact is rejected as invalid
(for example, `<>` and blank stdin lines output `<>`, `no email here` outputs
`<no email here>`, `Foo <bar` outputs `<Foo <bar>`, and `  bugs@company.xx  `
outputs `<  bugs@company.xx  >`). Each parsed contact is looked up across the
repository mailmap sources (`.mailmap`, `mailmap.blob`, and `mailmap.file`) and
formatted as `Name <email>` (or `<email>` when the name is empty); unmatched
contacts are still formatted by those rules. Names and emails compare ASCII
case-insensitively, and the same repository mailmap loader is shared with
`libra cat-file --use-mailmap` (with `libra shortlog` sharing the resolver).

`.mailmap` lines take the usual Git forms:

```
Proper Name <proper@example.com>
<proper@example.com> <commit@example.com>
Proper Name <proper@example.com> <commit@example.com>
Proper Name <proper@example.com> Commit Name <commit@example.com>
```

A `(name, email)` rule (with a commit name) takes precedence over an
email-only rule for the same email, matching Git. Comments (`#`) and blank lines
are ignored.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `<contact>...` | Contacts to resolve (`Name <email>` or bare email). | `libra check-mailmap 'Bob <bob@old>'` |
| `--stdin` | Read additional contacts (one `\n`-delimited line per contact, including blank lines) from stdin after resolving any positional contacts. | `… \| libra check-mailmap --stdin` |
| `--json` / `--machine` | Structured output: `{ contacts: [...] }`. | `libra --json check-mailmap 'B <b@x>'` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Resolved contacts were printed (or `--stdin` received empty input with no positional contacts). |
| `128` | Not inside a repository, no contacts without `--stdin`, config read error, or invalid/unreadable configured `mailmap.blob` / `mailmap.file` / `.mailmap`. |

## Examples

```bash
echo 'Old Name <old@example.com>' | libra check-mailmap --stdin
libra check-mailmap 'Old Name <old@example.com>' 'Other <other@example.com>'
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Resolve a contact | `libra check-mailmap '<c>'` | `git check-mailmap '<c>'` |
| From stdin | `libra check-mailmap --stdin` | `git check-mailmap --stdin` |

Mailmap sources and precedence (matching Git):

1. Worktree `.mailmap` (when not bare and present) is read first.
2. `mailmap.blob` is read next (defaulting to `HEAD:.mailmap` in bare
   repositories when `mailmap.blob` is unset); entries from it override the
   worktree `.mailmap`.
3. `mailmap.file` is read last (paths relative to the worktree root or
   `~`-expanded); entries from it override both `.mailmap` and `mailmap.blob`.

Error handling: configuration read errors for `mailmap.blob` or `mailmap.file`
fail with exit code `128`. When `mailmap.blob` is explicitly configured
(non-empty), object-resolution failures, missing or non-blob objects, blobs
exceeding the 4 MiB limit, and storage read errors fail closed with exit code
`128` instead of silently returning incomplete mappings. In bare repositories
where `mailmap.blob` is unset, an absent implicit `HEAD:.mailmap` is ignored
silently, matching Git.

The mailmap resolver is wired into `libra check-mailmap`,
`libra cat-file --use-mailmap` / `--mailmap`, and `libra shortlog`; wiring it
into `log` / `blame` author display remains a documented follow-up.
