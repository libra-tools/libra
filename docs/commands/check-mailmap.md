# `libra check-mailmap`

Resolve `Name <email>` contacts through the repository `.mailmap` — a focused
subset of `git check-mailmap`.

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
outputs `<  bugs@company.xx  >`). Each parsed contact is looked up in the
worktree's `.mailmap` and formatted as `Name <email>` (or `<email>` when the
name is empty); unmatched contacts are still formatted by those rules. Names
and emails compare ASCII case-insensitively, and the same resolver is used by
`libra shortlog`.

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
| `128` | Not inside a repository, or no contacts without --stdin. |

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

Mailmap sources: the worktree `.mailmap` is read first, then the file named by
`mailmap.file` (a path relative to the worktree root; entries from it override
the worktree file). `mailmap.blob` is not yet honoured, and the resolver is not
yet wired into `log` / `blame` author display — that integration is a documented
follow-up.
