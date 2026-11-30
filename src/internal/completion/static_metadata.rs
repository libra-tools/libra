//! Static completion metadata boundary and command-tree coverage guard (CP-01).
//!
//! Supplements the single compiled `clap::Command` tree without duplicating
//! command parsing or altering accepted CLI input behavior. Every registered
//! metadata key is validated against the live compiled command tree so stale
//! or unknown keys fail closed.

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
/// CP-01 introduces the grammar boundary; CP-02 and CP-03 extend this enum
/// with fixed-value choices and filesystem hints without changing CLI parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticMetadataHint {
    /// Confirms the command path / argument exists in the compiled grammar tree.
    Grammar,
}

/// One static metadata registration bound to a key in the compiled clap tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticMetadataEntry {
    pub key: StaticMetadataKey,
    pub hint: StaticMetadataHint,
}

/// Validation failure emitted when a registration key does not resolve in the
/// compiled clap tree.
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

/// Baseline static grammar registrations validated against the live compiled
/// clap tree before script generation.
pub fn registered_static_metadata() -> &'static [StaticMetadataEntry] {
    static ENTRIES: &[StaticMetadataEntry] = &[
        // Root globals
        arg_key("", "json"),
        arg_key("", "machine"),
        arg_key("", "quiet"),
        // Core & newly updated commands (including CO-01, I669-01, GP-01, CSR-01, CP-01)
        node_key("completions"),
        arg_key("completions", "shell"),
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
        node_key("restore"),
        arg_key("restore", "patch"),
        arg_key("restore", "staged"),
        arg_key("restore", "worktree"),
        arg_key("restore", "pathspec_from_file"),
        // Representative nested command paths
        node_key("worktree"),
        node_key("worktree add"),
        node_key("stash"),
        node_key("stash push"),
        node_key("agent"),
        node_key("agent session"),
        node_key("agent session list"),
        // Feature-gated command visibility (matches `src/cli.rs` cfg gates)
        #[cfg(feature = "fastcdc")]
        node_key("media"),
        #[cfg(unix)]
        node_key("worktree umount"),
    ];
    ENTRIES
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
/// `clap::Command` tree. Any unknown command path or unknown argument ID fails
/// the guard with structured diagnostics.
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
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Validate and attach static completion metadata to `cmd` without altering
/// command parsing semantics.
pub fn apply_static_metadata(
    cmd: clap::Command,
) -> Result<clap::Command, Vec<UnknownRegistrationKey>> {
    validate_registrations(&cmd, registered_static_metadata())?;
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
        assert!(restore.short_flags.contains(&'p'));

        let add = find(&["add"]).expect("add node");
        assert!(add.long_flags.contains(&"pathspec-from-file".to_string()));

        let grep = find(&["grep"]).expect("grep node");
        assert!(grep.long_flags.contains(&"regexp".to_string()));
    }
}
