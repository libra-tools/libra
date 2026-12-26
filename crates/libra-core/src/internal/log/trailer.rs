//! Git-faithful commit-message trailer parsing (lore.md §1.9) — the shared
//! substrate for `log --trailer`/`--only-trailers`, `shortlog
//! --group=trailer:<key>`, and revision metadata (lore.md 1.10, landed:
//! `metadata --revision` reads trailers through
//! `parse_trailers_with_recognized`'s extra-keys hook).
//!
//! The rules mirror git's `trailer.c` (`git-interpret-trailers`), empirically
//! cross-checked against Git 2.43:
//!
//! - The candidate block is the LAST paragraph of the message (comment lines
//!   are transparent while locating it), and the first paragraph — the title —
//!   can never be a trailer block, so a single-paragraph message has none.
//! - A trailer line is `Key: value` where the key is one or more ASCII
//!   alphanumerics or `-` (git's `find_separator` accepts nothing else — a
//!   `Change_Id:` or non-ASCII key line is NOT a trailer), with optional
//!   spaces/tabs between the key and the `:`. An empty value is legal.
//! - A line starting with a space/tab continues the previous trailer
//!   (RFC-822 folding). For the qualification arithmetic, an attached
//!   continuation counts as NEITHER a trailer nor a non-trailer line (git
//!   resets `possible_continuation_lines` when a trailer is found); an orphan
//!   continuation counts as a non-trailer line.
//! - `#`-comment lines are ignored entirely (output and arithmetic).
//! - The block qualifies iff every counted line is a trailer, OR it contains a
//!   RECOGNIZED trailer (`Signed-off-by: `, `(cherry picked from commit `,
//!   plus any caller-supplied keys) and `trailer_lines * 3 >= non_trailer_lines`
//!   (git's "at least 25% trailers" rule).
//! - The `(cherry picked from commit …)` line is recognized for qualification
//!   and rendered by the RAW block accessor, but is NOT surfaced as a
//!   [`Trailer`] (it has no key/separator; exposing it as a pseudo-trailer
//!   would put a whitespace-and-parens "key" in structured output).
//!
//! Intentional simplifications vs `git-interpret-trailers` (documented in
//! docs/development/commands/log.md): no `trailer.separators` /
//! `trailer.<token>.*` config, no custom `core.commentChar`, no `---` divider
//! rule (patch-input only, never stored messages).

use crate::utils::commit_msg::parse_commit_msg;

/// One parsed trailer: `key` in its original spelling, `value` unfolded
/// (continuation lines joined with single spaces) and trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trailer {
    pub key: String,
    pub value: String,
}

impl Trailer {
    /// ASCII case-insensitive key comparison (`--trailer reviewed-by` matches
    /// `Reviewed-by`), matching the existing shortlog behavior.
    pub fn key_matches(&self, key: &str) -> bool {
        self.key.eq_ignore_ascii_case(key)
    }
}

/// Recognized Git-generated trailer prefixes (case-sensitive, exactly as
/// git's `trailer.c` matches them).
const RECOGNIZED_PREFIXES: [&str; 2] = ["Signed-off-by: ", "(cherry picked from commit "];

/// Whether `line` is a comment line (git's default `#` comment char).
fn is_comment(line: &str) -> bool {
    line.starts_with('#')
}

/// Whether `line` is blank (empty or whitespace-only).
fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// Split a candidate line at git's trailer separator: the key must be one or
/// more ASCII alphanumerics or `-`, optionally followed by spaces/tabs, then
/// `:`. Returns `(key, value)` with the value trimmed.
fn split_trailer_line(line: &str) -> Option<(&str, &str)> {
    let mut key_end = 0;
    for (idx, c) in line.char_indices() {
        if c.is_ascii_alphanumeric() || c == '-' {
            key_end = idx + c.len_utf8();
        } else {
            break;
        }
    }
    if key_end == 0 {
        return None;
    }
    let rest = &line[key_end..];
    let after_ws = rest.trim_start_matches([' ', '\t']);
    let value = after_ws.strip_prefix(':')?;
    Some((&line[..key_end], value.trim()))
}

/// The message's lines with any gpgsig block stripped and CRLF tolerated.
fn message_lines(message: &str) -> Vec<&str> {
    let (message, _sig) = parse_commit_msg(message);
    message
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// Locate the candidate trailer block: the last run of non-blank lines
/// (comment lines transparent — a trailing comment-only paragraph does not
/// hide the block), which must be preceded by a blank line and must not be
/// part of the first paragraph. Returns the line-index range.
fn locate_block(lines: &[&str]) -> Option<(usize, usize)> {
    // Walk back over trailing blanks AND comment lines to find the block end.
    let mut end = lines.len();
    while end > 0 && (is_blank(lines[end - 1]) || is_comment(lines[end - 1])) {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    // Walk back to the blank line preceding the block.
    let mut start = end;
    while start > 0 && !is_blank(lines[start - 1]) {
        start -= 1;
    }
    // Must be preceded by a blank line — i.e. not the very first paragraph
    // (the title can never be a trailer block).
    if start == 0 {
        return None;
    }
    Some((start, end))
}

/// Shared analysis: classify the candidate block and return, when it
/// QUALIFIES, `(raw_non_comment_lines, structured_trailers)`. One pass feeds
/// [`parse_trailers`], [`trailer_block`], and [`ends_with_trailer_block`] so
/// they can never disagree about qualification (e.g. a mixed block whose only
/// recognized line is a separator-less cherry-pick line qualifies for ALL of
/// them, even though it yields no structured [`Trailer`]).
fn analyze_block(
    message: &str,
    extra_recognized_keys: &[&str],
) -> Option<(Vec<String>, Vec<Trailer>)> {
    let lines = message_lines(message);
    let (start, end) = locate_block(&lines)?;

    let mut raw: Vec<String> = Vec::new();
    let mut trailers: Vec<Trailer> = Vec::new();
    let mut trailer_lines = 0usize;
    let mut non_trailer_lines = 0usize;
    let mut recognized = false;

    for line in &lines[start..end] {
        if is_comment(line) {
            continue; // transparent: neither output nor arithmetic
        }
        raw.push(line.to_string());
        if line.starts_with(' ') || line.starts_with('\t') {
            // Continuation: attaches to the previous trailer and counts as
            // NEITHER kind (git resets possible_continuation_lines); an orphan
            // continuation is a non-trailer line.
            if let Some(last) = trailers.last_mut() {
                let fragment = line.trim();
                if !fragment.is_empty() {
                    if !last.value.is_empty() {
                        last.value.push(' ');
                    }
                    last.value.push_str(fragment);
                }
            } else {
                non_trailer_lines += 1;
            }
            continue;
        }
        if RECOGNIZED_PREFIXES
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            recognized = true;
            trailer_lines += 1;
            // The cherry-pick line has no key/separator: it qualifies the
            // block and shows in the raw block, but is not a Trailer.
            if let Some((key, value)) = split_trailer_line(line) {
                trailers.push(Trailer {
                    key: key.to_string(),
                    value: value.to_string(),
                });
            }
            continue;
        }
        match split_trailer_line(line) {
            Some((key, value)) => {
                trailer_lines += 1;
                if extra_recognized_keys
                    .iter()
                    .any(|extra| key.eq_ignore_ascii_case(extra))
                {
                    recognized = true;
                }
                trailers.push(Trailer {
                    key: key.to_string(),
                    value: value.to_string(),
                });
            }
            None => non_trailer_lines += 1,
        }
    }

    // Qualification: all counted lines are trailers, or a recognized trailer
    // is present and trailers are at least 25% of the counted lines.
    let qualifies = trailer_lines > 0
        && (non_trailer_lines == 0 || (recognized && trailer_lines * 3 >= non_trailer_lines));
    if qualifies {
        Some((raw, trailers))
    } else {
        None
    }
}

/// Parse the message's qualifying trailer block into [`Trailer`]s (empty when
/// no block qualifies). See the module docs for the exact rules.
pub fn parse_trailers(message: &str) -> Vec<Trailer> {
    parse_trailers_with_recognized(message, &[])
}

/// [`parse_trailers`] with additional RECOGNIZED keys (ASCII case-insensitive)
/// that strengthen the qualification rule — the hook lore.md 1.10 uses for
/// config-recognized trailer keys. The extra keys do not change what parses as
/// a trailer line, only whether a mixed block qualifies.
pub fn parse_trailers_with_recognized(
    message: &str,
    extra_recognized_keys: &[&str],
) -> Vec<Trailer> {
    analyze_block(message, extra_recognized_keys)
        .map(|(_, trailers)| trailers)
        .unwrap_or_default()
}

/// The qualifying trailer block's RAW lines (comment lines excluded), for
/// verbatim `%(trailers)`-style rendering — includes separator-less recognized
/// lines like `(cherry picked from commit …)` that [`parse_trailers`] omits.
/// `None` when no block qualifies. Shares one analysis pass with
/// [`parse_trailers`], so the two can never disagree about qualification.
pub fn trailer_block(message: &str) -> Option<Vec<String>> {
    analyze_block(message, &[]).map(|(raw, _)| raw)
}

/// Error returned when a `--trailer <arg>` CLI argument violates Git's
/// `trailer.c` (`find_separator` / `parse_trailer`) syntax rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrailerArgError {
    /// The `--trailer` argument was empty (or contained only whitespace).
    #[error("empty --trailer argument")]
    Empty,
    /// A separator (`=` or `:`) appeared at the very start of the argument
    /// with no preceding key token.
    #[error("invalid trailer '{0}': missing key before separator")]
    MissingKey(String),
}

/// Parse and normalize a single `--trailer <token>[(=|:)<value>]` CLI argument
/// following Git's `trailer.c` (`find_separator` + `parse_trailer`) rules:
///
/// - Empty arguments fail with [`TrailerArgError::Empty`].
/// - A leading `=` or `:` fails with [`TrailerArgError::MissingKey`].
/// - Starting at byte 0, ASCII alphanumerics and `-` form the token, optionally
///   followed by ASCII spaces/tabs and then a `=` or `:` separator. The value
///   is everything after that first separator, trimmed.
/// - If the argument starts with whitespace or contains any non-token/non-space
///   character before a separator (such as `_` or a word after whitespace), the
///   entire trimmed string is treated as the token with an empty value.
/// - Output is `<token>: <value>` when the value is non-empty, or `<token>:`
///   when the value is empty.
pub fn parse_trailer_arg(arg: &str) -> Result<String, TrailerArgError> {
    if arg.is_empty() {
        return Err(TrailerArgError::Empty);
    }
    if arg.starts_with('=') || arg.starts_with(':') {
        return Err(TrailerArgError::MissingKey(arg.to_string()));
    }

    let bytes = arg.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    let token_end = i;
    let mut sep_idx = None;
    if token_end > 0 {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < bytes.len() && matches!(bytes[i], b'=' | b':') {
            sep_idx = Some(i);
        }
    }

    let (token, value) = match sep_idx {
        Some(sep) => (&arg[..token_end], arg[sep + 1..].trim()),
        None => {
            let trimmed = arg.trim();
            if trimmed.is_empty() {
                return Err(TrailerArgError::Empty);
            }
            (trimmed, "")
        }
    };

    if value.is_empty() {
        Ok(format!("{token}:"))
    } else {
        Ok(format!("{token}: {value}"))
    }
}

/// Whether the message already ends in a qualifying trailer block — used by
/// the commit writer to decide between appending INTO the block (single
/// newline) and opening a new paragraph (blank line), so `commit -s
/// --trailer` produces ONE Git-parseable block.
pub fn ends_with_trailer_block(message: &str) -> bool {
    analyze_block(message, &[]).is_some()
}

// ─────────────────────────────────────────────────────────────────────────────
// Git `trailer.*` configuration & `git interpret-trailers` engine (`GIC-02`)
// ─────────────────────────────────────────────────────────────────────────────

/// Placement rule configured by `trailer.where` / `trailer.<token>.where`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrailerWhere {
    #[default]
    End,
    Start,
    After,
    Before,
}

impl TrailerWhere {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "end" => Some(Self::End),
            "start" => Some(Self::Start),
            "after" => Some(Self::After),
            "before" => Some(Self::Before),
            _ => None,
        }
    }
}

/// Duplicate-handling rule configured by `trailer.ifexists` /
/// `trailer.<token>.ifexists`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrailerIfExists {
    #[default]
    AddIfDifferentNeighbor,
    AddIfDifferent,
    Add,
    Replace,
    DoNothing,
}

impl TrailerIfExists {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "addifdifferentneighbor" => Some(Self::AddIfDifferentNeighbor),
            "addifdifferent" => Some(Self::AddIfDifferent),
            "add" => Some(Self::Add),
            "replace" => Some(Self::Replace),
            "donothing" => Some(Self::DoNothing),
            _ => None,
        }
    }
}

/// Missing-key rule configured by `trailer.ifmissing` /
/// `trailer.<token>.ifmissing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrailerIfMissing {
    #[default]
    Add,
    DoNothing,
}

impl TrailerIfMissing {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "add" => Some(Self::Add),
            "donothing" => Some(Self::DoNothing),
            _ => None,
        }
    }
}

/// Per-token configuration from `trailer.<token>.*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrailerTokenConfig {
    pub token: String,
    pub key: Option<String>,
    pub where_: Option<TrailerWhere>,
    pub if_exists: Option<TrailerIfExists>,
    pub if_missing: Option<TrailerIfMissing>,
    pub command: Option<String>,
    pub cmd: Option<String>,
}

/// Resolved Git `trailer.*` configuration snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrailerConfig {
    pub default_where: TrailerWhere,
    pub default_if_exists: TrailerIfExists,
    pub default_if_missing: TrailerIfMissing,
    pub separators: String,
    pub tokens: Vec<TrailerTokenConfig>,
}

impl Default for TrailerConfig {
    fn default() -> Self {
        Self {
            default_where: TrailerWhere::End,
            default_if_exists: TrailerIfExists::AddIfDifferentNeighbor,
            default_if_missing: TrailerIfMissing::Add,
            separators: ":".to_string(),
            tokens: Vec::new(),
        }
    }
}

/// Error returned while reading `trailer.*` config or interpreting trailers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrailerConfigError {
    #[error("unknown value '{value}' for key '{key}'")]
    InvalidValue { key: String, value: String },
    #[error("{0}")]
    InvalidArg(#[from] TrailerArgError),
    #[error("trailer command for '{token}' failed: {detail}")]
    CommandFailed { token: String, detail: String },
    #[error("failed to read trailer configuration: {0}")]
    ReadFailed(String),
}

impl TrailerConfig {
    /// Parse cascaded `(key, value)` config entries (in Git evaluation order:
    /// system → global → local → CLI `-c`) into a [`TrailerConfig`].
    pub fn from_entries(entries: &[(String, String)]) -> Result<Self, TrailerConfigError> {
        let mut cfg = Self::default();
        for (raw_key, value) in entries {
            let Some((section, remainder)) = raw_key.split_once('.') else {
                continue;
            };
            if !section.eq_ignore_ascii_case("trailer") {
                continue;
            }
            if let Some((token, var)) = remainder.rsplit_once('.') {
                if token.is_empty() {
                    continue;
                }
                let idx = if let Some(pos) = cfg
                    .tokens
                    .iter()
                    .position(|t| t.token.eq_ignore_ascii_case(token))
                {
                    pos
                } else {
                    cfg.tokens.push(TrailerTokenConfig {
                        token: token.to_string(),
                        key: None,
                        where_: None,
                        if_exists: None,
                        if_missing: None,
                        command: None,
                        cmd: None,
                    });
                    cfg.tokens.len() - 1
                };
                let entry = &mut cfg.tokens[idx];
                match var.to_ascii_lowercase().as_str() {
                    "key" => entry.key = Some(value.clone()),
                    "where" => {
                        let parsed = TrailerWhere::parse(value).ok_or_else(|| {
                            TrailerConfigError::InvalidValue {
                                key: raw_key.clone(),
                                value: value.clone(),
                            }
                        })?;
                        entry.where_ = Some(parsed);
                    }
                    "ifexists" => {
                        let parsed = TrailerIfExists::parse(value).ok_or_else(|| {
                            TrailerConfigError::InvalidValue {
                                key: raw_key.clone(),
                                value: value.clone(),
                            }
                        })?;
                        entry.if_exists = Some(parsed);
                    }
                    "ifmissing" => {
                        let parsed = TrailerIfMissing::parse(value).ok_or_else(|| {
                            TrailerConfigError::InvalidValue {
                                key: raw_key.clone(),
                                value: value.clone(),
                            }
                        })?;
                        entry.if_missing = Some(parsed);
                    }
                    "command" => {
                        entry.command = Some(value.clone());
                        entry.cmd = None;
                    }
                    "cmd" => {
                        entry.cmd = Some(value.clone());
                        entry.command = None;
                    }
                    _ => {}
                }
            } else {
                match remainder.to_ascii_lowercase().as_str() {
                    "where" => {
                        cfg.default_where = TrailerWhere::parse(value).ok_or_else(|| {
                            TrailerConfigError::InvalidValue {
                                key: raw_key.clone(),
                                value: value.clone(),
                            }
                        })?;
                    }
                    "ifexists" => {
                        cfg.default_if_exists = TrailerIfExists::parse(value).ok_or_else(|| {
                            TrailerConfigError::InvalidValue {
                                key: raw_key.clone(),
                                value: value.clone(),
                            }
                        })?;
                    }
                    "ifmissing" => {
                        cfg.default_if_missing =
                            TrailerIfMissing::parse(value).ok_or_else(|| {
                                TrailerConfigError::InvalidValue {
                                    key: raw_key.clone(),
                                    value: value.clone(),
                                }
                            })?;
                    }
                    "separators" if !value.is_empty() => {
                        cfg.separators = value.clone();
                    }
                    _ => {}
                }
            }
        }
        Ok(cfg)
    }

    /// Default output separator character (first character of `trailer.separators`,
    /// defaulting to `':'`).
    pub fn default_separator(&self) -> char {
        self.separators.chars().next().unwrap_or(':')
    }

    /// Load cascaded `trailer.*` config (system → global → local → CLI `-c`)
    /// across both SQLite and Redb stores.
    pub async fn load(
        local_target: crate::internal::config::LocalIdentityTarget<'_>,
    ) -> Result<Self, TrailerConfigError> {
        let entries =
            crate::internal::config::read_cascaded_config_entries_by_prefix_tolerant_outer(
                local_target,
                "trailer.",
            )
            .await
            .map_err(|err| TrailerConfigError::ReadFailed(format!("{err:#}")))?;
        Self::from_entries(&entries)
    }
}

/// Split a configured `trailer.<token>.key` string into
/// `(base_key, space_before_sep, optional_explicit_sep)`.
fn split_configured_key(raw: &str, separators: &str) -> (String, String, Option<char>) {
    let trimmed_end = raw.trim_end_matches([' ', '\t']);
    if let Some(last_ch) = trimmed_end.chars().last()
        && separators.contains(last_ch)
    {
        let before_sep = &trimmed_end[..trimmed_end.len() - last_ch.len_utf8()];
        let base_key = before_sep.trim_end_matches([' ', '\t']);
        let space_before_sep = &before_sep[base_key.len()..];
        return (
            base_key.to_string(),
            space_before_sep.to_string(),
            Some(last_ch),
        );
    }
    (trimmed_end.to_string(), String::new(), None)
}

fn split_trailer_line_with_separators<'a>(
    line: &'a str,
    separators: &str,
) -> Option<(&'a str, &'a str, char, &'a str)> {
    let mut key_end = 0usize;
    for (idx, c) in line.char_indices() {
        if c.is_ascii_alphanumeric() || c == '-' {
            key_end = idx + c.len_utf8();
        } else {
            break;
        }
    }
    if key_end == 0 {
        return None;
    }
    let rest = &line[key_end..];
    let after_ws = rest.trim_start_matches([' ', '\t']);
    let ws_len = rest.len() - after_ws.len();
    let sep = after_ws.chars().next()?;
    if !separators.contains(sep) {
        return None;
    }
    let value = after_ws[sep.len_utf8()..].trim();
    Some((&line[..key_end], &rest[..ws_len], sep, value))
}

fn parse_cli_trailer_with_separators<'a>(
    arg: &'a str,
    separators: &str,
) -> Result<(&'a str, &'a str), TrailerArgError> {
    if arg.is_empty() {
        return Err(TrailerArgError::Empty);
    }
    if let Some(first) = arg.chars().next()
        && (first == '=' || separators.contains(first))
    {
        return Err(TrailerArgError::MissingKey(arg.to_string()));
    }

    let bytes = arg.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    let token_end = i;
    let mut sep_idx = None;
    let mut sep_len = 0usize;
    if token_end > 0 {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < bytes.len()
            && let Some(ch) = arg[i..].chars().next()
            && (ch == '=' || separators.contains(ch))
        {
            sep_idx = Some(i);
            sep_len = ch.len_utf8();
        }
    }
    match sep_idx {
        Some(sep) => Ok((&arg[..token_end], arg[sep + sep_len..].trim())),
        None => {
            let trimmed = arg.trim();
            if trimmed.is_empty() {
                return Err(TrailerArgError::Empty);
            }
            Ok((trimmed, ""))
        }
    }
}

#[derive(Debug, Clone)]
enum TrailerBlockItem {
    Trailer {
        key: String,
        space_before_sep: String,
        sep: char,
        value: String,
        /// Original raw lines if loaded untouched from an existing message
        /// (preserves multi-line continuation formatting when untouched).
        raw_lines: Option<Vec<String>>,
    },
    NonTrailer(String),
}

impl TrailerBlockItem {
    fn format_lines(&self) -> Vec<String> {
        match self {
            Self::NonTrailer(line) => vec![line.clone()],
            Self::Trailer {
                key,
                space_before_sep,
                sep,
                value,
                raw_lines,
            } => {
                if let Some(lines) = raw_lines {
                    return lines.clone();
                }
                let formatted = if value.is_empty() {
                    format!("{key}{space_before_sep}{sep}")
                } else if !space_before_sep.is_empty() {
                    format!("{key}{space_before_sep}{sep}{value}")
                } else {
                    format!("{key}{sep} {value}")
                };
                vec![formatted]
            }
        }
    }

    fn matches_key(&self, target: &str) -> bool {
        matches!(self, Self::Trailer { key, .. } if key.eq_ignore_ascii_case(target))
    }

    fn matches_key_and_value(&self, target_key: &str, target_value: &str) -> bool {
        matches!(
            self,
            Self::Trailer { key, value, .. }
                if key.eq_ignore_ascii_case(target_key) && value == target_value
        )
    }
}

fn find_matching_token<'a>(
    raw_token: &str,
    config: &'a TrailerConfig,
) -> Option<&'a TrailerTokenConfig> {
    // 1. Exact case-insensitive match on token name or configured key name.
    if let Some(found) = config.tokens.iter().find(|t| {
        t.token.eq_ignore_ascii_case(raw_token)
            || t.key.as_deref().is_some_and(|k| {
                let (base, _, _) = split_configured_key(k, &config.separators);
                base.eq_ignore_ascii_case(raw_token)
            })
    }) {
        return Some(found);
    }
    // 2. Prefix match (matching Git's `token_matches_item`), case-insensitive.
    let lower_tok = raw_token.to_ascii_lowercase();
    config.tokens.iter().find(|t| {
        t.token.to_ascii_lowercase().starts_with(&lower_tok)
            || t.key.as_deref().is_some_and(|k| {
                let (base, _, _) = split_configured_key(k, &config.separators);
                base.to_ascii_lowercase().starts_with(&lower_tok)
            })
    })
}

fn execute_trailer_command(
    token: &str,
    command: Option<&str>,
    cmd: Option<&str>,
    arg_value: &str,
) -> Result<String, TrailerConfigError> {
    let map_launch_error = |error: String| TrailerConfigError::CommandFailed {
        token: token.to_string(),
        detail: error,
    };
    let mut proc = if let Some(cmd_str) = cmd {
        let args = if arg_value.is_empty() {
            Vec::new()
        } else {
            vec![std::ffi::OsString::from(arg_value)]
        };
        crate::utils::shell_cmd::build_git_posix_shell_command(cmd_str, &args)
            .map_err(|error| map_launch_error(error.to_string()))?
    } else if let Some(command_str) = command {
        let script = crate::utils::shell_cmd::expand_git_posix_shell_placeholder(
            command_str,
            "$ARG",
            std::ffi::OsStr::new(arg_value),
        )
        .map_err(|error| map_launch_error(error.to_string()))?;
        crate::utils::shell_cmd::build_git_posix_shell_script(&script)
            .map_err(|error| map_launch_error(error.to_string()))?
    } else {
        return Ok(arg_value.to_string());
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;

        proc.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
    }
    let output = proc
        .output()
        .map_err(|error| map_launch_error(error.to_string()))?;
    if !output.status.success() {
        let stderr = crate::utils::shell_cmd::decode_windows_command_output(&output.stderr)
            .trim()
            .to_string();
        return Err(TrailerConfigError::CommandFailed {
            token: token.to_string(),
            detail: if stderr.is_empty() {
                format!("exited with {}", output.status)
            } else {
                stderr
            },
        });
    }
    let stdout = crate::utils::shell_cmd::decode_windows_command_output(&output.stdout);
    Ok(stdout.trim_end_matches(['\r', '\n']).to_string())
}

fn parse_existing_trailer_block(
    message: &str,
    config: &TrailerConfig,
) -> Option<(usize, usize, Vec<TrailerBlockItem>)> {
    let lines: Vec<&str> = message
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let (start, end) = locate_block(&lines)?;

    let extra_keys: Vec<String> = config
        .tokens
        .iter()
        .filter_map(|t| {
            t.key
                .as_deref()
                .map(|k| split_configured_key(k, &config.separators).0)
        })
        .collect();

    let mut items: Vec<TrailerBlockItem> = Vec::new();
    let mut trailer_lines = 0usize;
    let mut non_trailer_lines = 0usize;
    let mut recognized = false;

    for &line in &lines[start..end] {
        if is_comment(line) {
            items.push(TrailerBlockItem::NonTrailer(line.to_string()));
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(TrailerBlockItem::Trailer {
                value, raw_lines, ..
            }) = items.last_mut()
            {
                let fragment = line.trim();
                if !fragment.is_empty() {
                    if !value.is_empty() {
                        value.push(' ');
                    }
                    value.push_str(fragment);
                }
                if let Some(raw) = raw_lines {
                    raw.push(line.to_string());
                }
            } else {
                non_trailer_lines += 1;
                items.push(TrailerBlockItem::NonTrailer(line.to_string()));
            }
            continue;
        }
        if RECOGNIZED_PREFIXES
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            recognized = true;
            trailer_lines += 1;
            if let Some((key, space_before, sep, val)) =
                split_trailer_line_with_separators(line, &config.separators)
            {
                items.push(TrailerBlockItem::Trailer {
                    key: key.to_string(),
                    space_before_sep: space_before.to_string(),
                    sep,
                    value: val.to_string(),
                    raw_lines: Some(vec![line.to_string()]),
                });
            } else {
                items.push(TrailerBlockItem::NonTrailer(line.to_string()));
            }
            continue;
        }
        match split_trailer_line_with_separators(line, &config.separators) {
            Some((key, space_before, sep, val)) => {
                trailer_lines += 1;
                if extra_keys.iter().any(|k| key.eq_ignore_ascii_case(k)) {
                    recognized = true;
                }
                items.push(TrailerBlockItem::Trailer {
                    key: key.to_string(),
                    space_before_sep: space_before.to_string(),
                    sep,
                    value: val.to_string(),
                    raw_lines: Some(vec![line.to_string()]),
                });
            }
            None => {
                non_trailer_lines += 1;
                items.push(TrailerBlockItem::NonTrailer(line.to_string()));
            }
        }
    }

    let qualifies = trailer_lines > 0
        && (non_trailer_lines == 0 || (recognized && trailer_lines * 3 >= non_trailer_lines));
    if qualifies {
        Some((start, end, items))
    } else {
        None
    }
}

struct IncomingTrailerOp {
    key: String,
    space_before_sep: String,
    sep: char,
    value: String,
    where_: TrailerWhere,
    if_exists: TrailerIfExists,
    if_missing: TrailerIfMissing,
}

fn apply_trailer_op(items: &mut Vec<TrailerBlockItem>, op: IncomingTrailerOp) {
    let exists_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| item.matches_key(&op.key).then_some(idx))
        .collect();
    let new_item = TrailerBlockItem::Trailer {
        key: op.key.clone(),
        space_before_sep: op.space_before_sep,
        sep: op.sep,
        value: op.value.clone(),
        raw_lines: None,
    };

    if exists_indices.is_empty() {
        match op.if_missing {
            TrailerIfMissing::DoNothing => return,
            TrailerIfMissing::Add => match op.where_ {
                TrailerWhere::End | TrailerWhere::After => items.push(new_item),
                TrailerWhere::Start | TrailerWhere::Before => items.insert(0, new_item),
            },
        }
        return;
    }

    match op.if_exists {
        TrailerIfExists::DoNothing => {}
        TrailerIfExists::AddIfDifferent => {
            if items
                .iter()
                .any(|item| item.matches_key_and_value(&op.key, &op.value))
            {
                return;
            }
            insert_trailer_at_where(items, new_item, op.where_, &exists_indices);
        }
        TrailerIfExists::AddIfDifferentNeighbor => {
            let neighbor_matches = match op.where_ {
                TrailerWhere::End => items
                    .last()
                    .is_some_and(|item| item.matches_key_and_value(&op.key, &op.value)),
                TrailerWhere::Start => items
                    .first()
                    .is_some_and(|item| item.matches_key_and_value(&op.key, &op.value)),
                TrailerWhere::After => exists_indices.last().is_some_and(|&idx| {
                    items
                        .get(idx)
                        .is_some_and(|item| item.matches_key_and_value(&op.key, &op.value))
                }),
                TrailerWhere::Before => exists_indices.first().is_some_and(|&idx| {
                    items
                        .get(idx)
                        .is_some_and(|item| item.matches_key_and_value(&op.key, &op.value))
                }),
            };
            if !neighbor_matches {
                insert_trailer_at_where(items, new_item, op.where_, &exists_indices);
            }
        }
        TrailerIfExists::Add => {
            insert_trailer_at_where(items, new_item, op.where_, &exists_indices);
        }
        TrailerIfExists::Replace => {
            let first_match = exists_indices.first().copied().unwrap_or(0);
            let mut removed_before_last = 0usize;
            let last_match = exists_indices.last().copied().unwrap_or(items.len());
            for &idx in &exists_indices {
                if idx < last_match {
                    removed_before_last += 1;
                }
            }
            items.retain(|item| !item.matches_key(&op.key));
            match op.where_ {
                TrailerWhere::End => items.push(new_item),
                TrailerWhere::Start => items.insert(0, new_item),
                TrailerWhere::Before => items.insert(first_match.min(items.len()), new_item),
                TrailerWhere::After => {
                    let pos = last_match
                        .saturating_sub(removed_before_last)
                        .min(items.len());
                    items.insert(pos, new_item);
                }
            }
        }
    }
}

fn insert_trailer_at_where(
    items: &mut Vec<TrailerBlockItem>,
    new_item: TrailerBlockItem,
    where_: TrailerWhere,
    exists_indices: &[usize],
) {
    match where_ {
        TrailerWhere::End => items.push(new_item),
        TrailerWhere::Start => items.insert(0, new_item),
        TrailerWhere::After => {
            if let Some(&last_idx) = exists_indices.last() {
                items.insert((last_idx + 1).min(items.len()), new_item);
            } else {
                items.push(new_item);
            }
        }
        TrailerWhere::Before => {
            if let Some(&first_idx) = exists_indices.first() {
                items.insert(first_idx.min(items.len()), new_item);
            } else {
                items.insert(0, new_item);
            }
        }
    }
}

/// Apply `git interpret-trailers` / `git commit --trailer` semantics to
/// `message` using `cli_args` and the cascaded [`TrailerConfig`].
pub fn interpret_trailers(
    message: &str,
    cli_args: &[String],
    config: &TrailerConfig,
) -> Result<String, TrailerConfigError> {
    if cli_args.is_empty() {
        return Ok(message.to_string());
    }

    let lines: Vec<&str> = message
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let (prefix_text, mut block_items, trailing_lines) =
        match parse_existing_trailer_block(message, config) {
            Some((start, end, items)) => {
                let mut prefix_end = start;
                while prefix_end > 0 && is_blank(lines[prefix_end - 1]) {
                    prefix_end -= 1;
                }
                let prefix = lines[..prefix_end].join("\n");
                let trailing: Vec<String> = lines[end..].iter().map(|s| (*s).to_string()).collect();
                (prefix, items, trailing)
            }
            None => (
                message.trim_end_matches(['\r', '\n']).to_string(),
                Vec::new(),
                Vec::new(),
            ),
        };

    let default_sep = config.default_separator();

    // 1. Configured `trailer.<token>.{command,cmd}` items run first (matching
    //    Git's `process_trailers` order: config items before CLI `--trailer` args).
    for token_cfg in &config.tokens {
        if token_cfg.command.is_none() && token_cfg.cmd.is_none() {
            continue;
        }
        let raw_key = token_cfg.key.as_deref().unwrap_or(&token_cfg.token);
        let (key_name, space_before_sep, explicit_sep) =
            split_configured_key(raw_key, &config.separators);
        let sep = explicit_sep.unwrap_or(default_sep);
        let val = execute_trailer_command(
            &token_cfg.token,
            token_cfg.command.as_deref(),
            token_cfg.cmd.as_deref(),
            "",
        )?;
        if val.is_empty() {
            continue;
        }
        apply_trailer_op(
            &mut block_items,
            IncomingTrailerOp {
                key: key_name,
                space_before_sep,
                sep,
                value: val,
                where_: token_cfg.where_.unwrap_or(config.default_where),
                if_exists: token_cfg.if_exists.unwrap_or(config.default_if_exists),
                if_missing: token_cfg.if_missing.unwrap_or(config.default_if_missing),
            },
        );
    }

    // 2. CLI `--trailer` operands in argv order.
    for arg in cli_args {
        let (raw_token, raw_val) = parse_cli_trailer_with_separators(arg, &config.separators)?;
        let matched = find_matching_token(raw_token, config);
        let (key_name, space_before_sep, sep, where_, if_exists, if_missing, value) =
            if let Some(token_cfg) = matched {
                let raw_key = token_cfg.key.as_deref().unwrap_or(&token_cfg.token);
                let (k, ws, explicit_sep) = split_configured_key(raw_key, &config.separators);
                let val = if token_cfg.command.is_some() || token_cfg.cmd.is_some() {
                    let out = execute_trailer_command(
                        &token_cfg.token,
                        token_cfg.command.as_deref(),
                        token_cfg.cmd.as_deref(),
                        raw_val,
                    )?;
                    if out.is_empty() {
                        continue;
                    }
                    out
                } else {
                    raw_val.to_string()
                };
                (
                    k,
                    ws,
                    explicit_sep.unwrap_or(default_sep),
                    token_cfg.where_.unwrap_or(config.default_where),
                    token_cfg.if_exists.unwrap_or(config.default_if_exists),
                    token_cfg.if_missing.unwrap_or(config.default_if_missing),
                    val,
                )
            } else {
                (
                    raw_token.to_string(),
                    String::new(),
                    default_sep,
                    config.default_where,
                    config.default_if_exists,
                    config.default_if_missing,
                    raw_val.to_string(),
                )
            };

        apply_trailer_op(
            &mut block_items,
            IncomingTrailerOp {
                key: key_name,
                space_before_sep,
                sep,
                value,
                where_,
                if_exists,
                if_missing,
            },
        );
    }

    let rendered_block: Vec<String> = block_items
        .iter()
        .flat_map(TrailerBlockItem::format_lines)
        .collect();
    let block_text = rendered_block.join("\n");

    let mut out = if prefix_text.is_empty() {
        block_text
    } else if block_text.is_empty() {
        prefix_text
    } else {
        format!("{prefix_text}\n\n{block_text}")
    };
    let trailing_non_empty: Vec<&String> =
        trailing_lines.iter().skip_while(|l| is_blank(l)).collect();
    if !trailing_non_empty.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        for (i, line) in trailing_non_empty.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
    if message.ends_with('\n') && !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_paragraph_message_has_no_trailers() {
        assert!(parse_trailers("Key: value").is_empty());
        assert!(parse_trailers("Signed-off-by: A <a@b>").is_empty());
        assert!(parse_trailers("subject line only\n").is_empty());
    }

    #[test]
    fn all_trailer_final_paragraph_qualifies() {
        let msg = "subject\n\nReviewed-by: A <a@b>\nChange-Id: I123\n";
        let trailers = parse_trailers(msg);
        assert_eq!(trailers.len(), 2);
        assert_eq!(trailers[0].key, "Reviewed-by");
        assert_eq!(trailers[1].value, "I123");
    }

    #[test]
    fn unrecognized_mixed_block_does_not_qualify() {
        // One unrecognized trailer + prose: no recognized trailer → reject.
        let msg = "subject\n\nprose line\nReviewed-by: A\n";
        assert!(parse_trailers(msg).is_empty());
    }

    #[test]
    fn recognized_mixed_block_uses_25_percent_rule() {
        // SOB + 3 prose: 1*3 >= 3 → qualifies.
        let msg = "subject\n\np1\np2\np3\nSigned-off-by: A <a@b>\n";
        assert_eq!(parse_trailers(msg).len(), 1);
        // SOB + 4 prose: 1*3 >= 4 fails → rejected.
        let msg = "subject\n\np1\np2\np3\np4\nSigned-off-by: A <a@b>\n";
        assert!(parse_trailers(msg).is_empty());
    }

    #[test]
    fn continuation_counts_as_neither_side() {
        // SOB + attached continuation + 4 prose: still 1*3 >= 4 → rejected
        // (the continuation must NOT count as a trailer line).
        let msg = "subject\n\nSigned-off-by: A\n more\np1\np2\np3\np4\n";
        assert!(parse_trailers(msg).is_empty());
        // Attached continuation unfolds into the value.
        let msg = "subject\n\nKey: long\n value continues\n";
        let trailers = parse_trailers(msg);
        assert_eq!(trailers[0].value, "long value continues");
        // Orphan continuation is a non-trailer line: block of just it → none.
        let msg = "subject\n\n indented orphan\n";
        assert!(parse_trailers(msg).is_empty());
    }

    #[test]
    fn key_charset_is_git_exact() {
        // Alnum + dash only; underscore and non-ASCII keys are NOT trailers.
        assert!(parse_trailers("s\n\nKey-1: v\n").len() == 1);
        assert!(parse_trailers("s\n\nChange_Id: v\n").is_empty());
        assert!(parse_trailers("s\n\nCafé: v\n").is_empty());
        assert!(parse_trailers("s\n\nTwo words: v\n").is_empty());
        // Whitespace between key and separator is fine; empty value legal.
        let t = parse_trailers("s\n\nKey  : v\n");
        assert_eq!(t[0].key, "Key");
        let t = parse_trailers("s\n\nKey:\n");
        assert_eq!(t[0].value, "");
    }

    #[test]
    fn comment_lines_are_transparent_everywhere() {
        // In classification…
        let msg = "s\n\nKey: v\n# comment\n";
        assert_eq!(parse_trailers(msg).len(), 1);
        // …and in block LOCATION: a trailing comment-only paragraph does not
        // hide the trailer block.
        let msg = "s\n\nKey: v\n\n# trailing comment\n";
        assert_eq!(parse_trailers(msg).len(), 1);
    }

    #[test]
    fn cherry_pick_line_qualifies_but_is_not_a_trailer() {
        let msg = "s\n\n(cherry picked from commit abc123)\n";
        assert!(parse_trailers(msg).is_empty());
        let block = trailer_block(msg).expect("block qualifies");
        assert_eq!(block.len(), 1);
        assert!(block[0].starts_with("(cherry picked"));
        // Mixed with a real trailer, both appear in the raw block; only the
        // real one is a Trailer.
        let msg = "s\n\nKey: v\n(cherry picked from commit abc)\n";
        assert_eq!(parse_trailers(msg).len(), 1);
        assert_eq!(trailer_block(msg).unwrap().len(), 2);
    }

    #[test]
    fn extra_recognized_keys_strengthen_qualification() {
        let msg = "s\n\np1\nCo-authored-by: A\n";
        assert!(parse_trailers(msg).is_empty());
        let t = parse_trailers_with_recognized(msg, &["co-authored-by"]);
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn mixed_qualifying_cherry_pick_block_agrees_across_accessors() {
        // Recognized cherry-pick line + 3 prose lines: 1*3 >= 3 qualifies.
        // parse_trailers yields no structured Trailer, but trailer_block and
        // ends_with_trailer_block must still see the qualifying block (shared
        // analysis — the accessors can never disagree).
        let msg = "subject\n\np1\np2\np3\n(cherry picked from commit abc)\n";
        assert!(parse_trailers(msg).is_empty());
        let block = trailer_block(msg).expect("mixed recognized block qualifies");
        assert_eq!(block.len(), 4);
        assert!(ends_with_trailer_block(msg));
        // One more prose line: 1*3 >= 4 fails → all accessors reject.
        let msg = "subject\n\np1\np2\np3\np4\n(cherry picked from commit abc)\n";
        assert!(trailer_block(msg).is_none());
        assert!(!ends_with_trailer_block(msg));
    }

    #[test]
    fn ends_with_trailer_block_detects_blocks() {
        assert!(ends_with_trailer_block("s\n\nKey: v\n"));
        assert!(ends_with_trailer_block(
            "s\n\n(cherry picked from commit abc)\n"
        ));
        assert!(!ends_with_trailer_block("s\n\nplain paragraph\n"));
        assert!(!ends_with_trailer_block("single paragraph"));
    }

    #[test]
    fn parse_trailer_arg_matches_git() {
        let cases: [(&str, Result<&str, TrailerArgError>); 13] = [
            ("my-trailer=here", Ok("my-trailer: here")),
            ("alt: there", Ok("alt: there")),
            ("k=", Ok("k:")),
            ("foo", Ok("foo:")),
            ("Signed-off-by:  A <a@b>", Ok("Signed-off-by: A <a@b>")),
            ("k = v", Ok("k: v")),
            ("k:v", Ok("k: v")),
            ("k=v=w", Ok("k: v=w")),
            ("Key_with_under=x", Ok("Key_with_under=x:")),
            ("a b=c", Ok("a b=c:")),
            ("  k=v", Ok("k=v:")),
            ("", Err(TrailerArgError::Empty)),
            (
                "=value",
                Err(TrailerArgError::MissingKey("=value".to_string())),
            ),
        ];
        for (input, expected) in cases {
            let actual = parse_trailer_arg(input);
            assert_eq!(
                actual.as_deref(),
                expected.as_ref().map(|s| *s),
                "parse_trailer_arg({input:?})"
            );
        }
    }

    #[test]
    fn interpret_trailers_honors_ifexists_where_ifmissing_separators_and_token_config() {
        let msg =
            "subject\n\nSigned-off-by: Alice <a@example.com>\nAcked-by: Bob <b@example.com>\n";

        // 1. trailer.ifexists=replace + trailer.where=end
        let cfg = TrailerConfig::from_entries(&[
            ("trailer.ifexists".to_string(), "replace".to_string()),
            ("trailer.where".to_string(), "end".to_string()),
        ])
        .expect("parse cfg");
        let out = interpret_trailers(
            msg,
            &["Signed-off-by: Carol <c@example.com>".to_string()],
            &cfg,
        )
        .expect("interpret replace");
        assert_eq!(
            out,
            "subject\n\nAcked-by: Bob <b@example.com>\nSigned-off-by: Carol <c@example.com>\n"
        );

        // 2. trailer.ifexists=doNothing skips duplicate key
        let cfg = TrailerConfig::from_entries(&[(
            "trailer.ifexists".to_string(),
            "doNothing".to_string(),
        )])
        .expect("parse cfg");
        let out = interpret_trailers(
            msg,
            &["Signed-off-by: Carol <c@example.com>".to_string()],
            &cfg,
        )
        .expect("interpret doNothing");
        assert_eq!(out, msg);

        // 3. trailer.ifmissing=doNothing drops missing keys
        let cfg = TrailerConfig::from_entries(&[(
            "trailer.ifmissing".to_string(),
            "doNothing".to_string(),
        )])
        .expect("parse cfg");
        let out = interpret_trailers(msg, &["Fixes: #42".to_string()], &cfg)
            .expect("interpret ifmissing");
        assert_eq!(out, msg);

        // 4. trailer.where=start + trailer.ifexists=addIfDifferentNeighbor
        let cfg = TrailerConfig::from_entries(&[
            ("trailer.where".to_string(), "start".to_string()),
            (
                "trailer.ifexists".to_string(),
                "addIfDifferentNeighbor".to_string(),
            ),
        ])
        .expect("parse cfg");
        let out = interpret_trailers(
            msg,
            &[
                "Signed-off-by: Alice <a@example.com>".to_string(),
                "Reviewed-by: Dan <d@example.com>".to_string(),
            ],
            &cfg,
        )
        .expect("interpret neighbor");
        assert_eq!(
            out,
            "subject\n\nReviewed-by: Dan <d@example.com>\nSigned-off-by: Alice <a@example.com>\nAcked-by: Bob <b@example.com>\n"
        );

        // 5. trailer.separators + trailer.<token>.key + trailer.<token>.command
        let cfg = TrailerConfig::from_entries(&[
            ("trailer.separators".to_string(), ":#".to_string()),
            ("trailer.bug.key".to_string(), "Bug #".to_string()),
            ("trailer.rev.key".to_string(), "Reviewed-by".to_string()),
            (
                "trailer.rev.command".to_string(),
                "echo Auto Reviewer".to_string(),
            ),
        ])
        .expect("parse token cfg");
        let out = interpret_trailers("subject\n", &["bug=123".to_string()], &cfg)
            .expect("interpret token");
        assert!(out.contains("Reviewed-by: Auto Reviewer\n"), "out={out:?}");
        assert!(out.contains("Bug #123\n"), "out={out:?}");

        // 6. Invalid trailer.* values fail closed
        assert!(
            TrailerConfig::from_entries(&[(
                "trailer.ifexists".to_string(),
                "invalidMode".to_string()
            )])
            .is_err()
        );
        assert!(
            TrailerConfig::from_entries(&[("trailer.where".to_string(), "nowhere".to_string())])
                .is_err()
        );
        assert!(
            TrailerConfig::from_entries(&[("trailer.ifmissing".to_string(), "skip".to_string())])
                .is_err()
        );
    }
}
