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

pub(crate) struct ResolvedDiffConfig {
    pub(super) context: usize,
    pub(super) rename_threshold: Option<u32>,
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
    let rename_threshold = match resolve_rename_threshold(args)? {
        Some(threshold) => Some(threshold),
        None if args.no_renames => None,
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
    let color_moved_ws = parse_color_moved_ws(&args.color_moved_ws)?;
    Ok(ResolvedDiffConfig {
        context,
        rename_threshold,
        rename_limit,
        rename_comparison_budget,
        color_moved_ws,
        prefixes,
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
/// Git's 50% default; false disables detection. Copy detection degrades to
/// rename detection because Libra does not expose `-C`.
async fn configured_diff_renames() -> Result<Option<u32>, DiffError> {
    let Some(value) = read_diff_config("diff.renames").await? else {
        return Ok(Some(DEFAULT_RENAME_SCORE));
    };
    let normalized = value.to_ascii_lowercase();
    if normalized == "copies" || normalized == "copy" {
        return Ok(Some(DEFAULT_RENAME_SCORE));
    }
    match crate::internal::config::parse_git_config_bool(&value) {
        Some(true) => Ok(Some(DEFAULT_RENAME_SCORE)),
        Some(false) => Ok(None),
        None => Err(DiffError::InvalidDiffConfig {
            key: "diff.renames",
            value,
        }),
    }
}

fn resolve_rename_threshold(args: &DiffArgs) -> Result<Option<u32>, DiffError> {
    if args.no_renames {
        return Ok(None);
    }
    let Some(raw) = args.find_renames.as_ref() else {
        return Ok(None);
    };
    let score = parse_rename_score(raw)?;
    // Git treats a zero minimum score as the 50% default before pairing.
    Ok(Some(if score == 0 {
        DEFAULT_RENAME_SCORE
    } else {
        score
    }))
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
    use super::{DiffArgs, parse_rename_score, resolve_cli_rename_limit};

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
