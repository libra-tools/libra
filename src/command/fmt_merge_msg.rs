//! `libra fmt-merge-msg` — plumbing command that formats a merge commit message
//! from `FETCH_HEAD`-style lines on stdin or `-F <file>`, reusing the single
//! merge-message synthesizer in `crate::command::merge_message`.

use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
};

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::object::commit::Commit};

use crate::{
    command::{
        load_object,
        merge_message::{
            self, MergeTarget, MergeTargetKind, collect_side_subjects_with_stats,
            format_default_subject, render_fmt_merge_msg_shortlog, section_label,
        },
    },
    internal::{head::Head, object_format::parse_repo_oid},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        util,
    },
};

/// `--help` examples shown in `libra fmt-merge-msg --help` output.
pub const FMT_MERGE_MSG_EXAMPLES: &str = "\
EXAMPLES:
    libra fmt-merge-msg < .libra/FETCH_HEAD              Format merge subject from FETCH_HEAD
    libra fmt-merge-msg --log < .libra/FETCH_HEAD        Include up to 20 commit titles in shortlog
    libra fmt-merge-msg --log=5 -F .libra/FETCH_HEAD     Include at most 5 commits from a file
    libra fmt-merge-msg --no-log < .libra/FETCH_HEAD     Emit only the merge subject line
    libra fmt-merge-msg --into-name=topic < FETCH_HEAD   Format as if merging into branch `topic`";

/// Produce a merge commit message from `FETCH_HEAD`-formatted input.
#[derive(Parser, Debug)]
#[command(
    about = "Produce a merge commit message from FETCH_HEAD input",
    after_help = FMT_MERGE_MSG_EXAMPLES
)]
pub struct FmtMergeMsgArgs {
    /// Include up to N commit titles from the merged branch in the shortlog (default 20 when given without a value).
    #[arg(
        long = "log",
        value_name = "N",
        num_args = 0..=1,
        default_missing_value = "20",
        require_equals = true
    )]
    pub log: Option<usize>,

    /// Suppress the shortlog and author/committer statistics lines.
    #[arg(long = "no-log", overrides_with = "log")]
    pub no_log: bool,

    /// Prepare the merge message as if merging into NAME instead of the current branch.
    #[arg(long = "into-name", value_name = "NAME")]
    pub into_name: Option<String>,

    /// Read FETCH_HEAD-formatted lines from FILE (use `-` for stdin).
    #[arg(short = 'F', long = "file", value_name = "FILE")]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FetchHeadEntry {
    oid: ObjectHash,
    not_for_merge: bool,
    label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedLabel {
    kind: MergeTargetKind,
    name: String,
    literal: String,
    origin: Option<String>,
}

fn invalid_input_error(message: impl Into<String>) -> CliError {
    CliError::command_usage(message)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(129)
}

/// Parse and validate all non-empty `FETCH_HEAD` lines fail-closed before any
/// synthesis or stdout output occurs (ADR-I975-03).
fn parse_fetch_head_lines(input: &str) -> CliResult<Vec<FetchHeadEntry>> {
    let mut entries = Vec::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let line_no = idx + 1;
        let mut parts = line.splitn(3, '\t');
        let oid_str = parts.next().unwrap_or_default();
        let marker = parts.next().ok_or_else(|| {
            invalid_input_error(format!(
                "invalid FETCH_HEAD input on line {line_no}: expected '<oid>\\t<flag>\\t<label>'"
            ))
        })?;
        let label = parts.next().ok_or_else(|| {
            invalid_input_error(format!(
                "invalid FETCH_HEAD input on line {line_no}: missing ref description label"
            ))
        })?;

        let oid = parse_repo_oid(oid_str).map_err(|e| {
            invalid_input_error(format!(
                "invalid object id '{oid_str}' on line {line_no}: {e}"
            ))
        })?;

        let not_for_merge = match marker {
            "" => false,
            "not-for-merge" => true,
            other => {
                return Err(invalid_input_error(format!(
                    "invalid FETCH_HEAD flag '{other}' on line {line_no}: expected empty or 'not-for-merge'"
                )));
            }
        };

        let trimmed_label = label.trim();
        if trimmed_label.is_empty() {
            return Err(invalid_input_error(format!(
                "invalid FETCH_HEAD input on line {line_no}: empty ref description label"
            )));
        }

        entries.push(FetchHeadEntry {
            oid,
            not_for_merge,
            label: trimmed_label.to_string(),
        });
    }
    Ok(entries)
}

fn parse_label(label: &str) -> ParsedLabel {
    let (desc, origin) = match label.rsplit_once(" of ") {
        Some((left, right)) => {
            let trimmed_right = right.trim();
            let origin = if trimmed_right.is_empty() || trimmed_right == "." {
                None
            } else {
                Some(trimmed_right.to_string())
            };
            (left.trim(), origin)
        }
        None => (label.trim(), None),
    };

    if let Some(inner) = desc
        .strip_prefix("branch '")
        .and_then(|s| s.strip_suffix('\''))
    {
        return ParsedLabel {
            kind: MergeTargetKind::Branch,
            name: inner.to_string(),
            literal: inner.to_string(),
            origin,
        };
    }

    if let Some(inner) = desc
        .strip_prefix("remote-tracking branch '")
        .and_then(|s| s.strip_suffix('\''))
    {
        return ParsedLabel {
            kind: MergeTargetKind::RemoteTracking {
                remote: origin.clone().unwrap_or_else(|| ".".to_string()),
            },
            name: inner.to_string(),
            literal: inner.to_string(),
            origin,
        };
    }

    if let Some(inner) = desc
        .strip_prefix("tag '")
        .and_then(|s| s.strip_suffix('\''))
    {
        return ParsedLabel {
            kind: MergeTargetKind::Tag,
            name: inner.to_string(),
            literal: inner.to_string(),
            origin,
        };
    }

    let stripped = desc
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(desc);
    ParsedLabel {
        kind: MergeTargetKind::Branch,
        name: stripped.to_string(),
        literal: stripped.to_string(),
        origin,
    }
}

fn format_subject_with_origin(parsed: &ParsedLabel, into_destination: Option<&str>) -> String {
    match parsed.origin.as_deref() {
        None => format_default_subject(&parsed.kind, &parsed.name, into_destination),
        Some(origin) => {
            let decorated = merge_message::decorated_label(&parsed.kind, &parsed.name);
            match into_destination {
                Some(dest) => format!("Merge {decorated} of {origin} into {dest}"),
                None => format!("Merge {decorated} of {origin}"),
            }
        }
    }
}

fn join_quoted_names(parsed: &[ParsedLabel]) -> String {
    let quoted: Vec<String> = parsed.iter().map(|p| format!("'{}'", p.name)).collect();
    match quoted.len() {
        0 => String::new(),
        1 => quoted[0].clone(),
        2 => format!("{} and {}", quoted[0], quoted[1]),
        _ => {
            let (head, last) = quoted.split_at(quoted.len() - 1);
            format!("{} and {}", head.join(", "), last[0])
        }
    }
}

fn format_multi_target_subject(parsed: &[ParsedLabel], into_destination: Option<&str>) -> String {
    if let [single] = parsed {
        return format_subject_with_origin(single, into_destination);
    }

    let all_branches = parsed.iter().all(|p| p.kind == MergeTargetKind::Branch);
    let all_tags = parsed.iter().all(|p| p.kind == MergeTargetKind::Tag);
    let shared_origin = parsed
        .first()
        .map(|p| p.origin.as_deref())
        .filter(|first| parsed.iter().all(|p| p.origin.as_deref() == *first));

    let body = if all_branches && shared_origin.is_some() {
        let joined = join_quoted_names(parsed);
        match shared_origin.flatten() {
            Some(origin) => format!("Merge branches {joined} of {origin}"),
            None => format!("Merge branches {joined}"),
        }
    } else if all_tags && shared_origin.is_some() {
        let joined = join_quoted_names(parsed);
        match shared_origin.flatten() {
            Some(origin) => format!("Merge tags {joined} of {origin}"),
            None => format!("Merge tags {joined}"),
        }
    } else {
        let labels: Vec<String> = parsed
            .iter()
            .map(|p| {
                let decorated = merge_message::decorated_label(&p.kind, &p.name);
                match p.origin.as_deref() {
                    Some(origin) => format!("{decorated} of {origin}"),
                    None => decorated,
                }
            })
            .collect();
        let joined = match labels.len() {
            2 => format!("{} and {}", labels[0], labels[1]),
            _ => {
                let (head, last) = labels.split_at(labels.len() - 1);
                format!("{}; and {}", head.join("; "), last[0])
            }
        };
        format!("Merge {joined}")
    };

    match into_destination {
        Some(dest) => format!("{body} into {dest}"),
        None => body,
    }
}

fn fold_tag_messages(mut msg: String, targets: &[MergeTarget], comment_char: &str) -> String {
    let tag_bodies: Vec<(&str, &str)> = targets
        .iter()
        .filter_map(|target| {
            let body = target
                .tag_message
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())?;
            Some((target.name.as_str(), body))
        })
        .collect();
    match tag_bodies.as_slice() {
        [] => msg,
        [(_, body)] => {
            msg.push_str("\n\n");
            msg.push_str(body);
            msg
        }
        many => {
            for (name, body) in many {
                msg.push_str(&format!("\n\n{comment_char} tag '{name}'\n{body}"));
            }
            msg
        }
    }
}

async fn resolve_comment_char() -> CliResult<String> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.commentChar",
    )
    .await
    .map_err(|err| {
        CliError::fatal(format!("failed to read config 'core.commentChar': {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })?;
    Ok(match raw {
        Some(val) => {
            let v = val.trim();
            if v.is_empty() || v == "auto" {
                "#".to_string()
            } else {
                v.to_string()
            }
        }
        None => "#".to_string(),
    })
}

async fn resolve_current_user_name() -> CliResult<Option<String>> {
    if let Ok(env_name) = std::env::var("GIT_COMMITTER_NAME") {
        let trimmed = env_name.trim();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_string()));
        }
    }
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "user.name",
    )
    .await
    .map_err(|err| {
        CliError::fatal(format!("failed to read config 'user.name': {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })?;
    Ok(raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned))
}

pub async fn execute(args: FmtMergeMsgArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: FmtMergeMsgArgs, _output: &OutputConfig) -> CliResult<()> {
    util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    if let Some(into_name) = args.into_name.as_deref() {
        merge_message::validate_into_name(into_name).map_err(invalid_input_error)?;
    }

    let raw_input = match args.file.as_deref() {
        Some(path) if path.as_os_str() != "-" => fs::read_to_string(path).map_err(|e| {
            CliError::fatal(format!("failed to read '{}': {e}", path.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?,
        _ => {
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf).map_err(|e| {
                CliError::fatal(format!(
                    "failed to read merge message input from stdin: {e}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
            })?;
            buf
        }
    };

    let entries = parse_fetch_head_lines(&raw_input)?;
    let active: Vec<FetchHeadEntry> = entries.into_iter().filter(|e| !e.not_for_merge).collect();
    if active.is_empty() {
        return Ok(());
    }

    let mut parsed_labels = Vec::with_capacity(active.len());
    let mut targets = Vec::with_capacity(active.len());
    for entry in &active {
        let parsed_label = parse_label(&entry.label);
        // Peel annotated tag objects (single or nested up to depth 16) to their
        // target commit OID while capturing the outermost non-empty tag message
        // body; reject non-commit targets (blob/tree) fail-closed with LBR-CLI-002.
        let peeled = merge_message::peel_to_commit_with_tag_message(entry.oid).map_err(|err| {
            invalid_input_error(format!("failed to load commit {}: {err}", entry.oid))
        })?;
        // Fail-closed if the peeled commit object cannot be loaded from the store
        // (AC60-AC62 / V38: map synthesizer object-load errors to LBR-CLI-002).
        load_object::<Commit>(&peeled.commit_oid).map_err(|e| {
            invalid_input_error(format!("failed to load commit {}: {e}", peeled.commit_oid))
        })?;
        let target = MergeTarget {
            kind: parsed_label.kind.clone(),
            name: parsed_label.name.clone(),
            literal: parsed_label.literal.clone(),
            oid: peeled.commit_oid,
            tag_message: peeled.tag_message,
        };
        parsed_labels.push(parsed_label);
        targets.push(target);
    }

    let head_branch = match Head::current().await {
        Head::Branch(name) => name,
        Head::Detached(_) => "HEAD".to_string(),
    };
    let head_oid = Head::current_commit().await;

    let destination = args.into_name.as_deref().unwrap_or(head_branch.as_str());
    let suppress_dest = merge_message::should_suppress_destination(destination)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read config 'merge.suppressDest': {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?;
    let into_dest = (!suppress_dest).then_some(destination);

    let subject = format_multi_target_subject(&parsed_labels, into_dest);

    let log_limit = if args.no_log {
        0
    } else {
        args.log.unwrap_or(0)
    };

    let rendered = if log_limit == 0 {
        let non_empty_tag_count = targets
            .iter()
            .filter(|t| {
                t.tag_message
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|m| !m.is_empty())
            })
            .count();
        let comment_char = if non_empty_tag_count > 1 {
            resolve_comment_char().await?
        } else {
            "#".to_string()
        };
        fold_tag_messages(subject, &targets, &comment_char)
    } else {
        let current_user = resolve_current_user_name().await?;
        let comment_char = resolve_comment_char().await?;
        if let [single] = targets.as_slice() {
            let side_with_stats = collect_side_subjects_with_stats(
                head_oid,
                single.oid,
                log_limit,
                current_user.as_deref(),
            )
            .map_err(|e| invalid_input_error(format!("failed to synthesize merge message: {e}")))?;
            let header = section_label(&single.kind, &single.literal);
            render_fmt_merge_msg_shortlog(
                subject,
                &header,
                single.tag_message.as_deref(),
                &side_with_stats,
                current_user.as_deref(),
                &comment_char,
            )
        } else {
            let mut msg = fold_tag_messages(subject, &targets, &comment_char);
            for target in &targets {
                let side_with_stats = collect_side_subjects_with_stats(
                    head_oid,
                    target.oid,
                    log_limit,
                    current_user.as_deref(),
                )
                .map_err(|e| {
                    invalid_input_error(format!("failed to synthesize merge message: {e}"))
                })?;
                let header = section_label(&target.kind, &target.literal);
                msg = render_fmt_merge_msg_shortlog(
                    msg,
                    &header,
                    None,
                    &side_with_stats,
                    current_user.as_deref(),
                    &comment_char,
                );
            }
            msg
        }
    };

    let mut stdout = std::io::stdout();
    stdout
        .write_all(rendered.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .map_err(|e| {
            CliError::fatal(format!("failed to write merge message to stdout: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128)
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_label_handles_local_and_remote_branches() {
        let local = parse_label("branch 'left' of .");
        assert_eq!(local.kind, MergeTargetKind::Branch);
        assert_eq!(local.name, "left");
        assert_eq!(local.origin, None);

        let remote = parse_label("branch 'topic' of https://example.com/repo.git");
        assert_eq!(remote.kind, MergeTargetKind::Branch);
        assert_eq!(remote.name, "topic");
        assert_eq!(
            remote.origin.as_deref(),
            Some("https://example.com/repo.git")
        );

        let tag = parse_label("tag 'v1.0' of .");
        assert_eq!(tag.kind, MergeTargetKind::Tag);
        assert_eq!(tag.name, "v1.0");
        assert_eq!(tag.origin, None);
    }

    #[test]
    fn format_multi_target_subject_handles_multiple_tags() {
        let t1 = parse_label("tag 't1' of .");
        let t2 = parse_label("tag 't2' of .");
        let t3 = parse_label("tag 't3' of .");
        assert_eq!(
            format_multi_target_subject(&[t1.clone(), t2.clone()], None),
            "Merge tags 't1' and 't2'"
        );
        assert_eq!(
            format_multi_target_subject(&[t1, t2, t3], Some("release")),
            "Merge tags 't1', 't2' and 't3' into release"
        );

        let r1 = parse_label("tag 't1' of https://example.com/r.git");
        let r2 = parse_label("tag 't2' of https://example.com/r.git");
        assert_eq!(
            format_multi_target_subject(&[r1, r2], None),
            "Merge tags 't1' and 't2' of https://example.com/r.git"
        );
    }

    #[test]
    fn fold_tag_messages_handles_single_and_multiple_annotated_tags() {
        let oid = ObjectHash::from_bytes(&[1; 20]).expect("valid synthetic oid");
        let t1 = MergeTarget {
            kind: MergeTargetKind::Tag,
            name: "t1".to_string(),
            literal: "t1".to_string(),
            oid,
            tag_message: Some("First tag note".to_string()),
        };
        let t2 = MergeTarget {
            kind: MergeTargetKind::Tag,
            name: "t2".to_string(),
            literal: "t2".to_string(),
            oid,
            tag_message: Some("Second tag note".to_string()),
        };
        assert_eq!(
            fold_tag_messages("Merge tag 't1'".to_string(), std::slice::from_ref(&t1), "#"),
            "Merge tag 't1'\n\nFirst tag note"
        );
        assert_eq!(
            fold_tag_messages("Merge tags 't1' and 't2'".to_string(), &[t1, t2], "x"),
            "Merge tags 't1' and 't2'\n\nx tag 't1'\nFirst tag note\n\nx tag 't2'\nSecond tag note"
        );
    }

    #[test]
    fn parse_fetch_head_rejects_missing_label_and_bad_oid() {
        assert!(parse_fetch_head_lines("4b825dc642cb6eb9a060e54bf8d69288fbee4904\n").is_err());
        assert!(
            parse_fetch_head_lines(
                "000000000000000000000000000000000000000g\t\tbranch 'left' of .\n"
            )
            .is_err()
        );
        assert!(parse_fetch_head_lines("").is_ok());
    }
}
