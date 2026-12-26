//! Formatting helpers for `libra log` output modes.
//!
//! Boundary: formatting consumes already-selected commits and decorations; revision
//! walking and filtering live elsewhere. Command log tests cover empty history,
//! decorate modes, date formats, and machine-readable output.

use chrono::{DateTime, Datelike, FixedOffset, Utc};
use colored::Colorize;
use git_internal::internal::object::commit::Commit;

use crate::utils::commit_msg::parse_commit_msg;

/// Named `--pretty=<preset>` formats distinct from the default (`Full`) and
/// `oneline`. `medium` is Git's default and maps to [`FormatType::Full`], so it
/// has no separate variant here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogPreset {
    /// `short`: commit + Author + indented subject (no Date, no body).
    Short,
    /// `full`: commit + Author + Commit + indented full message (no dates).
    Full,
    /// `fuller`: commit + Author/AuthorDate + Commit/CommitDate + full message.
    Fuller,
    /// `reference`: a one-line `<abbrev> (<subject>, <short-date>)`.
    Reference,
    /// `raw`: the commit object's headers (tree/parent/author/committer, raw
    /// timestamps, optional gpgsig) plus the indented message.
    Raw,
}

/// Terminator policy for custom `--pretty` / `--format` templates (ADR-I979-01).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminator {
    /// `format:<tmpl>`: separator semantics (no trailing newline per commit).
    None,
    /// `tformat:<tmpl>` and bare `<tmpl>`: terminate each commit with `\n`.
    Newline,
}

/// Supported log output formats.
#[derive(Clone)]
pub enum FormatType {
    Full,
    Oneline,
    Custom {
        template: String,
        terminator: Terminator,
    },
    Preset(LogPreset),
    /// `--format=` / `--format=tformat:` / `--pretty=`: no bytes per commit.
    Silent,
    /// `--format=format:`: only the separating newlines between commits.
    Separator,
}

/// Extra context supplied by the log renderer (graph/decorations).
pub struct FormatContext<'a> {
    pub graph_prefix: &'a str,
    pub decoration: &'a str,
    /// The same decorations wrapped in parentheses (and styled when colour is
    /// on), as the built-in presets and `%d` print them.
    pub decoration_wrapped: &'a str,
    /// SGR parameters for `commit <id>` (`color.diff.commit`); `None` keeps the
    /// legacy yellow styling.
    pub commit_color: Option<&'a str>,
    pub abbrev_len: usize,
    /// Pre-formatted parent or child commit ids (already abbreviated and
    /// space-joined) appended after the commit hash for `--parents`/`--children`
    /// in the full and oneline formats. Empty when neither flag is set.
    pub extra_hashes: &'a str,
    /// Note text attached to the commit (Git's `%N`), newline-terminated when
    /// non-empty. Empty when the commit has no note.
    pub notes: &'a str,
}

pub struct CommitFormatter {
    format: FormatType,
    /// `--date=<mode>` rendering mode for author/committer dates ("" = default).
    date_mode: String,
    /// Whether color placeholders such as `%Cred` / `%C(red)` should emit ANSI.
    color_enabled: bool,
    /// `--only-trailers`: show only the trailer block (selected keys; empty = all).
    only_trailers: Option<Vec<String>>,
}

impl CommitFormatter {
    pub fn new(format: FormatType) -> Self {
        Self {
            format,
            date_mode: String::new(),
            color_enabled: false,
            only_trailers: None,
        }
    }

    /// Set the `--date=<mode>` rendering mode applied to author/committer dates.
    pub fn with_date_mode(mut self, date_mode: String) -> Self {
        self.date_mode = date_mode;
        self
    }

    /// Enable color-sensitive placeholders (`%Cred`, `%C(<spec>)`, `%Creset`).
    pub fn with_color_enabled(mut self, color_enabled: bool) -> Self {
        self.color_enabled = color_enabled;
        self
    }

    pub fn format(&self, commit: &Commit, ctx: &FormatContext<'_>) -> String {
        match &self.format {
            FormatType::Full => self.format_full(commit, ctx),
            FormatType::Oneline => self.format_oneline(commit, ctx),
            FormatType::Custom { template, .. } => self.format_custom(commit, ctx, template),
            FormatType::Preset(preset) => self.format_preset(commit, ctx, *preset),
            FormatType::Silent | FormatType::Separator => String::new(),
        }
    }

    /// The `commit <hash>[ <extra>][ (<decoration>)]` header line shared by the
    /// full/short/full-preset/fuller formats. The hash honours `--abbrev`.
    fn format_header_line(&self, commit: &Commit, ctx: &FormatContext<'_>) -> String {
        let full_hash = commit.id.to_string();
        let display_hash = if ctx.abbrev_len < full_hash.len() {
            full_hash.chars().take(ctx.abbrev_len).collect::<String>()
        } else {
            full_hash
        };
        let commit_text = format!("commit {display_hash}");
        let commit_text = match ctx.commit_color {
            Some(sgr) => format!("\x1b[{sgr}m{commit_text}\x1b[m"),
            None => commit_text.yellow().to_string(),
        };
        let mut header = format!("{}{}", ctx.graph_prefix, commit_text);
        if !ctx.extra_hashes.is_empty() {
            header.push(' ');
            header.push_str(ctx.extra_hashes);
        }
        if !ctx.decoration.is_empty() {
            header.push_str(ctx.decoration_wrapped);
        }
        header
    }

    /// Indent every line of `msg` by four spaces (blank lines become `"    "`),
    /// matching Git's commit-message rendering in the medium/full formats.
    fn indent_message(&self, msg: &str) -> String {
        let mut out = String::new();
        for line in msg.lines() {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// `log --only-trailers` (Libra extension, lore.md §1.9): replace the
    /// indented message with the commit's qualifying trailer block — unfolded
    /// `Key: value` lines (plus separator-less recognized lines like
    /// `(cherry picked from commit …)` verbatim), optionally key-filtered.
    /// Empty for commits without a qualifying block.
    pub fn with_only_trailers(mut self, selected_keys: Vec<String>) -> Self {
        self.only_trailers = Some(selected_keys);
        self
    }

    fn only_trailers_body(&self, commit: &Commit, selected_keys: &[String]) -> String {
        let trailers = crate::internal::log::trailer::parse_trailers(&commit.message);
        let mut lines: Vec<String> = Vec::new();
        if selected_keys.is_empty() {
            // All keys: render the raw qualifying block (keeps recognized
            // separator-less lines verbatim).
            if let Some(block) = crate::internal::log::trailer::trailer_block(&commit.message) {
                lines = block;
            }
        } else {
            for trailer in &trailers {
                if selected_keys.iter().any(|key| trailer.key_matches(key)) {
                    lines.push(format!("{}: {}", trailer.key, trailer.value));
                }
            }
        }
        lines.join("\n")
    }

    fn format_full(&self, commit: &Commit, ctx: &FormatContext<'_>) -> String {
        let mut out = self.format_header_line(commit, ctx);
        out.push('\n');

        out.push_str(&format!(
            "Author: {} <{}>\n",
            commit.author.name.trim(),
            commit.author.email.trim()
        ));
        let formatted_date = if self.date_mode == "human" {
            format_timestamp_with_timezone(
                commit.committer.timestamp as i64,
                &commit.committer.timezone,
                &self.date_mode,
            )
        } else {
            format_timestamp_with(commit.committer.timestamp as i64, &self.date_mode)
        };
        out.push_str(&format!("Date:   {formatted_date}\n\n"));

        if let Some(selected_keys) = &self.only_trailers {
            let body = self.only_trailers_body(commit, selected_keys);
            out.push_str(&self.indent_message(&body));
            return out;
        }
        let (message, _) = parse_commit_msg(&commit.message);
        out.push_str(&self.indent_message(message));
        out
    }

    /// Render the `short` / `full` / `fuller` / `reference` / `raw` presets.
    fn format_preset(&self, commit: &Commit, ctx: &FormatContext<'_>, preset: LogPreset) -> String {
        match preset {
            LogPreset::Reference => self.format_reference(commit, ctx),
            LogPreset::Raw => self.format_raw(commit, ctx),
            LogPreset::Short | LogPreset::Full | LogPreset::Fuller => {
                let mut out = self.format_header_line(commit, ctx);
                out.push('\n');

                let author = format!(
                    "{} <{}>",
                    commit.author.name.trim(),
                    commit.author.email.trim()
                );
                let committer = format!(
                    "{} <{}>",
                    commit.committer.name.trim(),
                    commit.committer.email.trim()
                );
                match preset {
                    LogPreset::Short => out.push_str(&format!("Author: {author}\n\n")),
                    LogPreset::Full => {
                        out.push_str(&format!("Author: {author}\n"));
                        out.push_str(&format!("Commit: {committer}\n\n"));
                    }
                    LogPreset::Fuller => {
                        let author_date = if self.date_mode == "human" {
                            format_timestamp_with_timezone(
                                commit.author.timestamp as i64,
                                &commit.author.timezone,
                                &self.date_mode,
                            )
                        } else {
                            format_timestamp_with(commit.author.timestamp as i64, &self.date_mode)
                        };
                        let committer_date = if self.date_mode == "human" {
                            format_timestamp_with_timezone(
                                commit.committer.timestamp as i64,
                                &commit.committer.timezone,
                                &self.date_mode,
                            )
                        } else {
                            format_timestamp_with(
                                commit.committer.timestamp as i64,
                                &self.date_mode,
                            )
                        };
                        out.push_str(&format!("Author:     {author}\n"));
                        out.push_str(&format!("AuthorDate: {author_date}\n"));
                        out.push_str(&format!("Commit:     {committer}\n"));
                        out.push_str(&format!("CommitDate: {committer_date}\n\n"));
                    }
                    _ => unreachable!("only short/full/fuller reach this arm"),
                }

                let (message, _) = parse_commit_msg(&commit.message);
                if matches!(preset, LogPreset::Short) {
                    // `short` shows only the subject — the first line of the
                    // message, matching Git's title for the common case.
                    let subject = message.lines().next().unwrap_or("");
                    out.push_str(&self.indent_message(subject));
                } else {
                    out.push_str(&self.indent_message(message));
                }
                out
            }
        }
    }

    /// `reference`: `<abbrev> (<subject>, <author-date-short>)`.
    fn format_reference(&self, commit: &Commit, ctx: &FormatContext<'_>) -> String {
        let short_hash: String = commit.id.to_string().chars().take(ctx.abbrev_len).collect();
        let (message, _) = parse_commit_msg(&commit.message);
        let subject = message.lines().next().unwrap_or("");
        let date_mode = if self.date_mode.is_empty() || self.date_mode == "default" {
            "short"
        } else {
            &self.date_mode
        };
        let date = format_timestamp_with_timezone(
            commit.author.timestamp as i64,
            &commit.author.timezone,
            date_mode,
        );
        format!(
            "{}{} ({}, {})",
            ctx.graph_prefix,
            short_hash.yellow(),
            subject,
            date
        )
    }

    /// `raw`: the commit object's header lines (full hashes, raw timestamps,
    /// optional gpgsig) followed by the indented message. Timestamps render in
    /// UTC (`+0000`), matching the rest of `libra log`.
    fn format_raw(&self, commit: &Commit, ctx: &FormatContext<'_>) -> String {
        let mut header = format!(
            "{}{} {}",
            ctx.graph_prefix,
            "commit".yellow(),
            commit.id.to_string().yellow()
        );
        if !ctx.decoration.is_empty() {
            header.push_str(ctx.decoration_wrapped);
        }
        let mut out = header;
        out.push('\n');

        out.push_str(&format!("tree {}\n", commit.tree_id));
        for parent in &commit.parent_commit_ids {
            out.push_str(&format!("parent {parent}\n"));
        }
        out.push_str(&format!(
            "author {} <{}> {}\n",
            commit.author.name.trim(),
            commit.author.email.trim(),
            format_timestamp_with(commit.author.timestamp as i64, "raw")
        ));
        out.push_str(&format!(
            "committer {} <{}> {}\n",
            commit.committer.name.trim(),
            commit.committer.email.trim(),
            format_timestamp_with(commit.committer.timestamp as i64, "raw")
        ));

        let (message, signature) = parse_commit_msg(&commit.message);
        if let Some(signature) = signature {
            // Emit the stored gpgsig header block VERBATIM rather than
            // reconstructing it: the original bytes already carry the correct
            // header name (`gpgsig` or `gpgsig-sha256`) and single-space
            // continuation lines, so re-prefixing would double the spacing and
            // re-labelling could mislabel SHA-256 signatures. `signature` is the
            // captured body (`-----BEGIN…-----END…`), a subslice of
            // `commit.message`; the block runs from the start of the message
            // through the end of that body.
            if let Some(pos) = commit.message.find(signature) {
                out.push_str(&commit.message[..pos + signature.len()]);
                out.push('\n');
            }
        }

        out.push('\n');
        out.push_str(&self.indent_message(message));
        out
    }

    fn format_oneline(&self, commit: &Commit, ctx: &FormatContext<'_>) -> String {
        let short_hash = commit
            .id
            .to_string()
            .chars()
            .take(ctx.abbrev_len)
            .collect::<String>();
        let (subject, _) = parse_commit_msg(&commit.message);
        let first_line = subject.lines().next().unwrap_or("");

        // Parent/child ids (when `--parents`/`--children`) sit right after the
        // hash, before any ref decoration, matching Git.
        let hash_part = if ctx.extra_hashes.is_empty() {
            short_hash.yellow().to_string()
        } else {
            format!("{} {}", short_hash.yellow(), ctx.extra_hashes)
        };

        if ctx.decoration.is_empty() {
            format!("{}{} {}", ctx.graph_prefix, hash_part, first_line)
        } else {
            format!(
                "{}{}{} {}",
                ctx.graph_prefix, hash_part, ctx.decoration_wrapped, first_line
            )
        }
    }

    fn format_custom(&self, commit: &Commit, ctx: &FormatContext<'_>, template: &str) -> String {
        let commit_id = commit.id.to_string();
        let short_hash = commit_id.chars().take(ctx.abbrev_len).collect::<String>();
        let parent_ids = commit
            .parent_commit_ids
            .iter()
            .map(|parent| parent.to_string())
            .collect::<Vec<_>>();
        let parents = parent_ids.join(" ");
        let short_parents = parent_ids
            .iter()
            .map(|parent| parent.chars().take(ctx.abbrev_len).collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");
        let (message, _) = parse_commit_msg(&commit.message);
        let subject_line = message.lines().next().unwrap_or("");
        let body = pretty_message_body(message);
        let raw_body = pretty_raw_body(message);
        let decoration = if ctx.decoration.is_empty() {
            String::new()
        } else {
            ctx.decoration_wrapped.to_string()
        };
        let raw_decoration = ctx.decoration.to_string();
        let author_iso = format_strict_iso_with_timezone(
            commit.author.timestamp as i64,
            &commit.author.timezone,
        );
        let committer_iso = format_strict_iso_with_timezone(
            commit.committer.timestamp as i64,
            &commit.committer.timezone,
        );
        let author_date = format_timestamp_with_timezone(
            commit.author.timestamp as i64,
            &commit.author.timezone,
            &self.date_mode,
        );
        let committer_date = format_timestamp_with_timezone(
            commit.committer.timestamp as i64,
            &commit.committer.timezone,
            &self.date_mode,
        );
        let author_short_fixed = format_fixed_signature_date(
            commit.author.timestamp as i64,
            &commit.author.timezone,
            "short",
        );
        let committer_short_fixed = format_fixed_signature_date(
            commit.committer.timestamp as i64,
            &commit.committer.timezone,
            "short",
        );
        let author_iso_fixed = format_fixed_signature_date(
            commit.author.timestamp as i64,
            &commit.author.timezone,
            "iso",
        );
        let committer_iso_fixed = format_fixed_signature_date(
            commit.committer.timestamp as i64,
            &commit.committer.timezone,
            "iso",
        );
        let author_human_fixed = format_fixed_signature_date(
            commit.author.timestamp as i64,
            &commit.author.timezone,
            "human",
        );
        let committer_human_fixed = format_fixed_signature_date(
            commit.committer.timestamp as i64,
            &commit.committer.timezone,
            "human",
        );
        let author_ts = commit.author.timestamp.to_string();
        let committer_ts = commit.committer.timestamp.to_string();
        let filename_subject = subject_line.replace(' ', "-");

        let mut result = String::new();
        let mut wrap_directives = Vec::new();
        let mut idx = 0;
        while idx < template.len() {
            let Some(next) = template[idx..].chars().next() else {
                break;
            };
            if next != '%' {
                result.push(next);
                idx += next.len_utf8();
                continue;
            }

            let rest = &template[idx + 1..];
            if let Some((consumed, rendered)) = self.render_color_placeholder(rest) {
                result.push_str(&rendered);
                idx += 1 + consumed;
                continue;
            }
            if let Some((consumed, rendered)) = render_hex_placeholder(rest) {
                result.push_str(&rendered);
                idx += 1 + consumed;
                continue;
            }
            if let Some((consumed, spec)) = parse_wrap_placeholder(rest) {
                wrap_directives.push((result.len(), spec));
                idx += 1 + consumed;
                continue;
            }

            let replacement = if rest.starts_with("H") {
                Some((1, commit_id.as_str()))
            } else if rest.starts_with("h") {
                Some((1, short_hash.as_str()))
            } else if rest.starts_with("P") {
                Some((1, parents.as_str()))
            } else if rest.starts_with("p") {
                Some((1, short_parents.as_str()))
            } else if rest.starts_with("s") {
                Some((1, subject_line))
            } else if rest.starts_with("f") {
                Some((1, filename_subject.as_str()))
            } else if rest.starts_with("b") {
                Some((1, body.as_str()))
            } else if rest.starts_with("B") {
                Some((1, raw_body.as_str()))
            } else if rest.starts_with("N") {
                Some((1, ctx.notes))
            } else if rest.starts_with("n") {
                Some((1, "\n"))
            } else if rest.starts_with('%') {
                Some((1, "%"))
            } else if rest.starts_with("as") {
                Some((2, author_short_fixed.as_str()))
            } else if rest.starts_with("ai") {
                Some((2, author_iso_fixed.as_str()))
            } else if rest.starts_with("ah") {
                Some((2, author_human_fixed.as_str()))
            } else if rest.starts_with("cs") {
                Some((2, committer_short_fixed.as_str()))
            } else if rest.starts_with("ci") {
                Some((2, committer_iso_fixed.as_str()))
            } else if rest.starts_with("ch") {
                Some((2, committer_human_fixed.as_str()))
            } else if rest.starts_with("aI") {
                Some((2, author_iso.as_str()))
            } else if rest.starts_with("cI") {
                Some((2, committer_iso.as_str()))
            } else if rest.starts_with("at") {
                Some((2, author_ts.as_str()))
            } else if rest.starts_with("ct") {
                Some((2, committer_ts.as_str()))
            } else if rest.starts_with("an") {
                Some((2, commit.author.name.trim()))
            } else if rest.starts_with("ae") {
                Some((2, commit.author.email.trim()))
            } else if rest.starts_with("ad") {
                Some((2, author_date.as_str()))
            } else if rest.starts_with("cn") {
                Some((2, commit.committer.name.trim()))
            } else if rest.starts_with("ce") {
                Some((2, commit.committer.email.trim()))
            } else if rest.starts_with("cd") {
                Some((2, committer_date.as_str()))
            } else if rest.starts_with("D") {
                Some((1, raw_decoration.as_str()))
            } else if rest.starts_with("d") {
                Some((1, decoration.as_str()))
            } else if rest.starts_with("m") {
                Some((1, ">"))
            } else {
                None
            };

            if let Some((consumed, rendered)) = replacement {
                result.push_str(rendered);
                idx += 1 + consumed;
            } else {
                // Git leaves unknown pretty placeholders literal, e.g. `%q`.
                result.push('%');
                idx += 1;
            }
        }

        let result = wrap_custom_output(result, &wrap_directives);
        format!("{}{}", ctx.graph_prefix, result)
    }

    fn render_color_placeholder(&self, rest: &str) -> Option<(usize, String)> {
        if rest.starts_with("Creset") {
            return Some((
                "Creset".len(),
                if self.color_enabled {
                    "\x1b[m".to_string()
                } else {
                    String::new()
                },
            ));
        }

        for (name, code) in COLOR_SPECS {
            let token = format!("C{name}");
            if rest.starts_with(&token) {
                return Some((
                    token.len(),
                    if self.color_enabled {
                        ansi_code(code)
                    } else {
                        String::new()
                    },
                ));
            }
        }

        let after_open = rest.strip_prefix("C(")?;
        let close = after_open.find(')')?;
        let spec = &after_open[..close];
        let consumed = "C(".len() + close + 1;
        let (always, color_spec) = if let Some(color) = spec.strip_prefix("always,") {
            (true, color)
        } else if let Some(color) = spec.strip_prefix("auto,") {
            (false, color)
        } else {
            (false, spec)
        };
        let enabled = always || self.color_enabled;
        let rendered = if enabled {
            color_spec_to_ansi(color_spec.trim()).unwrap_or_default()
        } else {
            String::new()
        };
        Some((consumed, rendered))
    }
}

const COLOR_SPECS: &[(&str, &str)] = &[
    ("black", "30"),
    ("red", "31"),
    ("green", "32"),
    ("yellow", "33"),
    ("blue", "34"),
    ("magenta", "35"),
    ("cyan", "36"),
    ("white", "37"),
];

fn ansi_code(code: &str) -> String {
    format!("\x1b[{code}m")
}

fn color_spec_to_ansi(spec: &str) -> Option<String> {
    if spec == "reset" {
        return Some("\x1b[m".to_string());
    }
    COLOR_SPECS
        .iter()
        .find_map(|(name, code)| (*name == spec).then(|| ansi_code(code)))
}

fn render_hex_placeholder(rest: &str) -> Option<(usize, String)> {
    let bytes = rest.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'x' {
        return None;
    }
    let high = hex_value(bytes[1])?;
    let low = hex_value(bytes[2])?;
    let byte = (high << 4) | low;
    let mut rendered = String::new();
    rendered.push(char::from(byte));
    Some((3, rendered))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct WrapSpec {
    width: usize,
    indent1: usize,
    indent2: usize,
}

fn parse_wrap_component(component: Option<&str>) -> Option<usize> {
    match component {
        None | Some("") => Some(0),
        Some(value) if value.bytes().all(|byte| byte.is_ascii_digit()) => value.parse().ok(),
        Some(_) => None,
    }
}

/// Parse `%w` arguments; malformed and negative components remain literal.
fn parse_wrap_placeholder(rest: &str) -> Option<(usize, WrapSpec)> {
    let after_open = rest.strip_prefix("w(")?;
    let close = after_open.find(')')?;
    let mut components = after_open[..close].split(',');
    let width = parse_wrap_component(components.next())?;
    let indent1 = parse_wrap_component(components.next())?;
    let indent2 = parse_wrap_component(components.next())?;
    if components.next().is_some() {
        return None;
    }

    Some((
        "w(".len() + close + 1,
        WrapSpec {
            width,
            indent1,
            indent2,
        },
    ))
}

/// Apply `%w` after placeholder expansion, retaining text before the first directive.
fn wrap_custom_output(rendered: String, directives: &[(usize, WrapSpec)]) -> String {
    if directives.is_empty() {
        return rendered;
    }

    let mut output = String::with_capacity(rendered.len());
    let mut line = String::new();
    let mut active = None;
    let mut next_directive = 0;
    let mut column = 0usize;
    let mut pending_indent = 0usize;
    let mut last_space = None;

    for (offset, ch) in rendered.char_indices() {
        while let Some((directive_offset, spec)) = directives.get(next_directive).copied() {
            if directive_offset != offset {
                break;
            }
            active = Some(spec);
            next_directive += 1;
            last_space = None;
            pending_indent = if column == 0 { spec.indent1 } else { 0 };
        }

        if ch == '\n' {
            line.push('\n');
            output.push_str(&line);
            line.clear();
            column = 0;
            last_space = None;
            pending_indent = active.map_or(0, |spec| spec.indent2);
            continue;
        }

        if pending_indent > 0 && column == 0 {
            line.extend(std::iter::repeat_n(' ', pending_indent));
            column = pending_indent;
        }
        pending_indent = 0;

        if ch == ' ' && active.is_some_and(|spec| spec.width > 0) {
            last_space = Some(line.len());
        }
        line.push(ch);
        column += 1;

        let should_wrap = active.is_some_and(|spec| spec.width > 0 && column > spec.width);
        if should_wrap && let Some(space) = last_space.take() {
            let tail = line[space + 1..].to_string();
            line.truncate(space);
            output.push_str(&line);
            output.push('\n');
            line.clear();
            if let Some(spec) = active {
                line.extend(std::iter::repeat_n(' ', spec.indent2));
            }
            line.push_str(&tail);
            column = line.chars().count();
        }
    }

    output.push_str(&line);
    output
}

fn pretty_message_body(message: &str) -> String {
    message
        .split_once("\n\n")
        .map(|(_, body)| ensure_trailing_newline(body))
        .unwrap_or_default()
}

fn pretty_raw_body(message: &str) -> String {
    ensure_trailing_newline(message)
}

fn ensure_trailing_newline(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut output = text.to_string();
    if !output.ends_with('\n') {
        output.push('\n');
    }
    output
}

/// Render the Git `Notes:` block appended after a commit message when
/// `--notes` is active. Returns an empty string when `notes` is empty, so
/// callers can append unconditionally.
pub fn notes_block(notes: &str) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let mut block = String::from("\nNotes:\n");
    for line in notes.lines() {
        block.push_str("    ");
        block.push_str(line);
        block.push('\n');
    }
    block
}

fn format_strict_iso_with_timezone(timestamp: i64, timezone: &str) -> String {
    let Some(utc) = DateTime::<Utc>::from_timestamp(timestamp, 0) else {
        return timestamp.to_string();
    };
    let Some(offset_seconds) = parse_timezone_offset(timezone) else {
        return utc.format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    };
    let Some(offset) = FixedOffset::east_opt(offset_seconds) else {
        return utc.format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    };
    utc.with_timezone(&offset)
        .format("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

/// Pure Git `date.c:show_date_human` / `show_date_normal` formatting used by
/// `%ah`, `%ch`, and `--date=human` (single source of truth).
///
/// Compares the commit's wall-clock date in its signature timezone (`offset`)
/// against the caller's local clock (`now`), matching Git 2.56.0:
/// - Same year and same calendar day (`days == 0`): Git relative wording via
///   `relative_date_at` (including `"in the future"` for future timestamps).
/// - Same year and 1..=4 days ago: `"%a %H:%M"` when `offset` matches
///   `now.offset()`, otherwise `"%a %H:%M %z"`.
/// - Same year otherwise (5+ days ago or future day in the same year):
///   `"%a %b %-d %H:%M"` (no year, no timezone, no day padding).
/// - Different year (past or future): `"%b %-d %Y"` (no weekday, time, or tz).
fn format_human_date(timestamp: i64, offset: FixedOffset, now: DateTime<FixedOffset>) -> String {
    let Some(utc) = DateTime::<Utc>::from_timestamp(timestamp, 0) else {
        return timestamp.to_string();
    };
    let local = utc.with_timezone(&offset);
    if local.year() == now.year() {
        let days = i64::from(now.ordinal()) - i64::from(local.ordinal());
        if days == 0 {
            return crate::utils::text::relative_date_at(now.timestamp(), timestamp);
        }
        if (1..5).contains(&days) {
            if offset.local_minus_utc() == now.offset().local_minus_utc() {
                return local.format("%a %H:%M").to_string();
            }
            return local.format("%a %H:%M %z").to_string();
        }
        return local.format("%a %b %-d %H:%M").to_string();
    }
    local.format("%b %-d %Y").to_string()
}

/// Fixed date format for `%as`/`%ai`/`%ah`/`%cs`/`%ci`/`%ch` (Git's
/// `show_date` with the signature's own timezone, independent of `--date`).
fn format_fixed_signature_date(timestamp: i64, timezone: &str, mode: &str) -> String {
    let Some(utc) = DateTime::<Utc>::from_timestamp(timestamp, 0) else {
        return timestamp.to_string();
    };
    let offset_seconds = parse_timezone_offset(timezone).unwrap_or(0);
    let Some(offset) = FixedOffset::east_opt(offset_seconds) else {
        return utc
            .format(match mode {
                "short" => "%Y-%m-%d",
                "iso" => "%Y-%m-%d %H:%M:%S %z",
                _ => "%a %b %-d %H:%M:%S %Y %z",
            })
            .to_string();
    };
    let local = utc.with_timezone(&offset);
    match mode {
        "short" => local.format("%Y-%m-%d").to_string(),
        "iso" => local.format("%Y-%m-%d %H:%M:%S %z").to_string(),
        _ => format_human_date(
            timestamp,
            offset,
            crate::utils::approxidate::local_now_fixed(),
        ),
    }
}

/// Timezone-aware rendering for `%ad`/`%cd`: Git renders the commit's own
/// signature timezone, including `--date=human`.
pub fn medium_commit_block(commit: &Commit) -> String {
    let mut out = format!("commit {}\n", commit.id);
    out.push_str(&format!(
        "Author: {} <{}>\n",
        commit.author.name.trim(),
        commit.author.email.trim()
    ));
    out.push_str(&format!(
        "Date:   {}\n\n",
        format_timestamp_with_timezone(
            commit.author.timestamp as i64,
            &commit.author.timezone,
            "format:%a %b %e %H:%M:%S %Y %z",
        )
    ));
    let (message, _) = parse_commit_msg(&commit.message);
    for line in message.lines() {
        out.push_str(&format!("    {line}\n"));
    }
    out
}

pub fn format_timestamp_with_timezone(timestamp: i64, timezone: &str, mode: &str) -> String {
    let Some(utc) = DateTime::<Utc>::from_timestamp(timestamp, 0) else {
        return timestamp.to_string();
    };
    if mode.is_empty() || mode == "default" {
        return format_timestamp_with(timestamp, mode);
    }
    let offset_seconds = parse_timezone_offset(timezone).unwrap_or(0);
    let Some(offset) = FixedOffset::east_opt(offset_seconds) else {
        return format_timestamp_with(timestamp, mode);
    };
    let local = utc.with_timezone(&offset);
    if let Some(spec) = mode.strip_prefix("format:") {
        if chrono::format::StrftimeItems::new(spec)
            .any(|item| matches!(item, chrono::format::Item::Error))
        {
            return format_timestamp_with(timestamp, mode);
        }
        return local.format(spec).to_string();
    }
    match mode {
        "short" => local.format("%Y-%m-%d").to_string(),
        "iso" | "iso8601" => local.format("%Y-%m-%d %H:%M:%S %z").to_string(),
        "iso-strict" | "iso8601-strict" => local.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        "rfc" | "rfc2822" => local.format("%a, %d %b %Y %H:%M:%S %z").to_string(),
        "unix" => timestamp.to_string(),
        "raw" => format!("{timestamp} {timezone}"),
        "human" => format_human_date(
            timestamp,
            offset,
            crate::utils::approxidate::local_now_fixed(),
        ),
        _ => format_timestamp_with(timestamp, mode),
    }
}

fn parse_timezone_offset(timezone: &str) -> Option<i32> {
    let bytes = timezone.as_bytes();
    if bytes.len() != 5 || !matches!(bytes[0], b'+' | b'-') {
        return None;
    }
    if !bytes[1..].iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours = i32::from(bytes[1] - b'0') * 10 + i32::from(bytes[2] - b'0');
    let minutes = i32::from(bytes[3] - b'0') * 10 + i32::from(bytes[4] - b'0');
    if hours > 23 || minutes > 59 {
        return None;
    }
    let seconds = hours * 3600 + minutes * 60;
    Some(if bytes[0] == b'-' { -seconds } else { seconds })
}

pub fn format_timestamp(timestamp: i64) -> String {
    format_timestamp_with(timestamp, "")
}

/// Render a commit timestamp according to a `--date=<mode>` value. Supported
/// modes: `short`, `iso`/`iso8601`, `iso-strict`/`iso8601-strict`, `rfc`/`rfc2822`,
/// `unix`, `raw`; any other value (including "" and `default`) uses Git's default
/// `Day Mon DD HH:MM:SS YYYY +ZZZZ` form. Timestamps are rendered in UTC, so the
/// zone is always `+0000` (Libra stores a per-signature tz that this i64-only
/// entry point does not receive).
pub fn format_timestamp_with(timestamp: i64, mode: &str) -> String {
    let dt = DateTime::<Utc>::from_timestamp(timestamp, 0).unwrap_or(chrono::DateTime::UNIX_EPOCH);
    if let Some(spec) = mode.strip_prefix("format:") {
        // Git's `--date=format:<strftime>` passes the spec through verbatim
        // (case-sensitive, unlike the named modes). A bad specifier falls back
        // to the default form rather than panicking.
        if chrono::format::StrftimeItems::new(spec)
            .any(|item| matches!(item, chrono::format::Item::Error))
        {
            return format_timestamp(timestamp);
        }
        return dt.format(spec).to_string();
    }
    match mode {
        "short" => dt.format("%Y-%m-%d").to_string(),
        "iso" | "iso8601" => dt.format("%Y-%m-%d %H:%M:%S %z").to_string(),
        "iso-strict" | "iso8601-strict" => dt.to_rfc3339(),
        "rfc" | "rfc2822" => dt.to_rfc2822(),
        "unix" => timestamp.to_string(),
        "raw" => format!("{timestamp} +0000"),
        "local" => match crate::utils::approxidate::local_from_timestamp(timestamp) {
            chrono::LocalResult::Single(local) | chrono::LocalResult::Ambiguous(local, _) => {
                local.format("%Y-%m-%d %H:%M:%S %z").to_string()
            }
            chrono::LocalResult::None => dt
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %z")
                .to_string(),
        },
        "relative" => crate::utils::text::relative_date(timestamp),
        "human" => FixedOffset::east_opt(0)
            .map(|utc| {
                format_human_date(timestamp, utc, crate::utils::approxidate::local_now_fixed())
            })
            .unwrap_or_else(|| timestamp.to_string()),
        // Git's default date form does not zero-pad the day of month
        // (`Fri Jan 2 00:00:00 2026 +0000`), so `%d` would be wrong here.
        _ => dt.format("%a %b %-d %H:%M:%S %Y %z").to_string(),
    }
}

/// Parse a Git `--pretty` / `--format` string into a [`FormatType`].
pub fn parse_pretty_format(pretty: String) -> FormatType {
    match pretty.as_str() {
        "oneline" => FormatType::Oneline,
        "medium" => FormatType::Full,
        "" => FormatType::Silent,
        "tformat:" => FormatType::Silent,
        "format:" => FormatType::Separator,
        "short" => FormatType::Preset(LogPreset::Short),
        "full" => FormatType::Preset(LogPreset::Full),
        "fuller" => FormatType::Preset(LogPreset::Fuller),
        "reference" => FormatType::Preset(LogPreset::Reference),
        "raw" => FormatType::Preset(LogPreset::Raw),
        _ => {
            if let Some(fmt) = pretty.strip_prefix("format:") {
                FormatType::Custom {
                    template: fmt.to_string(),
                    terminator: Terminator::None,
                }
            } else if let Some(fmt) = pretty.strip_prefix("tformat:") {
                FormatType::Custom {
                    template: fmt.to_string(),
                    terminator: Terminator::Newline,
                }
            } else {
                FormatType::Custom {
                    template: pretty,
                    terminator: Terminator::Newline,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use git_internal::hash::ObjectHash;

    use super::*;

    fn build_commit(message: &str) -> Commit {
        let mut commit = Commit::from_tree_id(
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            vec![],
            message,
        );
        commit.author.name = "Alice".into();
        commit.author.email = "alice@test.com".into();
        commit.author.timestamp = 1_600_000_000;
        commit.committer.name = "Alice".into();
        commit.committer.email = "alice@test.com".into();
        commit.committer.timestamp = 1_700_000_000;
        commit
    }

    #[test]
    fn format_custom_short_hash() {
        let commit = build_commit("Test subject");
        let formatter = CommitFormatter::new(FormatType::Custom {
            template: "%h - %s".into(),
            terminator: Terminator::Newline,
        });
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",

            commit_color: None,
            abbrev_len: 7,
            notes: "",
            extra_hashes: "",
        };
        let out = formatter.format(&commit, &ctx);
        assert!(out.contains(" - Test subject"));
        assert!(out.split_whitespace().next().unwrap().len() <= 8);
    }

    #[test]
    fn custom_wrap_matches_git_controls() {
        let commit = build_commit("This is the sixth commit.");
        let render = |template: &str| {
            let formatter = CommitFormatter::new(FormatType::Custom {
                template: template.into(),
                terminator: Terminator::Newline,
            });
            let ctx = FormatContext {
                graph_prefix: "",
                decoration: "",
                decoration_wrapped: "",
                commit_color: None,
                abbrev_len: 7,
                notes: "",
                extra_hashes: "",
            };
            formatter.format(&commit, &ctx)
        };

        // Git 2.52.0.windows.1, captured in an isolated repository (I1261-01).
        let cases = [
            (
                "%w(11,1,2)This is the sixth commit.",
                " This is\n  the sixth\n  commit.",
            ),
            ("%w(11,1,2)%s", " This is\n  the sixth\n  commit."),
            ("%w(11,,)%s", "This is the\nsixth\ncommit."),
            ("%w(11,1,)%s", " This is\nthe sixth\ncommit."),
            ("%w(0,1,2)%s", " This is the sixth commit."),
            ("%w()%s", "This is the sixth commit."),
            ("%w(-1,1,2)%s", "%w(-1,1,2)This is the sixth commit."),
            ("%w(11,-1,2)%s", "%w(11,-1,2)This is the sixth commit."),
            ("%w(foo,1,2)%s", "%w(foo,1,2)This is the sixth commit."),
            ("abc %w(5)def ghi", "abc def\nghi"),
            ("%w(5)one two%w()three four", "one\ntwothree four"),
            ("%w()one two%w(5)three four", "one twothree\nfour"),
            ("%q", "%q"),
        ];

        for (template, expected) in cases {
            assert_eq!(render(template), expected, "template: {template}");
        }
    }

    #[test]
    fn format_custom_parent_placeholders() {
        let mut commit = build_commit("Child subject");
        let parent_a = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[2; 20]);
        let parent_b = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[3; 20]);
        commit.parent_commit_ids = vec![parent_a, parent_b];

        let formatter = CommitFormatter::new(FormatType::Custom {
            template: "%P|%p".into(),
            terminator: Terminator::Newline,
        });
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",

            commit_color: None,
            abbrev_len: 8,
            notes: "",
            extra_hashes: "",
        };

        let out = formatter.format(&commit, &ctx);
        assert_eq!(
            out,
            format!(
                "{} {}|{} {}",
                parent_a,
                parent_b,
                parent_a.to_string().chars().take(8).collect::<String>(),
                parent_b.to_string().chars().take(8).collect::<String>()
            )
        );

        let root = build_commit("Root subject");
        let out = formatter.format(&root, &ctx);
        assert_eq!(out, "|");
    }

    #[test]
    fn format_raw_emits_gpgsig_header_verbatim() {
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",

            commit_color: None,
            abbrev_len: 7,
            notes: "",
            extra_hashes: "",
        };
        let raw = CommitFormatter::new(FormatType::Preset(LogPreset::Raw));

        // A PGP-signed commit: the stored gpgsig block has single-space
        // continuation lines. `raw` must emit it verbatim (no doubled spaces).
        let signed = build_commit(
            "gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQsig0\n iQsig1\n -----END PGP SIGNATURE-----\n\nSubject line",
        );
        let out = raw.format(&signed, &ctx);
        assert!(
            out.contains(
                "gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQsig0\n iQsig1\n -----END PGP SIGNATURE-----\n"
            ),
            "gpgsig block must be verbatim (single-space continuation): {out}"
        );
        assert!(
            !out.contains("  iQsig0"),
            "continuation lines must not be double-spaced: {out}"
        );
        assert!(out.contains("    Subject line"), "indented message: {out}");
        assert!(out.contains("\ntree "), "raw tree line: {out}");

        // A SHA-256 signature keeps its `gpgsig-sha256` header (not relabelled).
        let signed_256 = build_commit(
            "gpgsig-sha256 -----BEGIN PGP SIGNATURE-----\n iQ256\n -----END PGP SIGNATURE-----\n\nSubject",
        );
        let out_256 = raw.format(&signed_256, &ctx);
        assert!(
            out_256.contains("gpgsig-sha256 -----BEGIN PGP SIGNATURE-----"),
            "SHA-256 signature header must not be relabelled as gpgsig: {out_256}"
        );
    }

    #[test]
    fn format_custom_all_placeholders() {
        let mut commit = build_commit("Fancy subject line");
        commit.author.name = "Author Name".into();
        commit.author.email = "author@test.com".into();
        commit.author.timestamp = 1_600_000_000;
        commit.committer.name = "Committer Name".into();
        commit.committer.email = "committer@test.com".into();
        commit.committer.timestamp = 1_700_000_000;

        let formatter = CommitFormatter::new(FormatType::Custom {
            template: "%H %h %s %f %an %ae %ad %cn %ce %cd %d".into(),
            terminator: Terminator::Newline,
        });
        let ctx = FormatContext {
            graph_prefix: "* ",
            decoration: "tag: v1.0",
            decoration_wrapped: " (tag: v1.0)",

            commit_color: None,
            abbrev_len: 8,
            notes: "",
            extra_hashes: "",
        };

        let out = formatter.format(&commit, &ctx);
        let full_hash = commit.id.to_string();
        let short_hash = full_hash.chars().take(ctx.abbrev_len).collect::<String>();
        let author_date = format_timestamp(commit.author.timestamp as i64);
        let committer_date = format_timestamp(commit.committer.timestamp as i64);

        assert!(out.starts_with("* "));
        assert!(out.contains(&full_hash));
        assert!(out.contains(&short_hash));
        assert!(out.contains("Fancy subject line"));
        assert!(out.contains("Fancy-subject-line"));
        assert!(out.contains(commit.author.name.trim()));
        assert!(out.contains(commit.author.email.trim()));
        assert!(out.contains(&author_date));
        assert!(out.contains(commit.committer.name.trim()));
        assert!(out.contains(commit.committer.email.trim()));
        assert!(out.contains(&committer_date));
        assert!(out.contains(" (tag: v1.0)"));
        assert_ne!(author_date, committer_date);
    }

    #[test]
    fn format_timestamp_with_modes() {
        // 2020-09-13 12:26:40 UTC.
        let ts = 1_600_000_000;
        assert_eq!(format_timestamp_with(ts, "short"), "2020-09-13");
        assert_eq!(format_timestamp_with(ts, "unix"), "1600000000");
        assert_eq!(format_timestamp_with(ts, "raw"), "1600000000 +0000");
        assert_eq!(
            format_timestamp_with(ts, "iso"),
            "2020-09-13 12:26:40 +0000"
        );
        assert!(format_timestamp_with(ts, "iso-strict").starts_with("2020-09-13T12:26:40"));
        // Unknown / default fall back to the canonical form (same as the wrapper).
        assert_eq!(format_timestamp_with(ts, "bogus"), format_timestamp(ts));
        assert_eq!(format_timestamp_with(ts, ""), format_timestamp(ts));
    }

    #[test]
    fn body_placeholder_empty_without_body() {
        let commit = build_commit("only subject");
        let formatter = CommitFormatter::new(FormatType::Custom {
            template: "%b".into(),
            terminator: Terminator::None,
        });
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",
            commit_color: None,
            abbrev_len: 7,
            notes: "",
            extra_hashes: "",
        };
        assert_eq!(formatter.format(&commit, &ctx), "");
    }

    #[test]
    fn body_placeholder_ends_with_single_newline() {
        let commit = build_commit("only subject\n\nbody line");
        let formatter = CommitFormatter::new(FormatType::Custom {
            template: "%b".into(),
            terminator: Terminator::None,
        });
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",
            commit_color: None,
            abbrev_len: 7,
            notes: "",
            extra_hashes: "",
        };
        assert_eq!(formatter.format(&commit, &ctx), "body line\n");
    }
}

#[cfg(test)]
mod fixed_date_tests {
    use git_internal::hash::ObjectHash;

    use super::*;

    fn fixed_commit() -> Commit {
        let mut commit = Commit::from_tree_id(
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            vec![],
            "Subject",
        );
        commit.author.name = "Alice".into();
        commit.author.email = "alice@test.com".into();
        commit.author.timestamp = 1_600_000_000;
        commit.author.timezone = "+0200".into();
        commit.committer.name = "Alice".into();
        commit.committer.email = "alice@test.com".into();
        commit.committer.timestamp = 1_700_000_000;
        commit.committer.timezone = "-0330".into();
        commit
    }

    fn render(template: &str, date_mode: &str) -> String {
        let formatter = CommitFormatter::new(FormatType::Custom {
            template: template.into(),
            terminator: Terminator::Newline,
        })
        .with_date_mode(date_mode.to_string());
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",
            commit_color: None,
            abbrev_len: 7,
            notes: "",
            extra_hashes: "",
        };
        formatter.format(&fixed_commit(), &ctx)
    }

    #[test]
    fn fixed_as_short_author() {
        assert_eq!(render("%as", ""), "2020-09-13");
    }

    #[test]
    fn fixed_cs_short_committer() {
        assert_eq!(render("%cs", ""), "2023-11-14");
    }

    #[test]
    fn fixed_ai_iso_author() {
        assert_eq!(render("%ai", ""), "2020-09-13 14:26:40 +0200");
    }

    #[test]
    fn fixed_ci_iso_committer() {
        assert_eq!(render("%ci", ""), "2023-11-14 18:43:20 -0330");
    }

    #[test]
    fn fixed_ah_human_author() {
        assert_eq!(render("%ah", ""), "Sep 13 2020");
    }

    #[test]
    fn fixed_ch_human_committer() {
        assert_eq!(render("%ch", ""), "Nov 14 2023");
    }

    #[test]
    fn fixed_tformat_matches_reference_without_decoration() {
        let commit = fixed_commit();
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "HEAD -> main",
            decoration_wrapped: " (HEAD -> main)",
            commit_color: None,
            abbrev_len: 7,
            notes: "",
            extra_hashes: "",
        };
        let tformat = CommitFormatter::new(parse_pretty_format("tformat:%h (%s, %as)".into()))
            .format(&commit, &ctx);
        let reference =
            CommitFormatter::new(FormatType::Preset(LogPreset::Reference)).format(&commit, &ctx);
        assert_eq!(tformat.trim_end(), reference.trim_end());
        assert!(!tformat.contains("HEAD"), "decoration must not leak");
    }

    #[test]
    fn date_modes_match_fixed_signature_tokens() {
        for (mode, token) in [
            ("short", "%as"),
            ("iso", "%ai"),
            ("human", "%ah"),
            ("iso-strict", "%aI"),
        ] {
            assert_eq!(
                render("%ad", mode),
                render(token, ""),
                "%ad --date={mode} must match {token}"
            );
            assert_eq!(
                render("%cd", mode),
                render(&token.replace('a', "c"), ""),
                "%cd --date={mode} must match committer token"
            );
        }
    }

    #[test]
    fn fixed_tokens_bypass_date_mode() {
        for template in ["%as", "%cs", "%ai", "%ci", "%ah", "%ch"] {
            assert_eq!(
                render(template, "raw"),
                render(template, ""),
                "{template} must ignore --date"
            );
        }
    }

    #[test]
    fn ad_cd_respect_date_mode_and_unknown_q_is_literal() {
        assert_eq!(render("%ad", "format:%Y/%m/%d"), "2020/09/13");
        assert_eq!(render("%cd", "format:%Y/%m/%d"), "2023/11/14");
        assert_eq!(render("%q", ""), "%q");
    }

    #[test]
    fn format_human_date_all_git_boundaries() {
        let utc = FixedOffset::east_opt(0).unwrap();
        let plus_0500 = FixedOffset::east_opt(5 * 3600).unwrap();
        let minus_0500 = FixedOffset::west_opt(5 * 3600).unwrap();
        let plus_0800 = FixedOffset::east_opt(8 * 3600).unwrap();

        // Fixed reference clock: 2026-12-05 20:50:00 +0000.
        let now_utc = DateTime::parse_from_rfc3339("2026-12-05T20:50:00+00:00").unwrap();
        let now_ts = now_utc.timestamp();

        // Same day, past: exact Git show_date_relative thresholds.
        assert_eq!(format_human_date(now_ts, utc, now_utc), "0 seconds ago");
        assert_eq!(format_human_date(now_ts - 1, utc, now_utc), "1 second ago");
        assert_eq!(
            format_human_date(now_ts - 89, utc, now_utc),
            "89 seconds ago"
        );
        assert_eq!(
            format_human_date(now_ts - 90, utc, now_utc),
            "2 minutes ago"
        );
        assert_eq!(
            format_human_date(now_ts - 13 * 60, utc, now_utc),
            "13 minutes ago"
        );
        assert_eq!(
            format_human_date(now_ts - 89 * 60, utc, now_utc),
            "89 minutes ago"
        );
        assert_eq!(
            format_human_date(now_ts - 90 * 60, utc, now_utc),
            "2 hours ago"
        );
        assert_eq!(
            format_human_date(now_ts - 20 * 3600 - 48 * 60, utc, now_utc),
            "21 hours ago"
        );

        // Same day, future: "in the future".
        assert_eq!(
            format_human_date(now_ts + 10, utc, now_utc),
            "in the future"
        );
        assert_eq!(
            format_human_date(now_ts + 3 * 3600, utc, now_utc),
            "in the future"
        );

        // 1..=4 days ago: "<Wday> HH:MM" when tz matches local, else "<Wday> HH:MM +ZZZZ".
        let yesterday_ts = DateTime::parse_from_rfc3339("2026-12-04T23:54:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(format_human_date(yesterday_ts, utc, now_utc), "Fri 23:54");

        let four_days_ts = DateTime::parse_from_rfc3339("2026-12-01T00:00:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(format_human_date(four_days_ts, utc, now_utc), "Tue 00:00");

        let four_days_minus5 = DateTime::parse_from_rfc3339("2026-12-01T00:00:00-05:00")
            .unwrap()
            .timestamp();
        assert_eq!(
            format_human_date(four_days_minus5, minus_0500, now_utc),
            "Tue 00:00 -0500"
        );

        // 5-day boundary: switches to "<Wday> <Mon> <D> HH:MM" (no tz, no day padding).
        let five_days_ts = DateTime::parse_from_rfc3339("2026-11-30T23:59:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(
            format_human_date(five_days_ts, utc, now_utc),
            "Mon Nov 30 23:59"
        );
        let five_days_plus5 = DateTime::parse_from_rfc3339("2026-11-30T23:59:00+05:00")
            .unwrap()
            .timestamp();
        assert_eq!(
            format_human_date(five_days_plus5, plus_0500, now_utc),
            "Mon Nov 30 23:59"
        );

        // Same year, > 180 days ago and single-digit day: no space-padding on day.
        let jan1_ts = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(format_human_date(jan1_ts, utc, now_utc), "Thu Jan 1 00:00");

        // Same year, future calendar day: "<Wday> <Mon> <D> HH:MM".
        let next_day_ts = DateTime::parse_from_rfc3339("2026-12-06T00:49:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(
            format_human_date(next_day_ts, utc, now_utc),
            "Sun Dec 6 00:49"
        );

        // Different year (past and future) with single-digit day: "<Mon> <D> <YYYY>".
        let old_ts = DateTime::parse_from_rfc3339("2020-09-03T12:00:00+02:00")
            .unwrap()
            .timestamp();
        let plus_0200 = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(format_human_date(old_ts, plus_0200, now_utc), "Sep 3 2020");

        let next_year_ts = DateTime::parse_from_rfc3339("2027-01-01T12:00:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(format_human_date(next_year_ts, utc, now_utc), "Jan 1 2027");

        // Non-UTC local timezone: 2h ago on same local calendar day vs yesterday in UTC.
        let now_plus8 = DateTime::parse_from_rfc3339("2026-12-06T04:50:00+08:00").unwrap();
        let two_hours_ago = now_plus8.timestamp() - 2 * 3600;
        assert_eq!(
            format_human_date(two_hours_ago, plus_0800, now_plus8),
            "2 hours ago"
        );
        // Same instant in +0000 is Dec 5 18:50 (+0000), 1 day before local Dec 6 (+0800).
        assert_eq!(
            format_human_date(two_hours_ago, utc, now_plus8),
            "Sat 18:50 +0000"
        );

        // Leap year edge: 2024-03-01 vs 2024-02-29 is 1 day ago (within 1..5 days).
        let leap_now = DateTime::parse_from_rfc3339("2024-03-01T10:00:00+00:00").unwrap();
        let leap_day = DateTime::parse_from_rfc3339("2024-02-29T09:15:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(format_human_date(leap_day, utc, leap_now), "Thu 09:15");
    }

    #[test]
    fn reference_preset_honors_author_timezone_across_utc_midnight() {
        let mut commit = fixed_commit();
        commit.author.timestamp = DateTime::parse_from_rfc3339("2026-12-08T23:02:00+00:00")
            .unwrap()
            .timestamp() as usize;
        commit.author.timezone = "+0800".into();
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",
            commit_color: None,
            abbrev_len: 7,
            notes: "",
            extra_hashes: "",
        };
        let reference =
            CommitFormatter::new(FormatType::Preset(LogPreset::Reference)).format(&commit, &ctx);
        let tformat = CommitFormatter::new(parse_pretty_format("tformat:%h (%s, %as)".into()))
            .format(&commit, &ctx);
        assert!(
            reference.contains("(Subject, 2026-12-09)"),
            "expected +0800 local date 2026-12-09 instead of UTC 2026-12-08: {reference}"
        );
        assert_eq!(reference.trim_end(), tformat.trim_end());
    }
}
