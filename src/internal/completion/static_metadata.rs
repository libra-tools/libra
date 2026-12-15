//! Static completion metadata boundary and command-tree coverage guard (CP-01 / CP-02 / CP-03).
//!
//! Supplements the single compiled `clap::Command` tree without duplicating
//! command parsing or altering accepted CLI input behavior. Every registered
//! metadata key is validated against the live compiled command tree so stale
//! or unknown keys fail closed.
//!
//! Fixed-value suggestions (CP-02) and filesystem hints (CP-03) are attached
//! ONLY to the completion command tree inside [`apply_static_metadata`]; normal
//! CLI parsing via `Cli::try_parse_from` never sees these completion-only
//! value parsers or value hints, so open-ended string arguments keep their
//! exact runtime acceptance semantics.

use std::collections::HashSet;

/// Identifies either a command node (`arg_id: None`) or a specific argument on
/// a command path (`arg_id: Some("...")`) in the compiled clap tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StaticMetadataKey {
    /// Space-separated subcommand path below the root binary (empty for root globals),
    /// e.g. `""`, `"count-objects"`, `"restore"`, `"worktree add"`, `"agent session list"`.
    pub command_path: &'static str,
    /// Clap argument ID on that command, or `None` for the command node itself.
    pub arg_id: Option<&'static str>,
}

/// Static metadata attachment applied only during completion generation.
///
/// CP-01 introduces the grammar boundary; CP-02 attaches handler-verified
/// fixed-value choices without altering CLI parsing; CP-03 attaches static
/// filesystem file/directory hints without claiming Git index-aware filtering
/// or repository object discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticMetadataHint {
    /// Confirms the command path / argument exists in the compiled grammar tree.
    Grammar,
    /// Attaches compile-time fixed value suggestions already accepted by the
    /// consuming command handler (completion-only; does not restrict CLI input).
    FixedValues(&'static [&'static str]),
    /// Attaches a filesystem file path completion hint (`clap::ValueHint::FilePath`).
    FilePath,
    /// Attaches a filesystem directory path completion hint (`clap::ValueHint::DirPath`).
    DirPath,
}

/// One static metadata registration bound to a key in the compiled clap tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticMetadataEntry {
    pub key: StaticMetadataKey,
    pub hint: StaticMetadataHint,
}

/// Validation failure emitted when a registration key does not resolve in the
/// compiled clap tree or violates a static metadata invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownRegistrationKey {
    pub command_path: String,
    pub arg_id: Option<String>,
    pub reason: String,
}

/// Summary of one public command node collected from the compiled clap tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicCommandNode {
    /// Subcommand path segments below root, e.g. `["count-objects"]` or `["worktree", "add"]`.
    pub path: Vec<String>,
    /// Publicly advertised aliases (`get_visible_aliases`).
    pub visible_aliases: Vec<String>,
    /// Non-visible (hidden) aliases declared on the command.
    pub hidden_aliases: Vec<String>,
    /// Public long flags (without leading `--`).
    pub long_flags: Vec<String>,
    /// Public short flags (single char, without leading `-`).
    pub short_flags: Vec<char>,
}

const fn node_key(command_path: &'static str) -> StaticMetadataEntry {
    StaticMetadataEntry {
        key: StaticMetadataKey {
            command_path,
            arg_id: None,
        },
        hint: StaticMetadataHint::Grammar,
    }
}

const fn arg_key(command_path: &'static str, arg_id: &'static str) -> StaticMetadataEntry {
    StaticMetadataEntry {
        key: StaticMetadataKey {
            command_path,
            arg_id: Some(arg_id),
        },
        hint: StaticMetadataHint::Grammar,
    }
}

const fn fixed_values_key(
    command_path: &'static str,
    arg_id: &'static str,
    values: &'static [&'static str],
) -> StaticMetadataEntry {
    StaticMetadataEntry {
        key: StaticMetadataKey {
            command_path,
            arg_id: Some(arg_id),
        },
        hint: StaticMetadataHint::FixedValues(values),
    }
}

const fn file_path_key(command_path: &'static str, arg_id: &'static str) -> StaticMetadataEntry {
    StaticMetadataEntry {
        key: StaticMetadataKey {
            command_path,
            arg_id: Some(arg_id),
        },
        hint: StaticMetadataHint::FilePath,
    }
}

const fn dir_path_key(command_path: &'static str, arg_id: &'static str) -> StaticMetadataEntry {
    StaticMetadataEntry {
        key: StaticMetadataKey {
            command_path,
            arg_id: Some(arg_id),
        },
        hint: StaticMetadataHint::DirPath,
    }
}

const fn metadata_key(command_path: &'static str, arg_id: &'static str) -> StaticMetadataKey {
    StaticMetadataKey {
        command_path,
        arg_id: Some(arg_id),
    }
}

/// Compile-time supported agent slugs for `agent enable` / `agent add`
/// (mirrors the AG-16 supported roster in `src/command/agent/mod.rs`).
const SUPPORTED_AGENT_SLUGS: &[&str] =
    &["claude-code", "codex", "opencode", "grok", "hermes", "pi"];

/// All known `AgentKind` CLI slugs, including uninstall-only and preview
/// channels recognized by `agent disable` / `agent remove` and
/// `agent session list --agent` (`src/internal/ai/observed_agents/adapter.rs`).
const ALL_AGENT_SLUGS: &[&str] = &[
    "claude-code",
    "cursor",
    "codex",
    "gemini",
    "opencode",
    "copilot",
    "factory-ai",
    "grok",
    "hermes",
    "pi",
];

/// Providers accepted by `libra agent import --agent` (`src/command/agent/import.rs`).
const IMPORT_AGENT_SLUGS: &[&str] = &["claude-code", "codex", "opencode", "hermes", "pi"];

/// Typed config canonicalization modes accepted by `config get/list --type`
/// (`src/command/config.rs::parse_value_type_name`).
const CONFIG_VALUE_TYPES: &[&str] = &[
    "bool",
    "int",
    "path",
    "bool-or-str",
    "bool-or-int",
    "color",
    "expiry-date",
];

/// Secret or credential-bearing parameters that MUST NOT receive enumerated
/// value suggestions (CP-02 AC3 / coverage ledger `static_disposition=secret`).
pub const SECRET_EXCLUDED_ARG_KEYS: &[StaticMetadataKey] = &[
    metadata_key("auth login", "with_token"),
    metadata_key("mega2 browser", "token"),
    metadata_key("config", "operands"),
    metadata_key("config set", "key"),
    metadata_key("config get", "key"),
    metadata_key("config unset", "key"),
    metadata_key("config import-gpg-key", "key"),
    metadata_key("config list", "ssh_keys"),
    metadata_key("config list", "gpg_keys"),
    metadata_key("metadata get", "key"),
    metadata_key("metadata set", "key"),
    metadata_key("metadata unset", "key"),
];

/// Creation-name parameters that define new identifiers and MUST NOT be
/// populated with fixed or existing-object selectors (CP-02 AC4).
pub const CREATION_NAME_ARG_KEYS: &[StaticMetadataKey] = &[
    metadata_key("init", "initial_branch"),
    metadata_key("remote add", "name"),
    metadata_key("tag", "args"),
    metadata_key("layer add", "name"),
    metadata_key("config rename-section", "new"),
];

/// Revision and free-text parameters that MUST NOT acquire path-only
/// filesystem hints (`FilePath` / `DirPath`) (CP-03 AC3).
pub const NON_PATH_EXCLUDED_ARG_KEYS: &[StaticMetadataKey] = &[
    // Revision / object selectors
    metadata_key("restore", "source"),
    metadata_key("cat-file", "objects"),
    metadata_key("rev-parse", "spec"),
    metadata_key("checkout", "branch"),
    metadata_key("cherry-pick", "commits"),
    metadata_key("show", "object"),
    metadata_key("blame", "positionals"),
    // Free-text messages & patterns
    metadata_key("commit", "message"),
    metadata_key("tag", "message"),
    metadata_key("grep", "regexp"),
    metadata_key("notes add", "message"),
    metadata_key("commit-tree", "message"),
    metadata_key("stash push", "message"),
];

/// Baseline static grammar, fixed-value, and filesystem-hint registrations
/// validated against the live compiled clap tree before script generation.
pub fn registered_static_metadata() -> &'static [StaticMetadataEntry] {
    static ENTRIES: &[StaticMetadataEntry] = &[
        // Root globals (fixed choices already enforced in `src/cli.rs` + `-C` dir hint)
        dir_path_key("", "current_dir"),
        fixed_values_key("", "json", &["pretty", "compact", "ndjson"]),
        fixed_values_key("", "color", &["auto", "never", "always"]),
        fixed_values_key("", "progress", &["json", "text", "none", "auto"]),
        arg_key("", "machine"),
        arg_key("", "quiet"),
        // Completions
        node_key("completions"),
        fixed_values_key(
            "completions",
            "shell",
            &["bash", "elvish", "fish", "powershell", "zsh"],
        ),
        arg_key("completions", "bin_name"),
        arg_key("completions", "dynamic"),
        // Core & Wave-C updated commands (CO-01/02, I669-01, GP-01/02, CSR-01/23, CP-01/02/03)
        node_key("count-objects"),
        arg_key("count-objects", "human_readable"),
        arg_key("count-objects", "verbose"),
        node_key("add"),
        file_path_key("add", "pathspec"),
        file_path_key("add", "pathspec_from_file"),
        arg_key("add", "pathspec_file_nul"),
        arg_key("add", "patch"),
        node_key("grep"),
        arg_key("grep", "regexp"),
        file_path_key("grep", "pattern_file"),
        file_path_key("grep", "pathspec"),
        arg_key("grep", "no_index"),
        arg_key("grep", "and"),
        arg_key("grep", "or"),
        arg_key("grep", "not"),
        node_key("restore"),
        arg_key("restore", "patch"),
        arg_key("restore", "source"),
        arg_key("restore", "staged"),
        arg_key("restore", "worktree"),
        file_path_key("restore", "pathspec"),
        file_path_key("restore", "pathspec_from_file"),
        fixed_values_key("restore", "conflict", &["merge", "diff3"]),
        // Fixed-value choices for Git-compatible commands (verified against handlers)
        node_key("init"),
        fixed_values_key("init", "format", &["sha1", "sha256", "blake3"]),
        fixed_values_key(
            "init",
            "ref_format",
            &["strict", "filesystem", "files", "reftable"],
        ),
        dir_path_key("init", "template-directory"),
        dir_path_key("init", "repo_directory"),
        dir_path_key("init", "separate_git_dir"),
        dir_path_key("init", "separate_libra_dir"),
        dir_path_key("init", "from_git_repository"),
        node_key("clone"),
        dir_path_key("clone", "local_path"),
        dir_path_key("clone", "separate_git_dir"),
        node_key("diff"),
        file_path_key("diff", "output"),
        file_path_key("diff", "pathspec"),
        file_path_key("diff", "after_dashdash"),
        fixed_values_key(
            "diff",
            "algorithm",
            &["myers", "myersMinimal", "patience", "histogram"],
        ),
        fixed_values_key(
            "diff",
            "word_diff",
            &["plain", "color", "porcelain", "none"],
        ),
        fixed_values_key(
            "diff",
            "color_moved",
            &["no", "default", "plain", "blocks", "zebra", "dimmed-zebra"],
        ),
        fixed_values_key(
            "diff",
            "color_moved_ws",
            &[
                "no",
                "ignore-space-at-eol",
                "ignore-space-change",
                "ignore-all-space",
                "allow-indentation-change",
            ],
        ),
        node_key("rebase"),
        fixed_values_key("rebase", "empty", &["drop", "keep"]),
        node_key("branch"),
        fixed_values_key("branch", "track", &["direct", "inherit"]),
        file_path_key("branch diff", "paths"),
        node_key("merge"),
        file_path_key("merge", "file"),
        fixed_values_key(
            "merge",
            "strategy",
            &["ort", "recursive", "resolve", "ours", "octopus"],
        ),
        node_key("status"),
        file_path_key("status", "pathspec"),
        fixed_values_key("status", "porcelain", &["v1", "v2"]),
        fixed_values_key("status", "untracked_files", &["normal", "all", "no"]),
        node_key("replace"),
        fixed_values_key("replace", "format", &["short", "medium", "long"]),
        node_key("update-index"),
        fixed_values_key("update-index", "chmod", &["+x", "-x"]),
        file_path_key("update-index", "index_file"),
        file_path_key("update-index", "paths"),
        node_key("config"),
        file_path_key("config", "file"),
        file_path_key("config import-gpg-key", "file"),
        file_path_key("config import-gpg-key", "passphrase_file"),
        fixed_values_key("config get", "value_type", CONFIG_VALUE_TYPES),
        fixed_values_key("config list", "value_type", CONFIG_VALUE_TYPES),
        fixed_values_key("config generate-gpg-key", "usage", &["signing", "encrypt"]),
        // Working tree, history, patch, archive, bundle, notes, and plumbing filesystem hints (CP-03)
        file_path_key("rm", "pathspec"),
        file_path_key("rm", "pathspec_from_file"),
        file_path_key("mv", "paths"),
        file_path_key("clean", "pathspec"),
        file_path_key("ls-files", "pathspec"),
        file_path_key("ls-files", "exclude_from"),
        file_path_key("check-ignore", "pathspec"),
        file_path_key("check-attr", "paths"),
        file_path_key("checkout", "pathspec"),
        file_path_key("reset", "pathspecs"),
        file_path_key("reset", "pathspec_from_file"),
        file_path_key("commit", "file"),
        file_path_key("commit", "template"),
        file_path_key("commit", "pathspec_from_file"),
        file_path_key("commit", "paths"),
        file_path_key("hydrate", "pathspec"),
        file_path_key("dirty", "paths"),
        file_path_key("log", "output"),
        file_path_key("show", "pathspec"),
        file_path_key("blame", "after_dash_dash"),
        file_path_key("ls-tree", "paths"),
        file_path_key("rev-list", "pathspecs"),
        dir_path_key("format-patch", "output_directory"),
        file_path_key("format-patch", "output"),
        file_path_key("format-patch", "signature_file"),
        dir_path_key("apply", "directory"),
        file_path_key("apply", "patches"),
        file_path_key("am", "patches"),
        file_path_key("mailinfo", "message"),
        file_path_key("mailinfo", "patch"),
        file_path_key("archive", "output"),
        file_path_key("archive", "add_file"),
        file_path_key("archive", "paths"),
        file_path_key("bundle create", "file"),
        file_path_key("bundle verify", "file"),
        file_path_key("bundle list-heads", "file"),
        file_path_key("bundle unbundle", "file"),
        file_path_key("notes add", "file"),
        file_path_key("notes append", "file"),
        file_path_key("notes edit", "file"),
        file_path_key("tag", "file"),
        file_path_key("merge-file", "current"),
        file_path_key("merge-file", "base"),
        file_path_key("merge-file", "other"),
        file_path_key("diff-tree", "paths"),
        file_path_key("diff-index", "paths"),
        file_path_key("diff-files", "paths"),
        file_path_key("rerere forget", "paths"),
        file_path_key("hash-object", "paths"),
        file_path_key("hash-object", "filter_path"),
        file_path_key("write-tree", "index_file"),
        file_path_key("read-tree", "index_file"),
        node_key("checkout-index"),
        file_path_key("checkout-index", "files"),
        fixed_values_key("checkout-index", "stage", &["1", "2", "3", "all"]),
        node_key("mktag"),
        node_key("merge-tree"),
        node_key("name-rev"),
        node_key("range-diff"),
        fixed_values_key(
            "range-diff",
            "diff_merges",
            &["off", "first-parent", "remerge"],
        ),
        node_key("show-branch"),
        file_path_key("commit-tree", "file"),
        file_path_key("verify-pack", "idx_files"),
        file_path_key("verify-pack", "pack"),
        file_path_key("index-pack", "pack_file"),
        file_path_key("index-pack", "index_file"),
        file_path_key("fast-import", "input"),
        file_path_key("fast-import", "file"),
        // Libra-only fixed choices, filters, filesystem hints, and compile-time agent vocabularies
        node_key("upgrade"),
        fixed_values_key("upgrade", "channel", &["stable", "beta"]),
        node_key("auth migrate"),
        fixed_values_key("auth migrate", "to", &["file", "keyring"]),
        node_key("cloud snapshot"),
        file_path_key("cloud snapshot", "output"),
        file_path_key("cloud snapshot", "atomic_source"),
        fixed_values_key("cloud snapshot", "capture_mode", &["atomic", "lock"]),
        fixed_values_key(
            "cloud snapshot",
            "profile",
            &["repository-v1", "committed-files-v1"],
        ),
        dir_path_key("cloud restore", "target"),
        node_key("maintenance run"),
        fixed_values_key(
            "maintenance run",
            "task",
            &[
                "gc",
                "loose-objects",
                "pack-refs",
                "incremental-repack",
                "commit-graph",
                "prefetch",
                "cache-evict",
            ],
        ),
        node_key("maintenance start"),
        fixed_values_key(
            "maintenance start",
            "schedule",
            &["hourly", "daily", "weekly"],
        ),
        file_path_key("layer add", "source"),
        dir_path_key("alternates add", "path"),
        dir_path_key("alternates remove", "path"),
        dir_path_key("alternates prune", "path"),
        file_path_key("deps list", "path"),
        file_path_key("deps tree", "path"),
        file_path_key("mega2 browser", "token_file"),
        file_path_key("lfs untrack", "path"),
        file_path_key("lfs locks", "path"),
        file_path_key("lfs lock", "path"),
        file_path_key("lfs unlock", "path"),
        node_key("agent"),
        fixed_values_key("agent enable", "agents", SUPPORTED_AGENT_SLUGS),
        fixed_values_key("agent add", "agents", SUPPORTED_AGENT_SLUGS),
        fixed_values_key("agent disable", "agents", ALL_AGENT_SLUGS),
        fixed_values_key("agent remove", "agents", ALL_AGENT_SLUGS),
        fixed_values_key("agent import", "agent", IMPORT_AGENT_SLUGS),
        file_path_key("agent import", "path"),
        file_path_key("agent checkpoint export", "output_path"),
        file_path_key("agent push", "token_file"),
        dir_path_key("agent rpc trust", "dir"),
        file_path_key("agent rpc trust", "native_origin_manifest"),
        file_path_key("review attach", "file"),
        file_path_key("investigate attach", "file"),
        node_key("agent session"),
        node_key("agent session list"),
        fixed_values_key("agent session list", "agent", ALL_AGENT_SLUGS),
        fixed_values_key("agent session list", "state", &["active", "stopped"]),
        // Representative nested command paths + worktree/stash directory & path hints
        node_key("worktree"),
        node_key("worktree add"),
        dir_path_key("worktree add", "path"),
        dir_path_key("worktree lock", "path"),
        dir_path_key("worktree unlock", "path"),
        dir_path_key("worktree move", "from_path"),
        dir_path_key("worktree move", "path"),
        dir_path_key("worktree remove", "path"),
        dir_path_key("worktree repair", "path"),
        dir_path_key("worktree doctor", "adopt_info_to"),
        node_key("stash"),
        node_key("stash push"),
        file_path_key("stash push", "pathspec"),
        // Feature-gated command visibility (matches `src/cli.rs` cfg gates)
        #[cfg(feature = "fastcdc")]
        node_key("media"),
        #[cfg(unix)]
        node_key("worktree umount"),
        #[cfg(unix)]
        dir_path_key("worktree umount", "path"),
    ];
    ENTRIES
}

/// Iterator over every `FixedValues` registration in [`registered_static_metadata`].
pub fn registered_fixed_value_entries()
-> impl Iterator<Item = (&'static StaticMetadataKey, &'static [&'static str])> {
    registered_static_metadata()
        .iter()
        .filter_map(|entry| match entry.hint {
            StaticMetadataHint::FixedValues(values) => Some((&entry.key, values)),
            StaticMetadataHint::Grammar
            | StaticMetadataHint::FilePath
            | StaticMetadataHint::DirPath => None,
        })
}

/// Iterator over every `FilePath` registration in [`registered_static_metadata`].
pub fn registered_file_path_entries() -> impl Iterator<Item = &'static StaticMetadataKey> {
    registered_static_metadata()
        .iter()
        .filter_map(|entry| match entry.hint {
            StaticMetadataHint::FilePath => Some(&entry.key),
            StaticMetadataHint::Grammar
            | StaticMetadataHint::FixedValues(_)
            | StaticMetadataHint::DirPath => None,
        })
}

/// Iterator over every `DirPath` registration in [`registered_static_metadata`].
pub fn registered_dir_path_entries() -> impl Iterator<Item = &'static StaticMetadataKey> {
    registered_static_metadata()
        .iter()
        .filter_map(|entry| match entry.hint {
            StaticMetadataHint::DirPath => Some(&entry.key),
            StaticMetadataHint::Grammar
            | StaticMetadataHint::FixedValues(_)
            | StaticMetadataHint::FilePath => None,
        })
}

/// Resolve a space-separated command path (empty for root) against `root`.
pub fn find_command_by_path<'a>(
    root: &'a clap::Command,
    command_path: &str,
) -> Option<&'a clap::Command> {
    let mut current = root;
    if command_path.trim().is_empty() {
        return Some(current);
    }
    for segment in command_path.split_whitespace() {
        current = current
            .get_subcommands()
            .find(|sub| sub.get_name() == segment)?;
    }
    Some(current)
}

/// Validate every static metadata registration key against the compiled
/// `clap::Command` tree. Any unknown command path, unknown argument ID,
/// empty fixed-value list, or forbidden secret/creation-name fixed-value
/// attachment fails the guard with structured diagnostics.
pub fn validate_registrations(
    root: &clap::Command,
    entries: &[StaticMetadataEntry],
) -> Result<(), Vec<UnknownRegistrationKey>> {
    let mut errors = Vec::new();
    for entry in entries {
        let Some(cmd) = find_command_by_path(root, entry.key.command_path) else {
            errors.push(UnknownRegistrationKey {
                command_path: entry.key.command_path.to_string(),
                arg_id: entry.key.arg_id.map(str::to_string),
                reason: format!("unknown command path '{}'", entry.key.command_path),
            });
            continue;
        };
        let resolved_arg = if let Some(arg_id) = entry.key.arg_id {
            let found = cmd
                .get_arguments()
                .find(|arg| arg.get_id().as_str() == arg_id);
            if found.is_none() {
                errors.push(UnknownRegistrationKey {
                    command_path: entry.key.command_path.to_string(),
                    arg_id: Some(arg_id.to_string()),
                    reason: format!(
                        "unknown argument id '{arg_id}' on command '{}'",
                        if entry.key.command_path.is_empty() {
                            "<root>"
                        } else {
                            entry.key.command_path
                        }
                    ),
                });
                continue;
            }
            found
        } else {
            None
        };
        match entry.hint {
            StaticMetadataHint::Grammar => {}
            StaticMetadataHint::FixedValues(values) => {
                if entry.key.arg_id.is_none() {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: None,
                        reason: "FixedValues hint requires an argument id".to_string(),
                    });
                }
                if values.is_empty() {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: entry.key.arg_id.map(str::to_string),
                        reason: "FixedValues hint must list at least one value".to_string(),
                    });
                }
                if SECRET_EXCLUDED_ARG_KEYS.contains(&entry.key) {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: entry.key.arg_id.map(str::to_string),
                        reason: "secret argument must not attach FixedValues suggestions"
                            .to_string(),
                    });
                }
                if CREATION_NAME_ARG_KEYS.contains(&entry.key) {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: entry.key.arg_id.map(str::to_string),
                        reason: "creation-name argument must not attach FixedValues suggestions"
                            .to_string(),
                    });
                }
            }
            StaticMetadataHint::FilePath | StaticMetadataHint::DirPath => {
                if entry.key.arg_id.is_none() {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: None,
                        reason: "filesystem path hint requires an argument id".to_string(),
                    });
                }
                if let Some(arg) = resolved_arg
                    && !arg.get_action().takes_values()
                {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: entry.key.arg_id.map(str::to_string),
                        reason: "boolean/non-value flag must not attach filesystem path hint"
                            .to_string(),
                    });
                }
                if SECRET_EXCLUDED_ARG_KEYS.contains(&entry.key) {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: entry.key.arg_id.map(str::to_string),
                        reason: "secret argument must not attach filesystem path hint".to_string(),
                    });
                }
                if NON_PATH_EXCLUDED_ARG_KEYS.contains(&entry.key) {
                    errors.push(UnknownRegistrationKey {
                        command_path: entry.key.command_path.to_string(),
                        arg_id: entry.key.arg_id.map(str::to_string),
                        reason:
                            "revision/free-text argument must not acquire path-only filesystem hint"
                                .to_string(),
                    });
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

pub(crate) fn mutate_command_by_path<F>(
    cmd: clap::Command,
    segments: &[&str],
    f: F,
) -> clap::Command
where
    F: FnOnce(clap::Command) -> clap::Command,
{
    match segments {
        [] => f(cmd),
        [head, tail @ ..] => cmd.mut_subcommand(*head, |sub| mutate_command_by_path(sub, tail, f)),
    }
}

pub(crate) fn mutate_arg_in_place<F>(cmd: clap::Command, arg_id: &str, mut f: F) -> clap::Command
where
    F: FnMut(clap::Arg) -> clap::Arg,
{
    // Use `mut_args` instead of `mut_arg` so positional argument ordering
    // (e.g. `diff`'s `pathspec` before `after_dashdash` with `last = true`)
    // is preserved verbatim.
    cmd.mut_args(|arg| {
        if arg.get_id().as_str() == arg_id {
            f(arg)
        } else {
            arg
        }
    })
}

/// Validate and attach static completion metadata (grammar, completion-only
/// fixed-value choices, and static filesystem hints) to `cmd` without altering
/// runtime CLI parsing semantics.
pub fn apply_static_metadata(
    mut cmd: clap::Command,
) -> Result<clap::Command, Vec<UnknownRegistrationKey>> {
    let entries = registered_static_metadata();
    validate_registrations(&cmd, entries)?;

    for entry in entries {
        let Some(arg_id) = entry.key.arg_id else {
            continue;
        };
        match entry.hint {
            StaticMetadataHint::Grammar => {}
            StaticMetadataHint::FixedValues(values) => {
                let segments: Vec<&str> = entry.key.command_path.split_whitespace().collect();
                cmd = mutate_command_by_path(cmd, &segments, |sub| {
                    mutate_arg_in_place(sub, arg_id, |arg| {
                        arg.value_parser(clap::builder::PossibleValuesParser::new(values))
                    })
                });
            }
            StaticMetadataHint::FilePath => {
                let segments: Vec<&str> = entry.key.command_path.split_whitespace().collect();
                cmd = mutate_command_by_path(cmd, &segments, |sub| {
                    mutate_arg_in_place(sub, arg_id, |arg| {
                        arg.value_hint(clap::ValueHint::FilePath)
                    })
                });
            }
            StaticMetadataHint::DirPath => {
                let segments: Vec<&str> = entry.key.command_path.split_whitespace().collect();
                cmd = mutate_command_by_path(cmd, &segments, |sub| {
                    mutate_arg_in_place(sub, arg_id, |arg| arg.value_hint(clap::ValueHint::DirPath))
                });
            }
        }
    }

    Ok(cmd)
}

/// Collect every non-hidden public command node (including nested subcommands)
/// from the compiled clap tree.
pub fn collect_public_command_nodes(root: &clap::Command) -> Vec<PublicCommandNode> {
    let mut out = Vec::new();
    let mut prefix = Vec::new();
    collect_recursive(root, &mut prefix, &mut out);
    out
}

fn collect_recursive(
    cmd: &clap::Command,
    prefix: &mut Vec<String>,
    out: &mut Vec<PublicCommandNode>,
) {
    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() {
            continue;
        }
        let name = sub.get_name().to_string();
        if name == "help" {
            continue;
        }
        prefix.push(name);

        let visible_aliases: Vec<String> = sub.get_visible_aliases().map(str::to_string).collect();
        let visible_set: HashSet<&str> = visible_aliases.iter().map(String::as_str).collect();
        let hidden_aliases: Vec<String> = sub
            .get_all_aliases()
            .filter(|alias| !visible_set.contains(*alias))
            .map(str::to_string)
            .collect();

        let mut long_flags = Vec::new();
        let mut short_flags = Vec::new();
        for arg in sub.get_arguments() {
            if arg.is_hide_set() {
                continue;
            }
            if let Some(long) = arg.get_long() {
                long_flags.push(long.to_string());
            }
            for alias in arg.get_visible_aliases().unwrap_or_default() {
                long_flags.push(alias.to_string());
            }
            if let Some(short) = arg.get_short() {
                short_flags.push(short);
            }
            for alias in arg.get_visible_short_aliases().unwrap_or_default() {
                short_flags.push(alias);
            }
        }

        out.push(PublicCommandNode {
            path: prefix.clone(),
            visible_aliases,
            hidden_aliases,
            long_flags,
            short_flags,
        });

        collect_recursive(sub, prefix, out);
        prefix.pop();
    }
}

/// Collect every non-hidden root-level global long flag (without leading `--`).
pub fn collect_public_global_long_flags(root: &clap::Command) -> Vec<String> {
    let mut out = Vec::new();
    for arg in root.get_arguments() {
        if arg.is_hide_set() {
            continue;
        }
        if let Some(long) = arg.get_long() {
            out.push(long.to_string());
        }
        for alias in arg.get_visible_aliases().unwrap_or_default() {
            out.push(alias.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_registrations_accepts_live_cli_tree() {
        let root = crate::cli::build_cli_command();
        validate_registrations(&root, registered_static_metadata())
            .expect("all registered static completion metadata keys must match live CLI tree");
    }

    #[test]
    fn validate_registrations_rejects_unknown_command_key() {
        let root = crate::cli::build_cli_command();
        let bogus = [node_key("nonexistent-subcommand-xyz")];
        let errs = validate_registrations(&root, &bogus)
            .expect_err("unknown command path must fail the coverage guard");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].command_path, "nonexistent-subcommand-xyz");
    }

    #[test]
    fn validate_registrations_rejects_unknown_arg_key() {
        let root = crate::cli::build_cli_command();
        let bogus = [arg_key("restore", "nonexistent_flag_xyz")];
        let errs = validate_registrations(&root, &bogus)
            .expect_err("unknown arg id must fail the coverage guard");
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].command_path, "restore");
        assert_eq!(errs[0].arg_id.as_deref(), Some("nonexistent_flag_xyz"));
    }

    #[test]
    fn validate_registrations_rejects_secret_fixed_values() {
        let root = crate::cli::build_cli_command();
        let bogus = [fixed_values_key("mega2 browser", "token", &["leaked"])];
        let errs = validate_registrations(&root, &bogus)
            .expect_err("secret args must never attach FixedValues");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].reason.contains("secret"));
    }

    #[test]
    fn validate_registrations_rejects_creation_name_fixed_values() {
        let root = crate::cli::build_cli_command();
        let bogus = [fixed_values_key("tag", "args", &["v1.0.0"])];
        let errs = validate_registrations(&root, &bogus)
            .expect_err("creation-name args must never attach FixedValues");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].reason.contains("creation-name"));
    }

    #[test]
    fn apply_static_metadata_attaches_all_fixed_values_without_mutating_raw_cli() {
        let raw = crate::cli::build_cli_command();
        let prepared =
            apply_static_metadata(crate::cli::build_cli_command()).expect("apply metadata");

        for (key, expected_values) in registered_fixed_value_entries() {
            let arg_id = key.arg_id.expect("fixed value entry has arg_id");
            let sub = find_command_by_path(&prepared, key.command_path)
                .expect("command path exists in prepared tree");
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .expect("arg exists in prepared command");
            let actual: Vec<String> = arg
                .get_possible_values()
                .into_iter()
                .map(|pv| pv.get_name().to_string())
                .collect();
            let expected: Vec<String> = expected_values.iter().map(|v| (*v).to_string()).collect();
            assert_eq!(
                actual, expected,
                "fixed values mismatch for {:?} on `{}`",
                arg_id, key.command_path
            );
        }

        // Open-ended parameters retain unrestricted parsing on the live CLI command.
        raw.clone()
            .try_get_matches_from(["libra", "init", "--object-format", "SHA256"])
            .expect("live CLI must still accept uppercase/open object-format strings");
        raw.clone()
            .try_get_matches_from(["libra", "agent", "enable", "--agent", "claude"])
            .expect("live CLI must still accept agent slug aliases");
        raw.clone()
            .try_get_matches_from([
                "libra",
                "agent",
                "session",
                "list",
                "--state",
                "custom-state",
            ])
            .expect("live CLI must still accept arbitrary --state filter strings");
        raw.clone()
            .try_get_matches_from(["libra", "diff", "--color-moved=dimmed_zebra"])
            .expect("live CLI must still accept dimmed_zebra alias");
    }

    #[test]
    fn secret_and_creation_name_args_have_no_possible_values() {
        let prepared =
            apply_static_metadata(crate::cli::build_cli_command()).expect("apply metadata");

        for key in SECRET_EXCLUDED_ARG_KEYS
            .iter()
            .chain(CREATION_NAME_ARG_KEYS.iter())
        {
            let arg_id = key.arg_id.expect("excluded key has arg_id");
            let sub = find_command_by_path(&prepared, key.command_path).unwrap_or_else(|| {
                panic!(
                    "excluded command path `{}` should exist in live CLI",
                    key.command_path
                )
            });
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .unwrap_or_else(|| {
                    panic!(
                        "excluded arg `{arg_id}` should exist on `{}`",
                        key.command_path
                    )
                });
            assert!(
                !arg.get_action().takes_values() || arg.get_possible_values().is_empty(),
                "excluded value-taking arg `{arg_id}` on `{}` must have no enumerated suggestions",
                key.command_path
            );
        }
    }

    #[test]
    fn public_command_nodes_cover_new_and_updated_commands() {
        let root = crate::cli::build_cli_command();
        let nodes = collect_public_command_nodes(&root);
        let find = |path: &[&str]| {
            nodes
                .iter()
                .find(|n| n.path.iter().map(String::as_str).eq(path.iter().copied()))
        };

        let count_objects = find(&["count-objects"]).expect("count-objects node");
        assert!(count_objects.long_flags.contains(&"verbose".to_string()));
        assert!(
            count_objects
                .long_flags
                .contains(&"human-readable".to_string())
        );

        let restore = find(&["restore"]).expect("restore node");
        assert!(restore.long_flags.contains(&"patch".to_string()));
        assert!(restore.long_flags.contains(&"conflict".to_string()));
        assert!(restore.short_flags.contains(&'p'));

        let add = find(&["add"]).expect("add node");
        assert!(add.long_flags.contains(&"pathspec-from-file".to_string()));

        let grep = find(&["grep"]).expect("grep node");
        assert!(grep.long_flags.contains(&"regexp".to_string()));
        assert!(grep.long_flags.contains(&"and".to_string()));
        assert!(grep.long_flags.contains(&"or".to_string()));
        assert!(grep.long_flags.contains(&"not".to_string()));
    }

    #[test]
    fn validate_registrations_rejects_path_hint_on_boolean_and_non_path_args() {
        let root = crate::cli::build_cli_command();

        let bool_hint = [file_path_key("add", "pathspec_file_nul")];
        let errs = validate_registrations(&root, &bool_hint)
            .expect_err("boolean flag must not accept FilePath hint");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].reason.contains("boolean/non-value"));

        let rev_hint = [file_path_key("restore", "source")];
        let errs = validate_registrations(&root, &rev_hint)
            .expect_err("revision arg must not accept FilePath hint");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].reason.contains("revision/free-text"));

        let freetext_hint = [dir_path_key("commit", "message")];
        let errs = validate_registrations(&root, &freetext_hint)
            .expect_err("free-text arg must not accept DirPath hint");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].reason.contains("revision/free-text"));
    }

    #[test]
    fn apply_static_metadata_attaches_file_and_dir_hints_only_to_classified_args() {
        let raw = crate::cli::build_cli_command();
        let prepared =
            apply_static_metadata(crate::cli::build_cli_command()).expect("apply metadata");

        for key in registered_file_path_entries() {
            let arg_id = key.arg_id.expect("file path entry has arg_id");
            let sub = find_command_by_path(&prepared, key.command_path)
                .expect("command path exists in prepared tree");
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .expect("arg exists in prepared command");
            assert_eq!(
                arg.get_value_hint(),
                clap::ValueHint::FilePath,
                "expected FilePath hint on `{}` / `{arg_id}`",
                key.command_path
            );
        }

        for key in registered_dir_path_entries() {
            let arg_id = key.arg_id.expect("dir path entry has arg_id");
            let sub = find_command_by_path(&prepared, key.command_path)
                .expect("command path exists in prepared tree");
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .expect("arg exists in prepared command");
            assert_eq!(
                arg.get_value_hint(),
                clap::ValueHint::DirPath,
                "expected DirPath hint on `{}` / `{arg_id}`",
                key.command_path
            );
        }

        for key in NON_PATH_EXCLUDED_ARG_KEYS {
            let arg_id = key.arg_id.expect("non-path excluded key has arg_id");
            let sub = find_command_by_path(&prepared, key.command_path).unwrap_or_else(|| {
                panic!(
                    "non-path excluded command `{}` must exist in live CLI",
                    key.command_path
                )
            });
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .unwrap_or_else(|| {
                    panic!(
                        "non-path excluded arg `{arg_id}` must exist on `{}`",
                        key.command_path
                    )
                });
            assert!(
                !matches!(
                    arg.get_value_hint(),
                    clap::ValueHint::FilePath | clap::ValueHint::DirPath | clap::ValueHint::AnyPath
                ),
                "revision/free-text arg `{arg_id}` on `{}` must not acquire path-only hint",
                key.command_path
            );
        }

        // Raw CLI tree must remain unmutated, and prepared tree must pass clap's
        // full structural debug assertions (preserving positional arg order).
        prepared.debug_assert();
        let raw_add = find_command_by_path(&raw, "add").expect("add");
        let raw_arg = raw_add
            .get_arguments()
            .find(|a| a.get_id().as_str() == "pathspec_from_file")
            .expect("pathspec_from_file");
        assert_eq!(raw_arg.get_value_hint(), clap::ValueHint::Unknown);
    }
}
