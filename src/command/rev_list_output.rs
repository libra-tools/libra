use std::io::Write;

use git_internal::internal::object::commit::Commit;
use serde::Serialize;

use super::{
    rev_list_objects::{ObjectWalkBudget, ObjectWalkSource, RevListEvent, object_load_cli_error},
    rev_list_spec::RevListSide,
};
use crate::{
    command::log::GraphState,
    internal::log::formatter::{CommitFormatter, FormatContext, FormatType, LogPreset, Terminator},
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        path,
    },
};

/// `--help` examples shown in `libra rev-list --help` output.
///
/// `rev-list` walks the commit graph from the given spec (default
/// `HEAD`) and prints each reachable commit hash on its own line. The
/// banner pins the default `HEAD` walk, an explicit branch walk, a
/// quiet form, and a JSON variant for agents so users see all
/// supported forms without reading the design doc. Cross-cutting
/// `--help` EXAMPLES rollout per `docs/development/commands/_general.md` item B.
pub const REV_LIST_EXAMPLES: &str = "\
EXAMPLES:
    libra rev-list                  Walk ancestry from HEAD (one hash per line)
    libra rev-list --count HEAD     Count reachable commits after filters
    libra rev-list -3 HEAD          Limit output to the first three commits (shorthand)
    libra rev-list -n 5 HEAD        Limit output to the first five commits
    libra rev-list --reverse HEAD   Print reachable commits oldest first
    libra rev-list --all            Walk every branch, remote-tracking, and tag ref
    libra rev-list --date-order HEAD Show commits in committer-date order (the default)
    libra rev-list main feature     Walk from multiple revisions, de-duplicated
    libra rev-list ^main feature    Exclude commits reachable from main
    libra rev-list main..feature    Walk commits reachable from feature, not main
    libra rev-list --boundary main..feature  Also print the excluded boundary commits (- prefix)
    libra rev-list --objects HEAD   List reachable tree/blob objects after the commits
    libra rev-list --objects-edge main..feature
                                    List objects and mark excluded boundary commits as edges (- prefix)
    libra rev-list main...feature   Walk the symmetric difference between two refs
    libra rev-list --merges HEAD    Print only merge commits
    libra rev-list --max-parents 0 HEAD
                                    Print only root commits
    libra rev-list --no-min-parents --no-max-parents HEAD
                                    Clear parent-count bounds
    libra rev-list --first-parent HEAD
                                    Follow only the first parent of merge commits
    libra rev-list --author alice HEAD
                                    Filter commits by author name or email
    libra rev-list --committer alice HEAD
                                    Filter commits by committer name or email
    libra rev-list --grep 'fix' HEAD
                                    Filter commits by message regex
    libra rev-list HEAD -- src/     Limit commits to changes under src/
    libra rev-list --left-right main...feature
                                    Mark symmetric-difference sides
    libra rev-list --cherry-pick main...feature
                                    Omit patch-equivalent commits across sides
    libra rev-list --cherry main...feature
                                    Show right side and mark equivalent commits
    libra rev-list --parents HEAD   Include parent commit IDs on each line
    libra rev-list --children HEAD  Include child commit IDs on each line
    libra rev-list --timestamp HEAD Prefix each line with the committer timestamp
    libra rev-list --header HEAD    Print raw commit header and indented message blocks (NUL-terminated)
    libra rev-list -z --objects HEAD
                                    NUL-terminate commits and object records (path= framing)
    libra rev-list main             Walk ancestry from refs/heads/main
    libra rev-list HEAD~5           Walk ancestry from a relative ref
    libra rev-list --json HEAD      Structured JSON output (input + commits[] + total)
    libra rev-list --quiet HEAD     Suppress stdout (use exit code as truthy probe)";

#[derive(Debug, Clone, Serialize)]
pub(super) struct RevListEntry {
    pub(super) commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) side: Option<RevListSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cherry_equivalent: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) parents: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) children: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) timestamp: Option<usize>,
    /// `--boundary` frontier commit: formatted with a leading `-` and (unlike listed
    /// commits) carries no side/cherry markers.
    #[serde(default, skip_serializing_if = "is_not_boundary")]
    pub(super) boundary: bool,
}

fn is_not_boundary(boundary: &bool) -> bool {
    !*boundary
}

/// A tag, tree, or blob object enumerated under `--objects`. The `path` is
/// worktree-relative and empty for a commit's root tree (rendered as `<oid> `
/// with a trailing space) or the stored tag name for annotated tag objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct RevListObject {
    pub(super) oid: String,
    pub(super) path: String,
}

/// One missing object entry enriched with path and expected object type for
/// `--missing=print-info` (both LF and `-z` modes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RevListMissingInfo {
    pub(super) oid: String,
    pub(super) path: Option<String>,
    pub(super) object_type: Option<String>,
}

/// Parsed `--pretty` / `--format` / `--oneline` rendering spec for `rev-list`.
#[derive(Clone)]
pub(super) struct RevListPrettySpec {
    pub(super) format_type: FormatType,
    pub(super) emit_commit_header: bool,
    pub(super) abbrev_len: usize,
}

impl std::fmt::Debug for RevListPrettySpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RevListPrettySpec")
            .field("emit_commit_header", &self.emit_commit_header)
            .field("abbrev_len", &self.abbrev_len)
            .finish()
    }
}

/// Parse `--pretty`, `--format`, and `--oneline` options for `rev-list`.
pub(super) fn parse_rev_list_pretty(
    pretty: Option<&str>,
    format: Option<&str>,
    oneline: bool,
    no_commit_header: bool,
) -> CliResult<Option<RevListPrettySpec>> {
    let raw = match (format, pretty, oneline) {
        (Some(f), _, _) => f,
        (None, Some(p), _) => p,
        (None, None, true) => {
            return Ok(Some(RevListPrettySpec {
                format_type: FormatType::Oneline,
                emit_commit_header: false,
                abbrev_len: 7,
            }));
        }
        (None, None, false) => return Ok(None),
    };

    let full_oid_len = git_internal::hash::get_hash_kind().hex_len();
    let (format_type, emit_commit_header, abbrev_len) = match raw {
        "oneline" => (
            FormatType::Oneline,
            false,
            if oneline { 7 } else { full_oid_len },
        ),
        "short" => (FormatType::Preset(LogPreset::Short), false, full_oid_len),
        "medium" => (FormatType::Full, false, full_oid_len),
        "full" => (FormatType::Preset(LogPreset::Full), false, full_oid_len),
        "fuller" => (FormatType::Preset(LogPreset::Fuller), false, full_oid_len),
        "reference" => (FormatType::Preset(LogPreset::Reference), false, 7),
        "raw" => (FormatType::Preset(LogPreset::Raw), false, full_oid_len),
        "" => (FormatType::Silent, !no_commit_header, full_oid_len),
        other => {
            if let Some(tmpl) = other.strip_prefix("tformat:") {
                if tmpl.is_empty() {
                    (FormatType::Silent, !no_commit_header, full_oid_len)
                } else {
                    (
                        FormatType::Custom {
                            template: tmpl.to_string(),
                            terminator: Terminator::Newline,
                        },
                        !no_commit_header,
                        7,
                    )
                }
            } else if let Some(tmpl) = other.strip_prefix("format:") {
                if tmpl.is_empty() {
                    (FormatType::Separator, !no_commit_header, full_oid_len)
                } else {
                    (
                        FormatType::Custom {
                            template: tmpl.to_string(),
                            terminator: Terminator::None,
                        },
                        !no_commit_header,
                        7,
                    )
                }
            } else if format.is_some() || other.contains('%') {
                (
                    FormatType::Custom {
                        template: other.to_string(),
                        terminator: Terminator::Newline,
                    },
                    !no_commit_header,
                    7,
                )
            } else {
                return Err(CliError::fatal(format!("invalid --pretty format: {other}"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(129));
            }
        }
    };

    Ok(Some(RevListPrettySpec {
        format_type,
        emit_commit_header,
        abbrev_len,
    }))
}

/// C-quote a path for `--missing=print-info` LF output when it contains
/// whitespace, quotes, backslashes, or control/non-ASCII characters, matching
/// Git's `quote_c_style` / `t6022`.
pub(super) fn quote_missing_info_path(path: &str) -> String {
    let needs_quote = path
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || b == b'"' || b == b'\\');
    if !needs_quote {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for byte in path.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b if !(0x20..0x7f).contains(&b) => out.push_str(&format!("\\{b:03o}")),
            b => out.push(b as char),
        }
    }
    out.push('"');
    out
}

/// Format one `--missing=print-info` record in LF mode:
/// `?<oid>[ path=<quoted-or-raw>][ type=<type>]`.
pub(super) fn format_missing_info_lf(info: &RevListMissingInfo) -> String {
    let mut line = format!("?{}", info.oid);
    if let Some(path) = info.path.as_deref()
        && !path.is_empty()
    {
        line.push_str(" path=");
        line.push_str(&quote_missing_info_path(path));
    }
    if let Some(otype) = info.object_type.as_deref()
        && !otype.is_empty()
    {
        line.push_str(" type=");
        line.push_str(otype);
    }
    line
}

/// Frame one `--missing=print-info` record in `-z` NUL mode:
/// `<oid>\0missing=yes\0[path=<raw>\0][type=<type>\0]`.
pub(super) fn format_missing_info_nul(info: &RevListMissingInfo) -> Vec<u8> {
    let mut out = Vec::with_capacity(info.oid.len() + 32);
    out.extend_from_slice(info.oid.as_bytes());
    out.push(0);
    out.extend_from_slice(b"missing=yes\0");
    if let Some(path) = info.path.as_deref()
        && !path.is_empty()
    {
        out.extend_from_slice(b"path=");
        out.extend_from_slice(path.as_bytes());
        out.push(0);
    }
    if let Some(otype) = info.object_type.as_deref()
        && !otype.is_empty()
    {
        out.extend_from_slice(b"type=");
        out.extend_from_slice(otype.as_bytes());
        out.push(0);
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct RevListOutput {
    pub(super) input: String,
    pub(super) inputs: Vec<String>,
    pub(super) commits: Vec<String>,
    /// `--boundary`: the frontier commits (emitted prefixed with `-`, with the same
    /// metadata fields as the listed commits when `--parents`/`--timestamp` are set).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) boundary: Vec<RevListEntry>,
    /// `--objects`: the deduplicated tree/blob objects reachable from the printed
    /// commits, emitted after the commit (and boundary) lines.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) objects: Vec<RevListObject>,
    /// `--missing=print` / `--missing=print-info`: oids of objects that could not
    /// be found, emitted after every ordinary object line (Git's placement).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) missing: Vec<String>,
    /// Rich missing metadata used when `--missing=print-info` is active.
    #[serde(skip)]
    pub(super) missing_info: Vec<RevListMissingInfo>,
    /// Whether missing objects should be rendered with `print-info` details.
    #[serde(skip)]
    pub(super) missing_print_info: bool,
    /// `--filter-print-omitted`: filtered-out object OIDs emitted as `~<oid>`.
    #[serde(skip)]
    pub(super) omitted: Vec<String>,
    /// `--graph`: draw ASCII commit ancestry graph in human output.
    #[serde(skip)]
    pub(super) graph: bool,
    /// `--pretty` / `--format` / `--oneline`: commit formatting spec.
    #[serde(skip)]
    pub(super) pretty_spec: Option<RevListPrettySpec>,
    /// Loaded commits aligned with `commits` when `--graph` or `--pretty`/`--format`
    /// is active.
    #[serde(skip)]
    pub(super) commit_objects: Vec<Commit>,
    /// Precomputed disk usage bytes when `--use-bitmap-index` satisfied `--disk-usage`.
    #[serde(skip)]
    pub(super) bitmap_disk_usage_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) entries: Option<Vec<RevListEntry>>,
    pub(super) total: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) count_fields: Vec<usize>,
    pub(super) count_only: bool,
    pub(super) parents: bool,
    pub(super) children: bool,
    pub(super) timestamp: bool,
    /// `--reverse`: reverses the COMPLETE output stream (listed commits AND boundary
    /// commits together), matching Git, so `--reverse --boundary` leads with boundary
    /// rows. The `commits`/`entries` fields are already reversed upstream; this flag
    /// lets `human_lines` place boundary rows on the correct end.
    pub(super) reverse: bool,
    /// `--objects-edge`: Git emits the `-<oid>` boundary lines before the
    /// commit lines (unlike plain `--boundary`).
    pub(super) objects_edge: bool,
    /// `--no-object-names`: human output only — omit `<path>` and the separator
    /// space on `--objects` rows (JSON `objects[].path` is unaffected).
    #[serde(skip)]
    pub(super) no_object_names: bool,
    /// `--header`: human output only — emit each commit's raw header and
    /// 4-space-indented message followed by a NUL terminator (JSON unchanged).
    #[serde(skip)]
    pub(super) header: bool,
    /// `-z`: human output only — NUL-terminate records with `\0path=<path>` and
    /// `\0boundary=yes` framing (`--count` and JSON unchanged).
    #[serde(skip)]
    pub(super) nul_terminated: bool,
    /// `--in-commit-order`: human output only — interleave pending/tree object
    /// events after each commit instead of printing all commits first.
    #[serde(skip)]
    pub(super) in_commit_order: bool,
    /// Ordered event stream produced by `rev_list_objects` when `--objects` is
    /// active (`#[serde(skip)]` keeps the JSON contract unchanged).
    #[serde(skip)]
    pub(super) events: Option<Vec<RevListEvent>>,
    pub(super) first_parent: bool,
    pub(super) author: Option<String>,
    pub(super) committer: Option<String>,
    pub(super) grep: Vec<String>,
    pub(super) pathspecs: Vec<String>,
    pub(super) left_right: bool,
    pub(super) left_only: bool,
    pub(super) right_only: bool,
    pub(super) cherry_pick: bool,
    pub(super) cherry_mark: bool,
    pub(super) cherry: bool,
    pub(super) since: Option<String>,
    pub(super) until: Option<String>,
    pub(super) merges: bool,
    pub(super) no_merges: bool,
    pub(super) min_parents: Option<usize>,
    pub(super) max_parents: Option<usize>,
    pub(super) no_min_parents: bool,
    pub(super) no_max_parents: bool,
    pub(super) max_count: Option<usize>,
    pub(super) skip: usize,
}

impl RevListOutput {
    /// Format one entry (or boundary entry) through the shared formatter, honoring
    /// the output's metadata flags.
    fn format_one(&self, entry: &RevListEntry) -> String {
        format_rev_list_entry(
            entry,
            self.parents,
            self.children,
            self.timestamp,
            self.left_right,
            self.cherry_mark,
            self.cherry,
        )
    }

    /// Format one boundary or listed entry for `-z` output (never prefixes `-`,
    /// because `-z` marks boundary commits with a trailing `\0boundary=yes\0`
    /// field instead).
    fn format_one_nul(&self, entry: &RevListEntry) -> String {
        let mut fields = Vec::new();
        fields.push(entry.commit.clone());
        if self.parents {
            fields.extend(entry.parents.iter().cloned());
        }
        if self.children {
            fields.extend(entry.children.iter().cloned());
        }
        fields.join(" ")
    }

    fn write_plain_commit_at<W: Write>(&self, writer: &mut W, idx: usize) -> CliResult<bool> {
        if let Some(entries) = &self.entries {
            if let Some(entry) = entries.get(idx) {
                return write_line_bytes(writer, self.format_one(entry).as_bytes(), b"\n");
            }
        } else if let Some(commit) = self.commits.get(idx) {
            return write_line_bytes(writer, commit.as_bytes(), b"\n");
        }
        Ok(true)
    }

    fn write_header_commit_at<W: Write, S: ObjectWalkSource>(
        &self,
        writer: &mut W,
        source: &S,
        budget: &mut ObjectWalkBudget,
        idx: usize,
    ) -> CliResult<bool> {
        if let Some(entries) = &self.entries {
            if let Some(entry) = entries.get(idx) {
                let raw = load_raw_commit_bytes(source, &entry.commit, budget)?;
                let line = self.format_one(entry);
                return write_commit_header_block(writer, &line, &raw);
            }
        } else if let Some(commit) = self.commits.get(idx) {
            let raw = load_raw_commit_bytes(source, commit, budget)?;
            return write_commit_header_block(writer, commit, &raw);
        }
        Ok(true)
    }

    fn write_nul_commit_at<W: Write>(&self, writer: &mut W, idx: usize) -> CliResult<bool> {
        if let Some(entries) = &self.entries {
            if let Some(entry) = entries.get(idx) {
                return write_line_bytes(writer, self.format_one_nul(entry).as_bytes(), b"\0");
            }
        } else if let Some(commit) = self.commits.get(idx) {
            return write_line_bytes(writer, commit.as_bytes(), b"\0");
        }
        Ok(true)
    }

    fn write_plain_listed<W: Write>(&self, writer: &mut W) -> CliResult<bool> {
        if let Some(entries) = &self.entries {
            for entry in entries {
                if !write_line_bytes(writer, self.format_one(entry).as_bytes(), b"\n")? {
                    return Ok(false);
                }
            }
        } else {
            for commit in &self.commits {
                if !write_line_bytes(writer, commit.as_bytes(), b"\n")? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn write_plain_boundary<W: Write>(&self, writer: &mut W, reversed: bool) -> CliResult<bool> {
        if reversed {
            for entry in self.boundary.iter().rev() {
                if !write_line_bytes(writer, self.format_one(entry).as_bytes(), b"\n")? {
                    return Ok(false);
                }
            }
        } else {
            for entry in &self.boundary {
                if !write_line_bytes(writer, self.format_one(entry).as_bytes(), b"\n")? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn write_header_listed<W: Write, S: ObjectWalkSource>(
        &self,
        writer: &mut W,
        source: &S,
        budget: &mut ObjectWalkBudget,
    ) -> CliResult<bool> {
        if let Some(entries) = &self.entries {
            for entry in entries {
                let raw = load_raw_commit_bytes(source, &entry.commit, budget)?;
                let line = self.format_one(entry);
                if !write_commit_header_block(writer, &line, &raw)? {
                    return Ok(false);
                }
            }
        } else {
            for commit in &self.commits {
                let raw = load_raw_commit_bytes(source, commit, budget)?;
                if !write_commit_header_block(writer, commit, &raw)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn write_header_boundary<W: Write, S: ObjectWalkSource>(
        &self,
        writer: &mut W,
        source: &S,
        budget: &mut ObjectWalkBudget,
        reversed: bool,
    ) -> CliResult<bool> {
        if reversed {
            for entry in self.boundary.iter().rev() {
                let raw = load_raw_commit_bytes(source, &entry.commit, budget)?;
                let line = self.format_one(entry);
                if !write_commit_header_block(writer, &line, &raw)? {
                    return Ok(false);
                }
            }
        } else {
            for entry in &self.boundary {
                let raw = load_raw_commit_bytes(source, &entry.commit, budget)?;
                let line = self.format_one(entry);
                if !write_commit_header_block(writer, &line, &raw)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn write_nul_listed<W: Write>(&self, writer: &mut W) -> CliResult<bool> {
        if let Some(entries) = &self.entries {
            for entry in entries {
                if !write_line_bytes(writer, self.format_one_nul(entry).as_bytes(), b"\0")? {
                    return Ok(false);
                }
            }
        } else {
            for commit in &self.commits {
                if !write_line_bytes(writer, commit.as_bytes(), b"\0")? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn write_nul_boundary<W: Write>(&self, writer: &mut W, reversed: bool) -> CliResult<bool> {
        if reversed {
            for entry in self.boundary.iter().rev() {
                let line = self.format_one_nul(entry);
                if !write_line_bytes(writer, line.as_bytes(), b"\0boundary=yes\0")? {
                    return Ok(false);
                }
            }
        } else {
            for entry in &self.boundary {
                let line = self.format_one_nul(entry);
                if !write_line_bytes(writer, line.as_bytes(), b"\0boundary=yes\0")? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Write raw bytes plus a terminator, ignoring `BrokenPipe` (returns `Ok(false)`
/// on `BrokenPipe`, `Ok(true)` otherwise).
fn write_line_bytes<W: Write>(writer: &mut W, payload: &[u8], suffix: &[u8]) -> CliResult<bool> {
    for chunk in [payload, suffix] {
        if chunk.is_empty() {
            continue;
        }
        match writer.write_all(chunk) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(false),
            Err(error) => {
                return Err(
                    CliError::fatal(format!("failed to write rev-list output: {error}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                );
            }
        }
    }
    Ok(true)
}

fn load_raw_commit_bytes<S: ObjectWalkSource>(
    source: &S,
    oid: &str,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Vec<u8>> {
    const HEADER_CONTEXT: &str = "rev-list --header";
    let hash = crate::internal::object_format::parse_repo_oid(oid).map_err(|error| {
        CliError::fatal(format!("bad object id '{oid}': {error}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    let commit_limit = budget.commit_read_limit(HEADER_CONTEXT)?;
    let data = source
        .load_raw_commit_local(&hash, commit_limit)
        .map_err(|error| object_load_cli_error("commit", &hash, None, error))?;
    budget.charge_decoded(data.len(), HEADER_CONTEXT)?;
    Ok(data)
}

/// Indent a commit message according to Git's `CMIT_FMT_RAW` (`--header`) rule
/// (RL-03 / ADR-RL-04): skip leading blank/whitespace-only lines, strip
/// trailing blank/whitespace-only lines, prefix every remaining line with four
/// spaces (turning interior blank/whitespace-only lines into `"    \n"`), and
/// terminate each line with `\n`.
pub(super) fn indent_commit_message_bytes(message: &[u8]) -> Vec<u8> {
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    for (idx, &byte) in message.iter().enumerate() {
        if byte == b'\n' {
            lines.push(&message[start..idx]);
            start = idx + 1;
        }
    }
    if start < message.len() {
        lines.push(&message[start..]);
    }

    let is_blank = |line: &[u8]| line.iter().all(|byte| byte.is_ascii_whitespace());
    let Some(first) = lines.iter().position(|line| !is_blank(line)) else {
        return Vec::new();
    };
    let last = lines
        .iter()
        .rposition(|line| !is_blank(line))
        .unwrap_or(first);

    let mut out = Vec::with_capacity(message.len().saturating_add((last - first + 1) * 5));
    for line in &lines[first..=last] {
        out.extend_from_slice(b"    ");
        if !is_blank(line) {
            out.extend_from_slice(line);
        }
        out.push(b'\n');
    }
    out
}

/// String wrapper for `indent_commit_message_bytes` (RL-03 unit gate).
#[cfg(test)]
pub(super) fn indent_commit_message(message: &str) -> String {
    String::from_utf8_lossy(&indent_commit_message_bytes(message.as_bytes())).into_owned()
}

/// Stream one `--header` commit block: `<header_line>\n<raw_header>\n[\n<indented_msg>]\0`.
fn write_commit_header_block<W: Write>(
    writer: &mut W,
    header_line: &str,
    raw_commit: &[u8],
) -> CliResult<bool> {
    let (raw_header, raw_message) = match raw_commit.windows(2).position(|w| w == b"\n\n") {
        Some(pos) => (&raw_commit[..pos], &raw_commit[pos + 2..]),
        None => (
            raw_commit.strip_suffix(b"\n").unwrap_or(raw_commit),
            &[][..],
        ),
    };
    if !write_line_bytes(writer, header_line.as_bytes(), b"\n")? {
        return Ok(false);
    }
    if !write_line_bytes(writer, raw_header, b"\n")? {
        return Ok(false);
    }
    let indented = indent_commit_message_bytes(raw_message);
    if !indented.is_empty() && !write_line_bytes(writer, b"\n", &indented)? {
        return Ok(false);
    }
    write_line_bytes(writer, b"", b"\0")
}

/// Render one `--objects` row for human output (ADR-RL-04 / RL-02).
pub(super) fn format_rev_list_object(object: &RevListObject, show_object_names: bool) -> String {
    if show_object_names {
        format!("{} {}", object.oid, object.path)
    } else {
        object.oid.clone()
    }
}

/// Frame one `--objects` row for `-z` human output (ADR-RL-04 / RL-04).
/// Root trees (empty path) and `--no-object-names` emit `<oid>\0`; named
/// objects emit `<oid>\0path=<path>\0`.
pub(super) fn format_rev_list_object_nul(
    object: &RevListObject,
    show_object_names: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(object.oid.len() + object.path.len() + 8);
    out.extend_from_slice(object.oid.as_bytes());
    out.push(0);
    if show_object_names && !object.path.is_empty() {
        out.extend_from_slice(b"path=");
        out.extend_from_slice(object.path.as_bytes());
        out.push(0);
    }
    out
}

fn write_rev_list_plain_output<W: Write>(writer: &mut W, result: &RevListOutput) -> CliResult<()> {
    let show_object_names = !result.no_object_names;
    if let Some(events) = &result.events {
        if result.in_commit_order {
            if result.reverse {
                if !result.write_plain_boundary(writer, true)? {
                    return Ok(());
                }
            } else if result.objects_edge && !result.write_plain_boundary(writer, false)? {
                return Ok(());
            }
            for event in events {
                match event {
                    RevListEvent::Commit(idx) => {
                        if !result.write_plain_commit_at(writer, *idx)? {
                            return Ok(());
                        }
                    }
                    RevListEvent::Object(obj_idx) => {
                        if let Some(object) = result.objects.get(*obj_idx) {
                            let line = format_rev_list_object(object, show_object_names);
                            if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                                return Ok(());
                            }
                        }
                    }
                }
            }
            if !result.reverse
                && !result.objects_edge
                && !result.write_plain_boundary(writer, false)?
            {
                return Ok(());
            }
        } else {
            if result.reverse {
                if !result.write_plain_boundary(writer, true)? {
                    return Ok(());
                }
            } else if result.objects_edge && !result.write_plain_boundary(writer, false)? {
                return Ok(());
            }
            for event in events {
                if let RevListEvent::Commit(idx) = event
                    && !result.write_plain_commit_at(writer, *idx)?
                {
                    return Ok(());
                }
            }
            if !result.reverse
                && !result.objects_edge
                && !result.write_plain_boundary(writer, false)?
            {
                return Ok(());
            }
            for event in events {
                if let RevListEvent::Object(obj_idx) = event
                    && let Some(object) = result.objects.get(*obj_idx)
                {
                    let line = format_rev_list_object(object, show_object_names);
                    if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                        return Ok(());
                    }
                }
            }
        }
    } else {
        if result.reverse {
            if !result.write_plain_boundary(writer, true)? || !result.write_plain_listed(writer)? {
                return Ok(());
            }
        } else if result.objects_edge {
            if !result.write_plain_boundary(writer, false)? || !result.write_plain_listed(writer)? {
                return Ok(());
            }
        } else if !result.write_plain_listed(writer)?
            || !result.write_plain_boundary(writer, false)?
        {
            return Ok(());
        }
        for object in &result.objects {
            let line = format_rev_list_object(object, show_object_names);
            if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                return Ok(());
            }
        }
    }
    if !write_missing_and_omitted_lf(writer, result)? {
        return Ok(());
    }
    Ok(())
}

fn write_missing_and_omitted_lf<W: Write>(
    writer: &mut W,
    result: &RevListOutput,
) -> CliResult<bool> {
    if result.missing_print_info {
        for info in &result.missing_info {
            let line = format_missing_info_lf(info);
            if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                return Ok(false);
            }
        }
    } else {
        for oid in &result.missing {
            let line = format!("?{oid}");
            if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                return Ok(false);
            }
        }
    }
    for oid in &result.omitted {
        let line = format!("~{oid}");
        if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn write_rev_list_formatted_or_graph_output<W: Write>(
    writer: &mut W,
    result: &RevListOutput,
    use_color: bool,
) -> CliResult<()> {
    let mut graph_state = if result.graph {
        Some(GraphState::with_visible(
            result.commit_objects.iter().map(|c| c.id),
        ))
    } else {
        None
    };
    let formatter = result
        .pretty_spec
        .as_ref()
        .map(|spec| CommitFormatter::new(spec.format_type.clone()).with_color_enabled(use_color));

    for (idx, commit) in result.commit_objects.iter().enumerate() {
        let graph_render = graph_state.as_mut().map(|g| g.render(commit));
        let graph_padding = graph_state
            .as_ref()
            .map(GraphState::padding_line)
            .unwrap_or_default();
        let prefix = graph_render
            .as_ref()
            .map(|r| r.prefix.as_str())
            .unwrap_or("");

        if let (Some(spec), Some(fmt)) = (&result.pretty_spec, &formatter) {
            let extra_hashes = if let Some(entries) = &result.entries
                && let Some(entry) = entries.get(idx)
            {
                let mut extras = Vec::new();
                if result.parents {
                    extras.extend(entry.parents.iter().cloned());
                }
                if result.children {
                    extras.extend(entry.children.iter().cloned());
                }
                extras.join(" ")
            } else {
                String::new()
            };
            let ctx = FormatContext {
                graph_prefix: if spec.emit_commit_header { "" } else { prefix },
                decoration: "",
                decoration_wrapped: "",
                commit_color: None,
                abbrev_len: spec.abbrev_len,
                extra_hashes: &extra_hashes,
                notes: "",
            };
            let mut rendered = fmt.format(commit, &ctx);
            if !use_color {
                rendered = strip_ansi_sequences(&rendered);
            }
            if spec.emit_commit_header {
                let mut header = format!("{prefix}commit {}", commit.id);
                if !extra_hashes.is_empty() {
                    header.push(' ');
                    header.push_str(&extra_hashes);
                }
                if !write_line_bytes(writer, header.as_bytes(), b"\n")? {
                    return Ok(());
                }
                match &spec.format_type {
                    FormatType::Silent => {}
                    FormatType::Separator => {
                        if !write_line_bytes(writer, b"", b"\n")? {
                            return Ok(());
                        }
                    }
                    FormatType::Custom { terminator, .. } => {
                        let suffix: &[u8] = match terminator {
                            Terminator::Newline => b"\n",
                            Terminator::None => b"\n",
                        };
                        if graph_state.is_some() && rendered.contains('\n') {
                            for line in rendered.split('\n') {
                                let out_line = format!("{graph_padding}{line}");
                                if !write_line_bytes(writer, out_line.as_bytes(), b"\n")? {
                                    return Ok(());
                                }
                            }
                        } else if graph_state.is_some() {
                            let out_line = format!("{graph_padding}{rendered}");
                            if !write_line_bytes(writer, out_line.as_bytes(), suffix)? {
                                return Ok(());
                            }
                        } else if !write_line_bytes(writer, rendered.as_bytes(), suffix)? {
                            return Ok(());
                        }
                    }
                    _ => {
                        if !write_line_bytes(writer, rendered.as_bytes(), b"\n")? {
                            return Ok(());
                        }
                    }
                }
            } else {
                match &spec.format_type {
                    FormatType::Oneline | FormatType::Preset(LogPreset::Reference) => {
                        if !write_line_bytes(writer, rendered.as_bytes(), b"\n")? {
                            return Ok(());
                        }
                    }
                    FormatType::Full
                    | FormatType::Preset(
                        LogPreset::Short | LogPreset::Full | LogPreset::Fuller | LogPreset::Raw,
                    ) => {
                        let ends_nl = rendered.ends_with('\n');
                        if graph_state.is_some() {
                            let mut lines = rendered.lines();
                            if let Some(first) = lines.next()
                                && !write_line_bytes(writer, first.as_bytes(), b"\n")?
                            {
                                return Ok(());
                            }
                            for line in lines {
                                let padded = format!("{graph_padding}{line}");
                                if !write_line_bytes(writer, padded.as_bytes(), b"\n")? {
                                    return Ok(());
                                }
                            }
                            if !write_line_bytes(writer, graph_padding.as_bytes(), b"\n")? {
                                return Ok(());
                            }
                        } else {
                            let suffix: &[u8] = if ends_nl { b"\n" } else { b"\n\n" };
                            if !write_line_bytes(writer, rendered.as_bytes(), suffix)? {
                                return Ok(());
                            }
                        }
                    }
                    FormatType::Custom { .. } => {
                        if !write_line_bytes(writer, rendered.as_bytes(), b"\n")? {
                            return Ok(());
                        }
                    }
                    FormatType::Silent => {}
                    FormatType::Separator => {
                        if !write_line_bytes(writer, b"", b"\n")? {
                            return Ok(());
                        }
                    }
                }
            }
        } else {
            // `--graph` without `--pretty`: prefix the plain commit line.
            let commit_line = if let Some(entries) = &result.entries
                && let Some(entry) = entries.get(idx)
            {
                result.format_one(entry)
            } else {
                commit.id.to_string()
            };
            let full_line = format!("{prefix}{commit_line}");
            if !write_line_bytes(writer, full_line.as_bytes(), b"\n")? {
                return Ok(());
            }
        }

        if let Some(render) = graph_render {
            for trailing in render.trailing {
                if !write_line_bytes(writer, trailing.as_bytes(), b"\n")? {
                    return Ok(());
                }
            }
        }
    }

    let show_object_names = !result.no_object_names;
    for object in &result.objects {
        let line = format_rev_list_object(object, show_object_names);
        if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
            return Ok(());
        }
    }
    let _ = write_missing_and_omitted_lf(writer, result)?;
    Ok(())
}

fn write_rev_list_header_output<W: Write>(
    writer: &mut W,
    result: &RevListOutput,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    let storage = ClientStorage::try_init(path::objects())?;
    write_rev_list_header_output_with_source(writer, result, &storage, budget)
}

pub(super) fn write_rev_list_header_output_with_source<W: Write, S: ObjectWalkSource>(
    writer: &mut W,
    result: &RevListOutput,
    source: &S,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    let show_object_names = !result.no_object_names;
    if let Some(events) = &result.events {
        if result.in_commit_order {
            if result.reverse {
                if !result.write_header_boundary(writer, source, budget, true)? {
                    return Ok(());
                }
            } else if result.objects_edge
                && !result.write_header_boundary(writer, source, budget, false)?
            {
                return Ok(());
            }
            for event in events {
                match event {
                    RevListEvent::Commit(idx) => {
                        if !result.write_header_commit_at(writer, source, budget, *idx)? {
                            return Ok(());
                        }
                    }
                    RevListEvent::Object(obj_idx) => {
                        if let Some(object) = result.objects.get(*obj_idx) {
                            let line = format_rev_list_object(object, show_object_names);
                            if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                                return Ok(());
                            }
                        }
                    }
                }
            }
            if !result.reverse
                && !result.objects_edge
                && !result.write_header_boundary(writer, source, budget, false)?
            {
                return Ok(());
            }
        } else {
            if result.reverse {
                if !result.write_header_boundary(writer, source, budget, true)? {
                    return Ok(());
                }
            } else if result.objects_edge
                && !result.write_header_boundary(writer, source, budget, false)?
            {
                return Ok(());
            }
            for event in events {
                if let RevListEvent::Commit(idx) = event
                    && !result.write_header_commit_at(writer, source, budget, *idx)?
                {
                    return Ok(());
                }
            }
            if !result.reverse
                && !result.objects_edge
                && !result.write_header_boundary(writer, source, budget, false)?
            {
                return Ok(());
            }
            for event in events {
                if let RevListEvent::Object(obj_idx) = event
                    && let Some(object) = result.objects.get(*obj_idx)
                {
                    let line = format_rev_list_object(object, show_object_names);
                    if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                        return Ok(());
                    }
                }
            }
        }
    } else {
        if result.reverse {
            if !result.write_header_boundary(writer, source, budget, true)?
                || !result.write_header_listed(writer, source, budget)?
            {
                return Ok(());
            }
        } else if result.objects_edge {
            if !result.write_header_boundary(writer, source, budget, false)?
                || !result.write_header_listed(writer, source, budget)?
            {
                return Ok(());
            }
        } else if !result.write_header_listed(writer, source, budget)?
            || !result.write_header_boundary(writer, source, budget, false)?
        {
            return Ok(());
        }
        for object in &result.objects {
            let line = format_rev_list_object(object, show_object_names);
            if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
                return Ok(());
            }
        }
    }
    if !write_missing_and_omitted_lf(writer, result)? {
        return Ok(());
    }
    Ok(())
}

fn write_rev_list_nul_output<W: Write>(writer: &mut W, result: &RevListOutput) -> CliResult<()> {
    let show_object_names = !result.no_object_names;
    if let Some(events) = &result.events {
        if result.in_commit_order {
            if result.reverse && !result.write_nul_boundary(writer, true)? {
                return Ok(());
            }
            for event in events {
                match event {
                    RevListEvent::Commit(idx) => {
                        if !result.write_nul_commit_at(writer, *idx)? {
                            return Ok(());
                        }
                    }
                    RevListEvent::Object(obj_idx) => {
                        if let Some(object) = result.objects.get(*obj_idx) {
                            let framed = format_rev_list_object_nul(object, show_object_names);
                            if !write_line_bytes(writer, &framed, b"")? {
                                return Ok(());
                            }
                        }
                    }
                }
            }
            if !result.reverse && !result.write_nul_boundary(writer, false)? {
                return Ok(());
            }
        } else {
            if result.reverse && !result.write_nul_boundary(writer, true)? {
                return Ok(());
            }
            for event in events {
                if let RevListEvent::Commit(idx) = event
                    && !result.write_nul_commit_at(writer, *idx)?
                {
                    return Ok(());
                }
            }
            if !result.reverse && !result.write_nul_boundary(writer, false)? {
                return Ok(());
            }
            for event in events {
                if let RevListEvent::Object(obj_idx) = event
                    && let Some(object) = result.objects.get(*obj_idx)
                {
                    let framed = format_rev_list_object_nul(object, show_object_names);
                    if !write_line_bytes(writer, &framed, b"")? {
                        return Ok(());
                    }
                }
            }
        }
    } else {
        if result.reverse {
            if !result.write_nul_boundary(writer, true)? || !result.write_nul_listed(writer)? {
                return Ok(());
            }
        } else if !result.write_nul_listed(writer)? || !result.write_nul_boundary(writer, false)? {
            return Ok(());
        }
        for object in &result.objects {
            let framed = format_rev_list_object_nul(object, show_object_names);
            if !write_line_bytes(writer, &framed, b"")? {
                return Ok(());
            }
        }
    }
    if result.missing_print_info {
        for info in &result.missing_info {
            let framed = format_missing_info_nul(info);
            if !write_line_bytes(writer, &framed, b"")? {
                return Ok(());
            }
        }
    } else {
        for oid in &result.missing {
            let mut framed = Vec::with_capacity(oid.len() + 14);
            framed.extend_from_slice(oid.as_bytes());
            framed.push(0);
            framed.extend_from_slice(b"missing=yes\0");
            if !write_line_bytes(writer, &framed, b"")? {
                return Ok(());
            }
        }
    }
    for oid in &result.omitted {
        let line = format!("~{oid}");
        if !write_line_bytes(writer, line.as_bytes(), b"\n")? {
            return Ok(());
        }
    }
    Ok(())
}

pub(super) fn emit_human_rev_list(
    output: &OutputConfig,
    result: &RevListOutput,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    if output.quiet {
        Ok(())
    } else if result.count_only {
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        write_rev_list_count_fields(&mut writer, &result.count_fields)
    } else if result.header {
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        write_rev_list_header_output(&mut writer, result, budget)
    } else if result.nul_terminated {
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        write_rev_list_nul_output(&mut writer, result)
    } else if result.graph || result.pretty_spec.is_some() {
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        let use_color = match output.color {
            crate::utils::output::ColorChoice::Always => true,
            crate::utils::output::ColorChoice::Never => false,
            crate::utils::output::ColorChoice::Auto => {
                colored::control::SHOULD_COLORIZE.should_colorize()
            }
        };
        write_rev_list_formatted_or_graph_output(&mut writer, result, use_color)
    } else {
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        write_rev_list_plain_output(&mut writer, result)
    }
}

#[cfg(test)]
pub(super) fn write_rev_list_count<W: Write>(writer: &mut W, total: usize) -> CliResult<()> {
    write_rev_list_count_fields(writer, &[total])
}

pub(super) fn write_rev_list_count_fields<W: Write>(
    writer: &mut W,
    fields: &[usize],
) -> CliResult<()> {
    let count = fields
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\t");
    match writeln!(writer, "{count}") {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(
            CliError::fatal(format!("failed to write rev-list output: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
    }
}

#[cfg(test)]
pub(super) fn write_rev_list_output<W: Write>(writer: &mut W, commits: &[String]) -> CliResult<()> {
    for commit in commits {
        match writeln!(writer, "{commit}") {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) => {
                return Err(
                    CliError::fatal(format!("failed to write rev-list output: {error}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                );
            }
        }
    }
    Ok(())
}

pub(super) fn format_rev_list_entry(
    entry: &RevListEntry,
    show_parents: bool,
    show_children: bool,
    show_timestamp: bool,
    show_left_right: bool,
    show_cherry_mark: bool,
    show_cherry: bool,
) -> String {
    let mut fields = Vec::new();
    if show_timestamp && let Some(timestamp) = entry.timestamp {
        fields.push(timestamp.to_string());
    }
    fields.push(format_entry_commit(
        entry,
        show_left_right,
        show_cherry_mark,
        show_cherry,
    ));
    if show_parents {
        fields.extend(entry.parents.iter().cloned());
    }
    if show_children {
        fields.extend(entry.children.iter().cloned());
    }
    fields.join(" ")
}

/// Compute the commit prefix marker (`-`, `<`, `>`, `=`, `+`, or `""`)
/// matching Git's `rev-list` rendering rules (ADR-RL-09 / RL-14):
/// - Boundary commits always carry `-`.
/// - Under `--cherry-mark` or `--cherry`, equivalent commits carry `=`, while
///   non-equivalent commits carry `<`/`>` when `--left-right` is also active
///   and `+` otherwise.
/// - Under `--left-right` alone, commits carry `<`/`>` by side.
pub(super) fn commit_prefix_marker(
    boundary: bool,
    side: Option<RevListSide>,
    cherry_equivalent: Option<bool>,
    show_left_right: bool,
    show_cherry_mark: bool,
    show_cherry: bool,
) -> &'static str {
    // Boundary commits are always marked `-` and never carry side/cherry markers.
    if boundary {
        return "-";
    }
    if show_cherry_mark || show_cherry {
        if cherry_equivalent.unwrap_or(false) {
            "="
        } else if show_left_right {
            match side {
                Some(RevListSide::Left) => "<",
                Some(RevListSide::Right) => ">",
                None => "",
            }
        } else {
            "+"
        }
    } else if show_left_right {
        match side {
            Some(RevListSide::Left) => "<",
            Some(RevListSide::Right) => ">",
            None => "",
        }
    } else {
        ""
    }
}

fn format_entry_commit(
    entry: &RevListEntry,
    show_left_right: bool,
    show_cherry_mark: bool,
    show_cherry: bool,
) -> String {
    let marker = commit_prefix_marker(
        entry.boundary,
        entry.side,
        entry.cherry_equivalent,
        show_left_right,
        show_cherry_mark,
        show_cherry,
    );
    format!("{marker}{}", entry.commit)
}
