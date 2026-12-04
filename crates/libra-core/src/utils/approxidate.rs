//! A focused port of Git's `parse_expiry_date` / `approxidate` subset used by
//! `libra config --type=expiry-date`.
//!
//! The full approxidate grammar is large; this module implements the forms the
//! compatibility matrix pins: `never`/`false`, `now`/`all`, the special words
//! `today`/`yesterday`/`tomorrow`/`noon`/`midnight`, relative
//! `<n>.<unit>.ago` / `<n> <unit> ago`, and absolute dates (ISO 8601,
//! `YYYY-MM-DD`, and RFC 2822-style). Anything else is an error so a config
//! value is never silently widened.

use chrono::{DateTime, Datelike, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone};

/// Parsed local commit timestamp and explicit timezone offset in seconds east of UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitLocalDate {
    pub timestamp: i64,
    pub offset_seconds: i32,
}

fn parse_english_month_full(word: &str) -> Option<u32> {
    Some(match word {
        "january" => 1,
        "february" => 2,
        "march" => 3,
        "april" => 4,
        "may" => 5,
        "june" => 6,
        "july" => 7,
        "august" => 8,
        "september" => 9,
        "october" => 10,
        "november" => 11,
        "december" => 12,
        _ => return None,
    })
}

fn parse_ordinal_day(word: &str) -> Option<u32> {
    let (digits, suffix) = ["st", "nd", "rd", "th"]
        .into_iter()
        .find_map(|sfx| word.strip_suffix(sfx).map(|d| (d, sfx)))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u32 = digits.parse().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }
    let expected_suffix = match day {
        1 | 21 | 31 => "st",
        2 | 22 => "nd",
        3 | 23 => "rd",
        _ => "th",
    };
    (suffix == expected_suffix).then_some(day)
}

fn parse_t7501_approxidate_naive(value: &str) -> Option<NaiveDateTime> {
    let lower = value.trim().to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_ascii_whitespace().collect();
    if tokens.len() != 8 {
        return None;
    }
    let hour = match tokens[0] {
        "midnight" => 0,
        "noon" => 12,
        _ => return None,
    };
    if tokens[1] != "the" || tokens[3] != "of" || tokens[5] != "anno" || tokens[6] != "domini" {
        return None;
    }
    let day = parse_ordinal_day(tokens[2])?;
    let month_token = tokens[4].strip_suffix(',').unwrap_or(tokens[4]);
    let month = parse_english_month_full(month_token)?;
    let year_token = tokens[7];
    if year_token.len() != 4 || !year_token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i32 = year_token.parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, 0, 0)
}

fn parse_naive_iso_datetime(value: &str) -> Option<NaiveDateTime> {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b' ' | b'T')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S"))
        .ok()
}

/// Resolve a timezone-less commit datetime in the process local timezone,
/// matching Git `date.c`'s fresh-process `mktime(tm_isdst=-1)` + `local_tzoffset`
/// behavior deterministically without `libc::mktime`'s cross-call state cache:
/// - Unambiguous wall time: exact local instant and offset.
/// - DST fall-back fold (ambiguous wall time): first occurrence (earliest instant).
/// - DST spring-forward gap (nonexistent wall time): roll forward across the
///   DST transition gap into the post-transition offset.
fn resolve_commit_local_naive(naive: NaiveDateTime) -> Option<CommitLocalDate> {
    let pick_earliest = |res: LocalResult<DateTime<Local>>| -> Option<CommitLocalDate> {
        let dt = match res {
            LocalResult::Single(dt) => dt,
            LocalResult::Ambiguous(a, b) => {
                if a.timestamp() <= b.timestamp() {
                    a
                } else {
                    b
                }
            }
            LocalResult::None => return None,
        };
        Some(CommitLocalDate {
            timestamp: dt.timestamp(),
            offset_seconds: dt.offset().local_minus_utc(),
        })
    };

    if let Some(resolved) = pick_earliest(Local.from_local_datetime(&naive)) {
        return Some(resolved);
    }

    let pre_offset = Local
        .from_local_datetime(&(naive - chrono::Duration::hours(2)))
        .earliest()
        .map(|dt| dt.offset().local_minus_utc());
    let post_offset = Local
        .from_local_datetime(&(naive + chrono::Duration::hours(2)))
        .latest()
        .map(|dt| dt.offset().local_minus_utc());
    let gap_secs = match (pre_offset, post_offset) {
        (Some(pre), Some(post)) if post > pre => i64::from(post - pre),
        _ => 3600,
    };
    let shifted = naive + chrono::Duration::seconds(gap_secs);
    pick_earliest(Local.from_local_datetime(&shifted))
}

/// Dedicated `commit --date` entrypoint (CS-17 / CS-17a), intentionally kept
/// separate from [`parse_expiry_date`] so `config --type=expiry-date` never
/// widens its accepted input set.
///
/// Accepts:
/// - t7501 approxidate phrases: `<noon|midnight> the <ordinal> of <month>[,] anno domini <YYYY>`
/// - timezone-less ISO datetimes: `YYYY-MM-DD HH:MM:SS` and `YYYY-MM-DDTHH:MM:SS`
///
/// Returns `None` for any other format so callers fall back to their existing
/// signature date parser.
pub fn parse_commit_date(value: &str) -> Option<CommitLocalDate> {
    let naive = parse_t7501_approxidate_naive(value).or_else(|| parse_naive_iso_datetime(value))?;
    resolve_commit_local_naive(naive)
}

/// The value `now`/`all` maps to: far enough in the future that any real
/// timestamp compares as expired.
pub const TIME_MAX: i64 = i64::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiryDateError {
    value: String,
}

impl std::fmt::Display for ExpiryDateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}' is not a valid timestamp", self.value)
    }
}

impl std::error::Error for ExpiryDateError {}

fn unit_seconds(unit: &str) -> Option<i64> {
    let unit = unit.trim_end_matches('s');
    Some(match unit {
        "second" | "sec" => 1,
        "minute" | "min" => 60,
        "hour" | "hr" => 60 * 60,
        "day" => 24 * 60 * 60,
        "week" | "wk" => 7 * 24 * 60 * 60,
        // Git's approxidate uses calendar-ish months/years; the matrix only
        // pins day/hour/week forms, so keep the simple 30/365 approximation.
        "month" | "mon" => 30 * 24 * 60 * 60,
        "year" | "yr" => 365 * 24 * 60 * 60,
        _ => return None,
    })
}

fn local_midnight(date: NaiveDate) -> Option<i64> {
    let naive = date.and_hms_opt(0, 0, 0)?;
    Local
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.timestamp())
}

fn relative_ago(value: &str) -> Option<i64> {
    let lower = value.to_ascii_lowercase();
    let lower = lower.trim();
    // Accept `2.weeks.ago`, `2 weeks ago`, and `2.weeks`.
    let stripped = lower.strip_suffix(".ago").or_else(|| {
        lower
            .strip_suffix(" ago")
            .or_else(|| lower.strip_suffix(".ago"))
    });
    let body = stripped.unwrap_or(lower);
    let body = body.replace('.', " ");
    let mut parts = body.split_whitespace();
    let number: i64 = parts.next()?.parse().ok()?;
    let unit = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let seconds = unit_seconds(unit)?;
    let now = Local::now().timestamp();
    Some(now - number.saturating_mul(seconds))
}

/// Parse a Git expiry-date value.
pub fn parse_expiry_date(value: &str) -> Result<i64, ExpiryDateError> {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();

    match lower.as_str() {
        "never" | "false" => return Ok(0),
        "now" | "all" => return Ok(TIME_MAX),
        "" => {
            return Err(ExpiryDateError {
                value: value.to_string(),
            });
        }
        _ => {}
    }

    let now = Local::now();
    let today = now.date_naive();
    let special: Option<i64> = match lower.as_str() {
        "today" => local_midnight(today),
        "yesterday" => today
            .pred_opt()
            .and_then(local_midnight)
            .or(Some(now.timestamp() - 86_400)),
        "tomorrow" => Some(now.timestamp() + 86_400),
        "noon" => today
            .and_hms_opt(12, 0, 0)
            .and_then(|naive| Local.from_local_datetime(&naive).single())
            .map(|dt| dt.timestamp()),
        "midnight" => local_midnight(today),
        _ => None,
    };
    if let Some(ts) = special {
        return Ok(ts);
    }

    if let Some(ts) = relative_ago(trimmed) {
        return Ok(ts);
    }

    if let Some(ts) = parse_absolute(trimmed, now) {
        return Ok(ts);
    }

    Err(ExpiryDateError {
        value: value.to_string(),
    })
}

fn parse_absolute(value: &str, now: DateTime<Local>) -> Option<i64> {
    // `YYYY-MM-DD` → local midnight.
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return local_midnight(date);
    }
    // RFC 3339 / ISO 8601 with an explicit offset.
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.timestamp());
    }
    // `YYYY-MM-DD HH:MM:SS` / `YYYY-MM-DDTHH:MM:SS` (no offset) → local time.
    for format in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, format)
            && let Some(dt) = Local.from_local_datetime(&naive).single()
        {
            return Some(dt.timestamp());
        }
    }
    // RFC 2822-style `Fri Jun 4 15:46:55 2010` (no zone) → local time.
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y")
        && let Some(dt) = Local.from_local_datetime(&naive).single()
    {
        return Some(dt.timestamp());
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S %z") {
        return Some(naive.and_utc().timestamp());
    }
    // A bare unix timestamp is accepted like `log --since=<epoch>`.
    if let Ok(ts) = value.parse::<i64>() {
        return Some(ts);
    }
    let _ = now.day();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_and_now_match_git() {
        assert_eq!(parse_expiry_date("never").unwrap(), 0);
        assert_eq!(parse_expiry_date("false").unwrap(), 0);
        assert_eq!(parse_expiry_date("now").unwrap(), TIME_MAX);
        assert_eq!(parse_expiry_date("all").unwrap(), TIME_MAX);
    }

    #[test]
    fn relative_forms_are_in_the_past() {
        let now = Local::now().timestamp();
        for (value, expected_seconds) in [
            ("2.weeks.ago", 14 * 24 * 60 * 60),
            ("3.days.ago", 3 * 24 * 60 * 60),
            ("1.hour.ago", 60 * 60),
            ("3 days ago", 3 * 24 * 60 * 60),
        ] {
            let ts = parse_expiry_date(value).expect(value);
            let delta = now - ts;
            assert!(
                (delta - expected_seconds).abs() <= 2,
                "{value}: expected ~{expected_seconds}s ago, got {delta}"
            );
        }
    }

    #[test]
    fn absolute_forms_parse() {
        let ts = parse_expiry_date("2017-11-11T23:11:11").expect("iso");
        assert_eq!(
            Local
                .timestamp_opt(ts, 0)
                .single()
                .map(|dt| dt.naive_local()),
            NaiveDate::from_ymd_opt(2017, 11, 11)
                .unwrap()
                .and_hms_opt(23, 11, 11)
        );
        assert!(parse_expiry_date("2010-06-04").expect("date") > 0);
        assert!(parse_expiry_date("Fri Jun 4 15:46:55 2010").expect("rfc2822") > 0);
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(parse_expiry_date("abc").is_err());
        assert!(parse_expiry_date("").is_err());
    }

    #[test]
    fn commit_date_t7501_and_naive_iso_grammar() {
        assert_eq!(
            parse_t7501_approxidate_naive("midnight the 12th of october, anno domini 1979"),
            NaiveDate::from_ymd_opt(1979, 10, 12).and_then(|d| d.and_hms_opt(0, 0, 0))
        );
        assert_eq!(
            parse_t7501_approxidate_naive("noon the 1st of january anno domini 2000"),
            NaiveDate::from_ymd_opt(2000, 1, 1).and_then(|d| d.and_hms_opt(12, 0, 0))
        );
        assert_eq!(
            parse_t7501_approxidate_naive("midnight the 23rd of february, anno domini 2021"),
            NaiveDate::from_ymd_opt(2021, 2, 23).and_then(|d| d.and_hms_opt(0, 0, 0))
        );
        assert_eq!(parse_t7501_approxidate_naive("seventeen"), None);
        assert_eq!(parse_t7501_approxidate_naive("last friday"), None);
        assert_eq!(
            parse_t7501_approxidate_naive("midnight the 31st of february, anno domini 2021"),
            None
        );
        assert_eq!(
            parse_naive_iso_datetime("2024-05-01 12:30:00"),
            NaiveDate::from_ymd_opt(2024, 5, 1).and_then(|d| d.and_hms_opt(12, 30, 0))
        );
        assert_eq!(
            parse_naive_iso_datetime("2024-05-01T12:30:00"),
            NaiveDate::from_ymd_opt(2024, 5, 1).and_then(|d| d.and_hms_opt(12, 30, 0))
        );
        assert_eq!(parse_naive_iso_datetime("2024-05-01T12:30:00Z"), None);
        assert_eq!(parse_naive_iso_datetime("2024-05-01 12:30:00 +0800"), None);
    }
}
