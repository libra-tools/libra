use super::{DiffArgs, DiffError};

const DEFAULT_CONTEXT: usize = 3;
const DEFAULT_RENAME_SCORE: u32 = 30000;

/// Whitespace rules applied while matching moved lines
/// (`--color-moved-ws`, ADR shared with `LS-35`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ColorMovedWs {
    pub(crate) at_eol: bool,
    pub(crate) space_change: bool,
    pub(crate) all_space: bool,
    /// Ignore a uniform indentation change of a moved block
    /// (`allow-indentation-change`; mutually exclusive with the `ignore-*` modes).
    pub(crate) allow_indentation_change: bool,
}

/// Effective whitespace error rules parsed from `core.whitespace` or
/// `.gitattributes` `whitespace` (`DIFF-33`, `DIFF-35`, `DIFF-37`, `DIFF-38`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WhitespaceRule {
    pub(crate) blank_at_eol: bool,
    pub(crate) space_before_tab: bool,
    pub(crate) indent_with_non_tab: bool,
    pub(crate) blank_at_eof: bool,
    pub(crate) cr_at_eol: bool,
    pub(crate) tab_in_indent: bool,
    pub(crate) incomplete_line: bool,
    pub(crate) tabwidth: usize,
    /// True when `.gitattributes` explicitly unsets `-whitespace`.
    pub(crate) disabled: bool,
}

impl Default for WhitespaceRule {
    fn default() -> Self {
        Self {
            blank_at_eol: true,
            space_before_tab: true,
            indent_with_non_tab: false,
            blank_at_eof: true,
            cr_at_eol: false,
            tab_in_indent: false,
            incomplete_line: false,
            tabwidth: 8,
            disabled: false,
        }
    }
}

/// Reject mutually contradictory whitespace rules (`tab-in-indent` +
/// `indent-with-non-tab`), matching Git's `ws.c:parse_whitespace_rule`
/// (`DFP-10` / `#818`, `t4015#89`).
pub(crate) fn validate_whitespace_rule(rule: WhitespaceRule) -> Result<(), DiffError> {
    if !rule.disabled && rule.tab_in_indent && rule.indent_with_non_tab {
        return Err(DiffError::InvalidWhitespaceRule(
            "cannot enforce both tab-in-indent and indent-with-non-tab",
        ));
    }
    Ok(())
}

/// Parse Git's comma-separated `core.whitespace` / `whitespace=<rules>` value
/// starting from Git's default rule (`blank-at-eol`, `space-before-tab`,
/// `blank-at-eof`, `tabwidth=8`).
pub(crate) fn parse_whitespace_rule(raw: &str) -> WhitespaceRule {
    let mut rule = WhitespaceRule::default();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let (negated, name) = match token.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, token),
        };
        match name {
            "trailing-space" => {
                rule.blank_at_eol = !negated;
                rule.blank_at_eof = !negated;
            }
            "blank-at-eol" => rule.blank_at_eol = !negated,
            "blank-at-eof" => rule.blank_at_eof = !negated,
            "space-before-tab" => rule.space_before_tab = !negated,
            "indent-with-non-tab" => rule.indent_with_non_tab = !negated,
            "tab-in-indent" => rule.tab_in_indent = !negated,
            "cr-at-eol" => rule.cr_at_eol = !negated,
            "incomplete-line" => rule.incomplete_line = !negated,
            _ if !negated => {
                if let Some(width_str) = name.strip_prefix("tabwidth=")
                    && let Ok(width) = width_str.parse::<usize>()
                    && (1..64).contains(&width)
                {
                    rule.tabwidth = width;
                }
            }
            _ => {}
        }
    }
    rule
}

/// Resolve the effective whitespace rule for `path`, applying `.gitattributes`
/// `whitespace` / `-whitespace` on top of `base` (`core.whitespace`).
pub(crate) fn resolve_whitespace_rule_for_path(
    base: WhitespaceRule,
    path: &std::path::Path,
) -> WhitespaceRule {
    use crate::utils::attributes::{AttributeState, whitespace_attr_for_path};

    match whitespace_attr_for_path(path) {
        None | Some(AttributeState::Unspecified) => base,
        Some(AttributeState::Unset) => WhitespaceRule {
            blank_at_eol: false,
            space_before_tab: false,
            indent_with_non_tab: false,
            blank_at_eof: false,
            cr_at_eol: false,
            tab_in_indent: false,
            incomplete_line: false,
            tabwidth: base.tabwidth,
            disabled: true,
        },
        Some(AttributeState::Set) => WhitespaceRule {
            blank_at_eol: true,
            space_before_tab: true,
            indent_with_non_tab: true,
            blank_at_eof: true,
            cr_at_eol: false,
            tab_in_indent: false,
            incomplete_line: true,
            tabwidth: base.tabwidth,
            disabled: false,
        },
        Some(AttributeState::Value(value)) => parse_whitespace_rule(&value),
    }
}

/// Which diff line kinds highlight whitespace errors in colored output
/// (`--ws-error-highlight=<kind>`, `DIFF-36`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WsErrorHighlight {
    pub(crate) old: bool,
    pub(crate) new: bool,
    pub(crate) context: bool,
}

impl Default for WsErrorHighlight {
    fn default() -> Self {
        Self {
            old: false,
            new: true,
            context: false,
        }
    }
}

/// Parse `--ws-error-highlight=<kind>` tokens matching Git's
/// `parse_ws_error_highlight` (`diff.c`).
pub(crate) fn parse_ws_error_highlight(values: &[String]) -> Result<WsErrorHighlight, DiffError> {
    if values.is_empty() {
        return Ok(WsErrorHighlight::default());
    }
    let mut highlight = WsErrorHighlight {
        old: false,
        new: false,
        context: false,
    };
    for value in values {
        for part in value.split(',') {
            match part {
                "none" => {
                    highlight = WsErrorHighlight {
                        old: false,
                        new: false,
                        context: false,
                    };
                }
                "default" => {
                    highlight = WsErrorHighlight::default();
                }
                "all" => {
                    highlight.old = true;
                    highlight.new = true;
                    highlight.context = true;
                }
                "new" => highlight.new = true,
                "old" => highlight.old = true,
                "context" => highlight.context = true,
                other => {
                    return Err(DiffError::InvalidDiffConfig {
                        key: "ws-error-highlight",
                        value: other.to_string(),
                    });
                }
            }
        }
    }
    Ok(highlight)
}

/// Resolved ANSI color sequences for diff slots (Git `diff.c:diff_colors`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffColorPalette {
    pub(crate) meta: String,
    pub(crate) frag: String,
    pub(crate) func: String,
    pub(crate) context: String,
    pub(crate) old: String,
    pub(crate) new: String,
    pub(crate) whitespace: String,
    pub(crate) old_moved: String,
    pub(crate) old_moved_alt: String,
    pub(crate) old_moved_dimmed: String,
    pub(crate) old_moved_alt_dimmed: String,
    pub(crate) new_moved: String,
    pub(crate) new_moved_alt: String,
    pub(crate) new_moved_dimmed: String,
    pub(crate) new_moved_alt_dimmed: String,
}

impl Default for DiffColorPalette {
    fn default() -> Self {
        Self {
            meta: "\x1b[1m".to_string(),
            frag: "\x1b[36m".to_string(),
            func: String::new(),
            context: String::new(),
            old: "\x1b[31m".to_string(),
            new: "\x1b[32m".to_string(),
            whitespace: "\x1b[41m".to_string(),
            old_moved: "\x1b[1;35m".to_string(),
            old_moved_alt: "\x1b[1;34m".to_string(),
            old_moved_dimmed: "\x1b[2m".to_string(),
            old_moved_alt_dimmed: "\x1b[2;3m".to_string(),
            new_moved: "\x1b[1;36m".to_string(),
            new_moved_alt: "\x1b[1;33m".to_string(),
            new_moved_dimmed: "\x1b[2m".to_string(),
            new_moved_alt_dimmed: "\x1b[2;3m".to_string(),
        }
    }
}

async fn read_color_slot(keys: &[&'static str], default: &str) -> String {
    for &key in keys {
        if let Ok(Some(raw)) = read_diff_config(key).await
            && let Ok(parsed) = crate::utils::config_color::parse_color_value(&raw)
        {
            return parsed;
        }
    }
    default.to_string()
}

/// Load `color.diff.<slot>` / `diff.color.<slot>` overrides through the
/// `-c`-aware strict config cascade, falling back to Git's default palette.
pub(crate) async fn load_diff_color_palette() -> DiffColorPalette {
    let defaults = DiffColorPalette::default();
    DiffColorPalette {
        meta: read_color_slot(&["color.diff.meta", "diff.color.meta"], &defaults.meta).await,
        frag: read_color_slot(&["color.diff.frag", "diff.color.frag"], &defaults.frag).await,
        func: read_color_slot(&["color.diff.func", "diff.color.func"], &defaults.func).await,
        context: read_color_slot(
            &[
                "color.diff.context",
                "color.diff.plain",
                "diff.color.context",
                "diff.color.plain",
            ],
            &defaults.context,
        )
        .await,
        old: read_color_slot(&["color.diff.old", "diff.color.old"], &defaults.old).await,
        new: read_color_slot(&["color.diff.new", "diff.color.new"], &defaults.new).await,
        whitespace: read_color_slot(
            &["color.diff.whitespace", "diff.color.whitespace"],
            &defaults.whitespace,
        )
        .await,
        old_moved: read_color_slot(
            &["color.diff.oldMoved", "diff.color.oldMoved"],
            &defaults.old_moved,
        )
        .await,
        old_moved_alt: read_color_slot(
            &[
                "color.diff.oldMovedAlternative",
                "diff.color.oldMovedAlternative",
            ],
            &defaults.old_moved_alt,
        )
        .await,
        old_moved_dimmed: read_color_slot(
            &["color.diff.oldMovedDimmed", "diff.color.oldMovedDimmed"],
            &defaults.old_moved_dimmed,
        )
        .await,
        old_moved_alt_dimmed: read_color_slot(
            &[
                "color.diff.oldMovedAlternativeDimmed",
                "diff.color.oldMovedAlternativeDimmed",
            ],
            &defaults.old_moved_alt_dimmed,
        )
        .await,
        new_moved: read_color_slot(
            &["color.diff.newMoved", "diff.color.newMoved"],
            &defaults.new_moved,
        )
        .await,
        new_moved_alt: read_color_slot(
            &[
                "color.diff.newMovedAlternative",
                "diff.color.newMovedAlternative",
            ],
            &defaults.new_moved_alt,
        )
        .await,
        new_moved_dimmed: read_color_slot(
            &["color.diff.newMovedDimmed", "diff.color.newMovedDimmed"],
            &defaults.new_moved_dimmed,
        )
        .await,
        new_moved_alt_dimmed: read_color_slot(
            &[
                "color.diff.newMovedAlternativeDimmed",
                "diff.color.newMovedAlternativeDimmed",
            ],
            &defaults.new_moved_alt_dimmed,
        )
        .await,
    }
}

/// Which copy-detection candidate pool is active (`-C` / `-C -C` /
/// `--find-copies-harder` / `diff.renames=copies`, `DFP-09` / `#813`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CopyDetectMode {
    /// No copy detection (renames only if `rename_threshold.is_some()`).
    #[default]
    None,
    /// Single `-C` / `--find-copies` / `diff.renames=copies`: check deleted and
    /// modified old-tree paths as copy sources.
    ModifiedSources,
    /// `-C -C` / `--find-copies-harder`: check deleted, modified, and all
    /// unmodified old-tree paths as copy sources.
    AllSources,
}

/// Resolved `-B[<n>][/<m>]` / `--break-rewrites[=<n>[/<m>]]` thresholds on
/// Git's `0..=60000` score scale (`DFP-04` / `#785`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BreakRewritesConfig {
    /// Minimum edit delta ratio (`<n>`, default 50% = `30_000`) to break a
    /// modification into a delete+create pair for rename detection.
    pub(crate) break_score: u32,
    /// Minimum dissimilarity ratio (`<m>`, default 60% = `36_000`) to report a
    /// surviving broken pair as a complete rewrite (`dissimilarity index N%`).
    pub(crate) merge_score: u32,
}

pub(crate) const DEFAULT_BREAK_SCORE: u32 = 30_000;
pub(crate) const DEFAULT_MERGE_SCORE: u32 = 36_000;

impl Default for BreakRewritesConfig {
    fn default() -> Self {
        Self {
            break_score: DEFAULT_BREAK_SCORE,
            merge_score: DEFAULT_MERGE_SCORE,
        }
    }
}

/// Parse Git's `-B[<n>][/<m>]` / `--break-rewrites[=<n>[/<m>]]` threshold form.
pub(crate) fn parse_break_rewrites_option(raw: &str) -> Result<BreakRewritesConfig, DiffError> {
    let invalid = || DiffError::InvalidBreakRewrites(raw.to_string());
    if raw.is_empty() {
        return Ok(BreakRewritesConfig::default());
    }
    let (break_part, merge_part) = match raw.split_once('/') {
        Some((left, right)) => {
            if right.contains('/') {
                return Err(invalid());
            }
            (left, Some(right))
        }
        None => (raw, None),
    };
    let parse_component = |part: &str, default_score: u32| -> Result<u32, DiffError> {
        if part.is_empty() {
            return Ok(default_score);
        }
        let parsed = parse_rename_score(part).map_err(|_| invalid())?;
        if parsed == 0 && !part.bytes().any(|b| b.is_ascii_digit()) {
            Ok(default_score)
        } else {
            Ok(parsed)
        }
    };
    let break_score = parse_component(break_part, DEFAULT_BREAK_SCORE)?;
    let merge_score = match merge_part {
        Some(right) => parse_component(right, DEFAULT_MERGE_SCORE)?,
        None => DEFAULT_MERGE_SCORE,
    };
    Ok(BreakRewritesConfig {
        break_score,
        merge_score,
    })
}

pub(super) fn resolve_cli_break_rewrites(
    args: &DiffArgs,
) -> Result<Option<BreakRewritesConfig>, DiffError> {
    args.break_rewrites
        .as_deref()
        .map(parse_break_rewrites_option)
        .transpose()
}

pub(crate) struct ResolvedDiffConfig {
    pub(super) context: usize,
    pub(super) break_rewrites: Option<BreakRewritesConfig>,
    pub(super) rename_threshold: Option<u32>,
    pub(super) copy_mode: CopyDetectMode,
    /// `diff.renameLimit`: per-side inexact candidate cap; `0` disables the
    /// cap. Defaults to Git's 1000.
    pub(super) rename_limit: usize,
    /// `diff.renameComparisonBudget`: total inexact similarity comparisons;
    /// `None` (unset or `0`) keeps diff unlimited (plan-20260714 §B.7).
    pub(super) rename_comparison_budget: Option<u64>,
    /// Validated moved-line whitespace modes. Read by the log/show renderer
    /// through `parse_color_moved_ws`; keeping it here makes an unknown mode
    /// fail during config resolution instead of deep in rendering.
    #[allow(dead_code)]
    pub(super) color_moved_ws: ColorMovedWs,
    pub(super) color_moved: super::ColorMovedMode,
    pub(super) core_whitespace: WhitespaceRule,
    pub(super) ws_error_highlight: WsErrorHighlight,
    pub(super) quote_path: bool,
    pub(super) prefixes: DiffPrefixes,
}

#[derive(Clone)]
pub(super) struct DiffPrefixes {
    pub(super) source: String,
    pub(super) destination: String,
}

/// Parse `--color-moved-ws` values; `no` clears every earlier mode.
pub(crate) fn parse_color_moved_ws(values: &[String]) -> Result<ColorMovedWs, DiffError> {
    let mut modes = ColorMovedWs::default();
    for value in values {
        match value.as_str() {
            "no" => modes = ColorMovedWs::default(),
            "ignore-space-at-eol" => modes.at_eol = true,
            "ignore-space-change" => modes.space_change = true,
            "ignore-all-space" => modes.all_space = true,
            "allow-indentation-change" => modes.allow_indentation_change = true,
            other => {
                return Err(DiffError::InvalidDiffConfig {
                    key: "color-moved-ws",
                    value: other.to_string(),
                });
            }
        }
    }
    if modes.allow_indentation_change && (modes.at_eol || modes.space_change || modes.all_space) {
        return Err(DiffError::InvalidDiffConfig {
            key: "color-moved-ws",
            value: "allow-indentation-change cannot be combined with the ignore-* modes"
                .to_string(),
        });
    }
    Ok(modes)
}

/// Resolve every supported `diff.*` default before progress or diff scanning.
/// Explicit CLI flags bypass the corresponding config key, matching Git's
/// precedence and ensuring invalid unused defaults cannot override the CLI.
pub(super) async fn resolve_diff_config(args: &DiffArgs) -> Result<ResolvedDiffConfig, DiffError> {
    let context = match args.unified {
        Some(context) => context,
        None => configured_diff_context().await?.unwrap_or(DEFAULT_CONTEXT),
    };
    let break_rewrites = resolve_cli_break_rewrites(args)?;
    let (rename_threshold, copy_mode) = match resolve_cli_rename_copy_options(args)? {
        Some(explicit) => explicit,
        None if args.no_renames => (None, CopyDetectMode::None),
        None => configured_diff_renames().await?,
    };
    let prefixes = configured_diff_prefixes(args).await?;
    // Read after the prefix keys: the pinned read-failure contract
    // (`diff_prefix_read_failure_names_the_key_before_progress`) names
    // `diff.srcPrefix` as the first key to surface an unreadable cascade.
    let rename_limit = match resolve_cli_rename_limit(args)? {
        Some(limit) => limit,
        None => configured_diff_rename_limit()
            .await?
            .unwrap_or(super::DEFAULT_RENAME_LIMIT),
    };
    let rename_comparison_budget = configured_diff_rename_comparison_budget().await?;
    let core_whitespace = configured_core_whitespace().await?;
    let quote_path = configured_core_quote_path().await?;
    let color_moved = resolve_effective_color_moved(args, true).await?;
    let color_moved_ws = parse_color_moved_ws(&args.color_moved_ws)?;
    let ws_error_highlight = parse_ws_error_highlight(&args.ws_error_highlight)?;
    Ok(ResolvedDiffConfig {
        context,
        break_rewrites,
        rename_threshold,
        copy_mode,
        rename_limit,
        rename_comparison_budget,
        color_moved_ws,
        color_moved,
        core_whitespace,
        ws_error_highlight,
        quote_path,
        prefixes,
    })
}

/// `diff.colorMoved`: `no`/`plain`/`blocks`/`zebra`/`default`/`dimmed-zebra`/
/// `dimmed_zebra` or Git boolean (`true` -> `Zebra`, `false` -> `No`).
async fn configured_diff_color_moved() -> Result<Option<super::ColorMovedMode>, DiffError> {
    let Some(value) = read_diff_config("diff.colorMoved").await? else {
        return Ok(None);
    };
    let normalized = value.to_ascii_lowercase();
    let parsed = match normalized.as_str() {
        "no" => Some(super::ColorMovedMode::No),
        "plain" => Some(super::ColorMovedMode::Plain),
        "blocks" => Some(super::ColorMovedMode::Blocks),
        "default" | "zebra" => Some(super::ColorMovedMode::Zebra),
        "dimmed-zebra" | "dimmed_zebra" => Some(super::ColorMovedMode::DimmedZebra),
        _ => crate::internal::config::parse_git_config_bool(&value).map(|flag| {
            if flag {
                super::ColorMovedMode::Zebra
            } else {
                super::ColorMovedMode::No
            }
        }),
    };
    parsed.map(Some).ok_or(DiffError::InvalidDiffConfig {
        key: "diff.colorMoved",
        value,
    })
}

/// Resolve the effective `--color-moved` mode honoring CLI precedence over
/// `diff.colorMoved` config (`DFP-15` / `#841`):
/// - `--no-color-moved` -> `No`
/// - explicit `--color-moved=<mode>` -> parsed CLI mode (`default` -> `Zebra`)
/// - bare `--color-moved` -> configured `diff.colorMoved` if non-`No`, else `Zebra`
/// - no CLI flag -> configured `diff.colorMoved` if present, else `No`
pub(super) async fn resolve_effective_color_moved(
    args: &DiffArgs,
    read_config: bool,
) -> Result<super::ColorMovedMode, DiffError> {
    resolve_effective_color_moved_parts(
        args.color_moved.as_deref(),
        args.no_color_moved,
        read_config,
    )
    .await
}

pub(crate) async fn resolve_effective_color_moved_parts(
    color_moved: Option<&str>,
    no_color_moved: bool,
    read_config: bool,
) -> Result<super::ColorMovedMode, DiffError> {
    if no_color_moved {
        return Ok(super::ColorMovedMode::No);
    }
    if let Some(cli_val) = color_moved {
        if cli_val.is_empty() {
            if read_config
                && let Some(configured) = configured_diff_color_moved().await?
                && configured != super::ColorMovedMode::No
            {
                return Ok(configured);
            }
            return Ok(super::ColorMovedMode::Zebra);
        }
        return super::parse_cli_color_moved_mode(cli_val);
    }
    if read_config {
        Ok(configured_diff_color_moved()
            .await?
            .unwrap_or(super::ColorMovedMode::No))
    } else {
        Ok(super::ColorMovedMode::No)
    }
}

/// `core.quotePath`: Git boolean (default `true`). When `true`, bytes `>= 0x80`
/// are octal-escaped in addition to control chars, `"`, and `\`.
pub(crate) async fn configured_core_quote_path() -> Result<bool, DiffError> {
    let Some(value) = read_diff_config("core.quotePath").await? else {
        return Ok(true);
    };
    crate::internal::config::parse_git_config_bool(&value).ok_or(DiffError::InvalidDiffConfig {
        key: "core.quotePath",
        value,
    })
}

/// `core.whitespace`: comma-separated Git whitespace rules read through the
/// `-c`-aware strict local→global→system cascade (`DIFF-33`, `#557`).
pub(crate) async fn configured_core_whitespace() -> Result<WhitespaceRule, DiffError> {
    let Some(value) = read_diff_config("core.whitespace").await? else {
        return Ok(WhitespaceRule::default());
    };
    let rule = parse_whitespace_rule(&value);
    validate_whitespace_rule(rule)?;
    Ok(rule)
}

/// Resolve prefixes for `--no-index` (which may run inside or outside a repo).
pub(super) async fn resolve_no_index_prefixes(args: &DiffArgs) -> Result<DiffPrefixes, DiffError> {
    if args.no_prefix || (args.src_prefix.is_some() && args.dst_prefix.is_some()) {
        let mut source = if args.no_prefix {
            String::new()
        } else {
            args.src_prefix.clone().unwrap_or_else(|| "a/".to_string())
        };
        let mut destination = if args.no_prefix {
            String::new()
        } else {
            args.dst_prefix.clone().unwrap_or_else(|| "b/".to_string())
        };
        if let Some(explicit) = &args.src_prefix {
            source.clone_from(explicit);
        }
        if let Some(explicit) = &args.dst_prefix {
            destination.clone_from(explicit);
        }
        if args.reverse {
            std::mem::swap(&mut source, &mut destination);
        }
        return Ok(DiffPrefixes {
            source,
            destination,
        });
    }
    if crate::utils::util::require_repo().is_ok() {
        return configured_diff_prefixes(args).await;
    }
    let mut source = args.src_prefix.clone().unwrap_or_else(|| "a/".to_string());
    let mut destination = args.dst_prefix.clone().unwrap_or_else(|| "b/".to_string());
    if args.reverse {
        std::mem::swap(&mut source, &mut destination);
    }
    Ok(DiffPrefixes {
        source,
        destination,
    })
}

/// Parse CLI `-l <N>`: integer (with optional Git `k`/`m`/`g` suffix);
/// `0` and negative values mean unlimited (`0`), matching Git's `diff -l`.
pub(super) fn resolve_cli_rename_limit(args: &DiffArgs) -> Result<Option<usize>, DiffError> {
    let Some(raw) = args.rename_limit.as_deref() else {
        return Ok(None);
    };
    let normalized = raw.trim().to_ascii_lowercase();
    let number = crate::internal::config::parse_git_config_int(&normalized)
        .ok_or_else(|| DiffError::InvalidRenameLimit(raw.to_string()))?;
    if number <= 0 {
        return Ok(Some(0));
    }
    let limit =
        usize::try_from(number).map_err(|_| DiffError::InvalidRenameLimit(raw.to_string()))?;
    Ok(Some(limit))
}

/// `diff.renameLimit`: non-negative integer; `0` disables the per-side cap;
/// invalid values fail closed.
async fn configured_diff_rename_limit() -> Result<Option<usize>, DiffError> {
    let Some(value) = read_diff_config("diff.renameLimit").await? else {
        return Ok(None);
    };
    crate::internal::config::parse_git_config_int(&value.to_ascii_lowercase())
        .filter(|number| *number >= 0)
        .and_then(|number| usize::try_from(number).ok())
        .map(Some)
        .ok_or(DiffError::InvalidDiffConfig {
            key: "diff.renameLimit",
            value,
        })
}

/// `diff.renameComparisonBudget`: non-negative integer; `0` (and unset) mean
/// "no budget" so diff keeps its historical unlimited semantics; invalid
/// values fail closed (plan-20260714 §B.7).
async fn configured_diff_rename_comparison_budget() -> Result<Option<u64>, DiffError> {
    let Some(value) = read_diff_config("diff.renameComparisonBudget").await? else {
        return Ok(None);
    };
    let parsed = crate::internal::config::parse_git_config_int(&value.to_ascii_lowercase())
        .filter(|number| *number >= 0)
        .and_then(|number| u64::try_from(number).ok())
        .ok_or(DiffError::InvalidDiffConfig {
            key: "diff.renameComparisonBudget",
            value,
        })?;
    Ok((parsed > 0).then_some(parsed))
}

/// Read one `diff.*` config default through the strict local→global→system
/// cascade, mapping read failures fail-closed to [`DiffError`].
async fn read_diff_config(key: &'static str) -> Result<Option<String>, DiffError> {
    crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map(|value| value.map(|v| v.trim().to_string()))
    .map_err(|error| DiffError::DiffConfigRead {
        key,
        detail: format!("{error:#}"),
    })
}

async fn read_raw_diff_config(key: &'static str) -> Result<Option<String>, DiffError> {
    crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map_err(|error| DiffError::DiffConfigRead {
        key,
        detail: format!("{error:#}"),
    })
}

async fn configured_diff_bool(key: &'static str) -> Result<bool, DiffError> {
    let Some(value) = read_diff_config(key).await? else {
        return Ok(false);
    };
    crate::internal::config::parse_git_config_bool(&value)
        .ok_or(DiffError::InvalidDiffConfig { key, value })
}

async fn configured_diff_prefixes(args: &DiffArgs) -> Result<DiffPrefixes, DiffError> {
    if args.no_prefix {
        let mut source = args.src_prefix.clone().unwrap_or_default();
        let mut destination = args.dst_prefix.clone().unwrap_or_default();
        if args.reverse {
            std::mem::swap(&mut source, &mut destination);
        }
        return Ok(DiffPrefixes {
            source,
            destination,
        });
    }
    if let (Some(source), Some(destination)) = (&args.src_prefix, &args.dst_prefix) {
        let (mut source, mut destination) = (source.clone(), destination.clone());
        if args.reverse {
            std::mem::swap(&mut source, &mut destination);
        }
        return Ok(DiffPrefixes {
            source,
            destination,
        });
    }
    let no_prefix = configured_diff_bool("diff.noPrefix").await?;
    let mnemonic = configured_diff_bool("diff.mnemonicPrefix").await?;
    let configured_source = if args.src_prefix.is_none() && !no_prefix && !mnemonic {
        read_raw_diff_config("diff.srcPrefix").await?
    } else {
        None
    };
    let configured_destination = if args.dst_prefix.is_none() && !no_prefix && !mnemonic {
        read_raw_diff_config("diff.dstPrefix").await?
    } else {
        None
    };

    let (mut source, mut destination) = if no_prefix {
        (String::new(), String::new())
    } else if mnemonic {
        mnemonic_prefixes(args)
    } else {
        (
            configured_source.unwrap_or_else(|| "a/".to_string()),
            configured_destination.unwrap_or_else(|| "b/".to_string()),
        )
    };
    if let Some(explicit) = &args.src_prefix {
        source.clone_from(explicit);
    }
    if let Some(explicit) = &args.dst_prefix {
        destination.clone_from(explicit);
    }
    if args.reverse {
        std::mem::swap(&mut source, &mut destination);
    }
    Ok(DiffPrefixes {
        source,
        destination,
    })
}

fn mnemonic_prefixes(args: &DiffArgs) -> (String, String) {
    let pair = if args.staged {
        ("c/", "i/")
    } else if args.old.is_some() && args.new.is_none() {
        ("c/", "w/")
    } else if args.old.is_some() {
        ("c/", "c/")
    } else {
        ("i/", "w/")
    };
    (pair.0.to_string(), pair.1.to_string())
}

/// `diff.context`: non-negative Git integer, default 3. CLI `-U` wins.
async fn configured_diff_context() -> Result<Option<usize>, DiffError> {
    let Some(value) = read_diff_config("diff.context").await? else {
        return Ok(None);
    };
    let normalized = value.to_ascii_lowercase();
    crate::internal::config::parse_git_config_int(&normalized)
        .and_then(|number| i32::try_from(number).ok())
        .and_then(|number| usize::try_from(number).ok())
        .map(Some)
        .ok_or(DiffError::InvalidDiffConfig {
            key: "diff.context",
            value,
        })
}

/// `diff.renames`: Git boolean or `copies`/`copy`. Unset and truthy values use
/// Git's 50% default for renames; `copies`/`copy` also enables copy detection
/// from modified sources (`-C`); false disables detection.
async fn configured_diff_renames() -> Result<(Option<u32>, CopyDetectMode), DiffError> {
    let Some(value) = read_diff_config("diff.renames").await? else {
        return Ok((Some(DEFAULT_RENAME_SCORE), CopyDetectMode::None));
    };
    let normalized = value.to_ascii_lowercase();
    if normalized == "copies" || normalized == "copy" {
        return Ok((Some(DEFAULT_RENAME_SCORE), CopyDetectMode::ModifiedSources));
    }
    match crate::internal::config::parse_git_config_bool(&value) {
        Some(true) => Ok((Some(DEFAULT_RENAME_SCORE), CopyDetectMode::None)),
        Some(false) => Ok((None, CopyDetectMode::None)),
        None => Err(DiffError::InvalidDiffConfig {
            key: "diff.renames",
            value,
        }),
    }
}

fn resolve_cli_rename_copy_options(
    args: &DiffArgs,
) -> Result<Option<(Option<u32>, CopyDetectMode)>, DiffError> {
    let normalize_score = |score: u32| {
        if score == 0 {
            DEFAULT_RENAME_SCORE
        } else {
            score
        }
    };
    if args.find_copies_harder || args.find_copies.len() >= 2 {
        let score = match args.find_copies.last() {
            Some(raw) => {
                parse_rename_score(raw).map_err(|_| DiffError::InvalidCopyScore(raw.clone()))?
            }
            None => DEFAULT_RENAME_SCORE,
        };
        return Ok(Some((
            Some(normalize_score(score)),
            CopyDetectMode::AllSources,
        )));
    }
    if !args.no_renames
        && let Some(raw) = args.find_copies.last()
    {
        let score =
            parse_rename_score(raw).map_err(|_| DiffError::InvalidCopyScore(raw.clone()))?;
        return Ok(Some((
            Some(normalize_score(score)),
            CopyDetectMode::ModifiedSources,
        )));
    }
    if args.no_renames {
        return Ok(None);
    }
    let Some(raw) = args.find_renames.as_ref() else {
        return Ok(None);
    };
    let score = parse_rename_score(raw)?;
    Ok(Some((Some(normalize_score(score)), CopyDetectMode::None)))
}

/// Parse Git's `-M` score syntax onto the 0..60000 similarity scale.
pub(crate) fn parse_rename_score(raw: &str) -> Result<u32, DiffError> {
    let invalid = || DiffError::InvalidRenameScore(raw.to_string());
    // Faithful port of Git diff.c `parse_num`: the scale grows once per
    // digit and STOPS at 100000 (five significant digits) — later digits
    // are dropped from `num` as well, so `0.000019` is 1/100000 (score 0,
    // which the callers map to the 50% default) exactly as in Git, never
    // a near-zero-but-nonzero threshold that would pair almost anything
    // (2026-08-05 R0-4 review). A `.` resets the scale, and a bare
    // integer therefore reads as `0.<digits>` without reinterpretation.
    let (body, is_percent) = match raw.strip_suffix('%') {
        Some(body) => (body, true),
        None => (raw, false),
    };
    let mut num = 0u128;
    let mut scale = 1u128;
    let mut seen_dot = false;
    for byte in body.bytes() {
        match byte {
            b'.' if !seen_dot => {
                seen_dot = true;
                scale = 1;
            }
            b'0'..=b'9' => {
                if scale < 100_000 {
                    scale *= 10;
                    num = num * 10 + u128::from(byte - b'0');
                }
            }
            _ => return Err(invalid()),
        }
    }
    // Digitless forms (``, `%`, `.`, `.%`) are score 0 in Git — the callers
    // map 0 to the 50% default — while any NON-digit tail stays a usage
    // error. No `any_digit` rejection here.
    let denom = if is_percent {
        // Git: `scale = dot ? scale*100 : 100` — a whole-number percent
        // is N/100 regardless of how many digits N has.
        if seen_dot { scale * 100 } else { 100 }
    } else {
        scale
    };
    const MAX_SCORE: u128 = 60000;
    let score = if num >= denom {
        MAX_SCORE
    } else {
        MAX_SCORE * num / denom
    };
    u32::try_from(score).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::{
        CopyDetectMode, DiffArgs, parse_rename_score, parse_whitespace_rule,
        resolve_cli_rename_copy_options, resolve_cli_rename_limit, validate_whitespace_rule,
    };

    #[test]
    fn whitespace_rule_parses_incomplete_line_and_rejects_tab_conflict() {
        let default_rule = parse_whitespace_rule("");
        assert!(!default_rule.incomplete_line);
        assert!(validate_whitespace_rule(default_rule).is_ok());

        let inc = parse_whitespace_rule("blank-at-eol,incomplete-line");
        assert!(inc.incomplete_line);
        assert!(inc.blank_at_eol);
        assert!(validate_whitespace_rule(inc).is_ok());

        let neg_inc = parse_whitespace_rule("incomplete-line,-incomplete-line");
        assert!(!neg_inc.incomplete_line);

        let conflict = parse_whitespace_rule("tab-in-indent,indent-with-non-tab");
        let err = validate_whitespace_rule(conflict).expect_err("must reject conflicting rules");
        assert!(
            err.to_string()
                .contains("cannot enforce both tab-in-indent and indent-with-non-tab")
        );

        let negated_a = parse_whitespace_rule("-tab-in-indent,indent-with-non-tab");
        assert!(validate_whitespace_rule(negated_a).is_ok());
        let negated_b = parse_whitespace_rule("tab-in-indent,-indent-with-non-tab");
        assert!(validate_whitespace_rule(negated_b).is_ok());
        let negated_c = parse_whitespace_rule("tab-in-indent,indent-with-non-tab,-tab-in-indent");
        assert!(validate_whitespace_rule(negated_c).is_ok());
    }

    #[test]
    fn cli_copy_options_resolve_single_double_harder_and_invalid() {
        let single = DiffArgs {
            find_copies: vec!["50".to_string()],
            ..DiffArgs::default()
        };
        assert_eq!(
            resolve_cli_rename_copy_options(&single).unwrap(),
            Some((Some(30000), CopyDetectMode::ModifiedSources))
        );

        let double = DiffArgs {
            find_copies: vec!["50".to_string(), "80%".to_string()],
            ..DiffArgs::default()
        };
        assert_eq!(
            resolve_cli_rename_copy_options(&double).unwrap(),
            Some((Some(48000), CopyDetectMode::AllSources))
        );

        let harder = DiffArgs {
            find_copies_harder: true,
            ..DiffArgs::default()
        };
        assert_eq!(
            resolve_cli_rename_copy_options(&harder).unwrap(),
            Some((Some(30000), CopyDetectMode::AllSources))
        );

        let bad = DiffArgs {
            find_copies: vec!["abc".to_string()],
            ..DiffArgs::default()
        };
        assert!(resolve_cli_rename_copy_options(&bad).is_err());
    }

    #[test]
    fn cli_rename_limit_parses_non_negative_negative_and_rejects_invalid() {
        let parse = |val: Option<&str>| {
            let args = DiffArgs {
                rename_limit: val.map(str::to_string),
                ..DiffArgs::default()
            };
            resolve_cli_rename_limit(&args)
        };
        assert_eq!(parse(None).unwrap(), None);
        assert_eq!(parse(Some("0")).unwrap(), Some(0));
        assert_eq!(parse(Some("1")).unwrap(), Some(1));
        assert_eq!(parse(Some("1k")).unwrap(), Some(1024));
        assert_eq!(parse(Some("-1")).unwrap(), Some(0));
        assert_eq!(parse(Some("-100")).unwrap(), Some(0));
        assert!(parse(Some("abc")).is_err());
        assert!(parse(Some("")).is_err());
        assert!(parse(Some("99999999999999999999999999999")).is_err());
    }

    /// Git `diff.c parse_num` parity pins, including the five-significant-
    /// digit scale cutoff (2026-08-05 R0-4 review): digits past the fifth
    /// are dropped from BOTH the numerator and the scale, so `0.000019`
    /// is 1/100000 = score 0 (the callers map 0 to the 50% default),
    /// never a near-zero threshold that would pair almost anything.
    #[test]
    fn rename_score_matches_git_parse_num() {
        assert_eq!(parse_rename_score("50").unwrap(), 30000);
        assert_eq!(parse_rename_score("505").unwrap(), 30300);
        assert_eq!(parse_rename_score("50%").unwrap(), 30000);
        assert_eq!(parse_rename_score("12.5%").unwrap(), 7500);
        assert_eq!(parse_rename_score("0.505").unwrap(), 30300);
        assert_eq!(parse_rename_score("50000").unwrap(), 30000);
        assert_eq!(parse_rename_score("100%").unwrap(), 60000);
        assert_eq!(parse_rename_score("101%").unwrap(), 60000);
        assert_eq!(parse_rename_score("0.000019").unwrap(), 0);
        assert_eq!(parse_rename_score("0.00002").unwrap(), 1);
        assert_eq!(
            parse_rename_score("123456").unwrap(),
            parse_rename_score("12345").unwrap(),
            "the sixth significant digit is dropped, like Git"
        );
        // Git's digitless zero forms: score 0, which callers map to the
        // 50% default — never a usage error.
        assert_eq!(parse_rename_score("").unwrap(), 0);
        assert_eq!(parse_rename_score("%").unwrap(), 0);
        assert_eq!(parse_rename_score(".").unwrap(), 0);
        assert_eq!(parse_rename_score(".%").unwrap(), 0);
        // Malformed tails stay errors.
        assert!(parse_rename_score("1.2.3").is_err());
        assert!(parse_rename_score("abc").is_err());
        assert!(parse_rename_score("9x").is_err());
    }
}
