//! Static completion metadata boundary and command-tree coverage guard (CP-01 / CP-02).
//!
//! Supplements the single compiled `clap::Command` tree without duplicating
//! command parsing or altering accepted CLI input behavior. Every registered
//! metadata key is validated against the live compiled command tree so stale
//! or unknown keys fail closed.
//!
//! Fixed-value suggestions (CP-02) are attached ONLY to the completion command
//! tree inside [`apply_static_metadata`]; normal CLI parsing via
//! `Cli::try_parse_from` never sees these completion-only value parsers, so
//! open-ended string arguments keep their exact runtime acceptance semantics.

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
/// fixed-value choices without altering CLI parsing; CP-03 will extend this
/// enum with filesystem hints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticMetadataHint {
    /// Confirms the command path / argument exists in the compiled grammar tree.
    Grammar,
    /// Attaches compile-time fixed value suggestions already accepted by the
    /// consuming command handler (completion-only; does not restrict CLI input).
    FixedValues(&'static [&'static str]),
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
    metadata_key("tag", "name"),
    metadata_key("layer add", "name"),
    metadata_key("config rename-section", "new"),
];

/// Baseline static grammar and fixed-value registrations validated against the
/// live compiled clap tree before script generation.
pub fn registered_static_metadata() -> &'static [StaticMetadataEntry] {
    static ENTRIES: &[StaticMetadataEntry] = &[
        // Root globals (fixed choices already enforced in `src/cli.rs`)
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
        // Core & Wave-C updated commands (CO-01/02, I669-01, GP-01/02, CSR-01/23, CP-01/02)
        node_key("count-objects"),
        arg_key("count-objects", "human_readable"),
        arg_key("count-objects", "verbose"),
        node_key("add"),
        arg_key("add", "pathspec_from_file"),
        arg_key("add", "pathspec_file_nul"),
        arg_key("add", "patch"),
        node_key("grep"),
        arg_key("grep", "regexp"),
        arg_key("grep", "pattern_file"),
        arg_key("grep", "no_index"),
        arg_key("grep", "and"),
        arg_key("grep", "or"),
        arg_key("grep", "not"),
        node_key("restore"),
        arg_key("restore", "patch"),
        arg_key("restore", "source"),
        arg_key("restore", "staged"),
        arg_key("restore", "worktree"),
        arg_key("restore", "pathspec_from_file"),
        fixed_values_key("restore", "conflict", &["merge", "diff3"]),
        // Fixed-value choices for Git-compatible commands (verified against handlers)
        node_key("init"),
        fixed_values_key("init", "format", &["sha1", "sha256", "blake3"]),
        fixed_values_key("init", "ref_format", &["strict", "filesystem"]),
        node_key("diff"),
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
        node_key("merge"),
        fixed_values_key(
            "merge",
            "strategy",
            &["ort", "recursive", "resolve", "ours", "octopus"],
        ),
        node_key("status"),
        fixed_values_key("status", "porcelain", &["v1", "v2"]),
        fixed_values_key("status", "untracked_files", &["normal", "all", "no"]),
        node_key("replace"),
        fixed_values_key("replace", "format", &["short", "medium", "long"]),
        node_key("update-index"),
        fixed_values_key("update-index", "chmod", &["+x", "-x"]),
        node_key("config"),
        fixed_values_key("config get", "value_type", CONFIG_VALUE_TYPES),
        fixed_values_key("config list", "value_type", CONFIG_VALUE_TYPES),
        fixed_values_key("config generate-gpg-key", "usage", &["signing", "encrypt"]),
        // Libra-only fixed choices, filters, and compile-time agent vocabularies
        node_key("upgrade"),
        fixed_values_key("upgrade", "channel", &["stable", "beta"]),
        node_key("auth migrate"),
        fixed_values_key("auth migrate", "to", &["file", "keyring"]),
        node_key("cloud snapshot"),
        fixed_values_key("cloud snapshot", "capture_mode", &["atomic", "lock"]),
        fixed_values_key(
            "cloud snapshot",
            "profile",
            &["repository-v1", "committed-files-v1"],
        ),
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
        node_key("agent"),
        fixed_values_key("agent enable", "agents", SUPPORTED_AGENT_SLUGS),
        fixed_values_key("agent add", "agents", SUPPORTED_AGENT_SLUGS),
        fixed_values_key("agent disable", "agents", ALL_AGENT_SLUGS),
        fixed_values_key("agent remove", "agents", ALL_AGENT_SLUGS),
        fixed_values_key("agent import", "agent", IMPORT_AGENT_SLUGS),
        node_key("agent session"),
        node_key("agent session list"),
        fixed_values_key("agent session list", "agent", ALL_AGENT_SLUGS),
        fixed_values_key("agent session list", "state", &["active", "stopped"]),
        // Representative nested command paths
        node_key("worktree"),
        node_key("worktree add"),
        node_key("stash"),
        node_key("stash push"),
        // Feature-gated command visibility (matches `src/cli.rs` cfg gates)
        #[cfg(feature = "fastcdc")]
        node_key("media"),
        #[cfg(unix)]
        node_key("worktree umount"),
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
            StaticMetadataHint::Grammar => None,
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
        if let Some(arg_id) = entry.key.arg_id {
            let exists = cmd
                .get_arguments()
                .any(|arg| arg.get_id().as_str() == arg_id);
            if !exists {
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
        }
        if let StaticMetadataHint::FixedValues(values) = entry.hint {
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
                    reason: "secret argument must not attach FixedValues suggestions".to_string(),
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
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn mutate_command_by_path<F>(cmd: clap::Command, segments: &[&str], f: F) -> clap::Command
where
    F: FnOnce(clap::Command) -> clap::Command,
{
    match segments {
        [] => f(cmd),
        [head, tail @ ..] => cmd.mut_subcommand(*head, |sub| mutate_command_by_path(sub, tail, f)),
    }
}

/// Validate and attach static completion metadata (grammar + completion-only
/// fixed-value choices) to `cmd` without altering runtime CLI parsing semantics.
pub fn apply_static_metadata(
    mut cmd: clap::Command,
) -> Result<clap::Command, Vec<UnknownRegistrationKey>> {
    let entries = registered_static_metadata();
    validate_registrations(&cmd, entries)?;

    for entry in entries {
        if let StaticMetadataHint::FixedValues(values) = entry.hint
            && let Some(arg_id) = entry.key.arg_id
        {
            let segments: Vec<&str> = entry.key.command_path.split_whitespace().collect();
            cmd = mutate_command_by_path(cmd, &segments, |sub| {
                sub.mut_arg(arg_id, |arg| {
                    arg.value_parser(clap::builder::PossibleValuesParser::new(values))
                })
            });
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
        let bogus = [fixed_values_key("tag", "name", &["v1.0.0"])];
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
}
