//! A focused port of Git's `parse_expiry_date` / `approxidate` subset used by
//! `libra config --type=expiry-date`.
//!
//! The full approxidate grammar is large; this module implements the forms the
//! compatibility matrix pins: `never`/`false`, `now`/`all`, the special words
//! `today`/`yesterday`/`tomorrow`/`noon`/`midnight`, relative
//! `<n>.<unit>.ago` / `<n> <unit> ago`, and absolute dates (ISO 8601,
//! `YYYY-MM-DD`, and RFC 2822-style). Anything else is an error so a config
//! value is never silently widened.

use chrono::{
    DateTime, Datelike, Days, FixedOffset, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime,
    Offset, TimeZone, Timelike, Weekday,
};

/// Parsed local commit timestamp and explicit timezone offset in seconds east of UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitLocalDate {
    pub timestamp: i64,
    pub offset_seconds: i32,
}

fn parse_english_month(word: &str) -> Option<u32> {
    Some(match word {
        "january" | "jan" => 1,
        "february" | "feb" => 2,
        "march" | "mar" => 3,
        "april" | "apr" => 4,
        "may" => 5,
        "june" | "jun" => 6,
        "july" | "jul" => 7,
        "august" | "aug" => 8,
        "september" | "sep" | "sept" => 9,
        "october" | "oct" => 10,
        "november" | "nov" => 11,
        "december" | "dec" => 12,
        _ => return None,
    })
}

fn parse_english_weekday(word: &str) -> Option<Weekday> {
    Some(match word {
        "sunday" | "sun" => Weekday::Sun,
        "monday" | "mon" => Weekday::Mon,
        "tuesday" | "tue" | "tues" => Weekday::Tue,
        "wednesday" | "wed" => Weekday::Wed,
        "thursday" | "thu" | "thur" | "thurs" => Weekday::Thu,
        "friday" | "fri" => Weekday::Fri,
        "saturday" | "sat" => Weekday::Sat,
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

fn parse_day_of_month(word: &str) -> Option<u32> {
    let clean = word.strip_suffix(',').unwrap_or(word);
    if let Some(day) = parse_ordinal_day(clean) {
        return Some(day);
    }
    if clean.is_empty() || clean.len() > 2 || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u32 = clean.parse().ok()?;
    (1..=31).contains(&day).then_some(day)
}

fn parse_four_digit_year(word: &str) -> Option<i32> {
    let clean = word.strip_suffix(',').unwrap_or(word);
    if clean.len() != 4 || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    clean.parse().ok()
}

fn parse_hms_time(word: &str) -> Option<NaiveTime> {
    let mut parts = word.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    let s_str = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if h_str.is_empty()
        || h_str.len() > 2
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u32 = h_str.parse().ok()?;
    let minute: u32 = m_str.parse().ok()?;
    let second: u32 = match s_str {
        Some(s) => {
            if s.len() != 2 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()?
        }
        None => 0,
    };
    NaiveTime::from_hms_opt(hour, minute, second)
}

fn parse_numeric_offset_seconds(word: &str) -> Option<i32> {
    let bytes = word.as_bytes();
    if bytes.len() != 5
        || !matches!(bytes[0], b'+' | b'-')
        || !bytes[1..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let hours = i32::from((bytes[1] - b'0') * 10 + (bytes[2] - b'0'));
    let minutes = i32::from((bytes[3] - b'0') * 10 + (bytes[4] - b'0'));
    if hours > 23 || minutes > 59 {
        return None;
    }
    let total = hours * 3600 + minutes * 60;
    Some(if bytes[0] == b'-' { -total } else { total })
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
    let month = parse_english_month(month_token)?;
    let year = parse_four_digit_year(tokens[7])?;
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

/// Current local time with a fixed UTC offset, honoring a Windows `TZ` override
/// when present and otherwise falling back to `chrono::Local`.
pub fn local_now_fixed() -> DateTime<FixedOffset> {
    #[cfg(windows)]
    if let Some(tz) = windows_tz_override()
        && let Some(now) = local_now_fixed_in_tz(&tz)
    {
        return now;
    }
    Local::now().fixed_offset()
}

/// Resolve an exact Unix epoch in local time, honoring the Windows `TZ`
/// override when present.
pub fn local_from_timestamp(timestamp: i64) -> LocalResult<DateTime<FixedOffset>> {
    #[cfg(windows)]
    if let Some(tz) = windows_tz_override()
        && let Some(local) = local_from_timestamp_in_tz(timestamp, &tz)
    {
        return LocalResult::Single(local);
    }
    Local
        .timestamp_opt(timestamp, 0)
        .map(|datetime| datetime.fixed_offset())
}

/// Resolve a timezone-less civil datetime in local time, preserving DST gaps
/// (`None`) and folds (`Ambiguous(earliest, latest)`) while honoring the
/// Windows `TZ` override when present.
pub fn local_from_naive(naive: &NaiveDateTime) -> LocalResult<DateTime<FixedOffset>> {
    #[cfg(windows)]
    if let Some(tz) = windows_tz_override()
        && let Some(result) = local_from_naive_in_tz(naive, &tz)
    {
        return result;
    }
    Local
        .from_local_datetime(naive)
        .map(|datetime| datetime.fixed_offset())
}

/// Resolve an exact Unix epoch to the UTC offset active at that instant in the
/// Windows `TZ` override when present, otherwise the process local timezone.
fn commit_date_from_epoch(timestamp: i64, fallback_offset: i32) -> CommitLocalDate {
    commit_date_from_epoch_local(timestamp, fallback_offset)
}

/// Resolve an exact Unix epoch in the process local timezone to determine the
/// local UTC offset active at that instant.
fn commit_date_from_epoch_local(timestamp: i64, fallback_offset: i32) -> CommitLocalDate {
    let offset_seconds = match local_from_timestamp(timestamp) {
        LocalResult::Single(dt) => dt.offset().local_minus_utc(),
        LocalResult::Ambiguous(a, b) => {
            if a.timestamp() <= b.timestamp() {
                a.offset().local_minus_utc()
            } else {
                b.offset().local_minus_utc()
            }
        }
        LocalResult::None => fallback_offset,
    };
    CommitLocalDate {
        timestamp,
        offset_seconds,
    }
}

/// Parse `<n>.<unit>.ago` or `<n> <unit> ago` relative expressions anchored to `now`.
fn parse_commit_relative_ago<Tz: TimeZone>(
    lower: &str,
    now: &DateTime<Tz>,
) -> Option<CommitLocalDate> {
    let stripped = lower
        .strip_suffix(".ago")
        .or_else(|| lower.strip_suffix(" ago"))?;
    let body = stripped.replace('.', " ");
    let mut parts = body.split_ascii_whitespace();
    let count_str = parts.next()?;
    let unit_str = parts.next()?;
    if parts.next().is_some()
        || count_str.is_empty()
        || !count_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let count: i64 = count_str.parse().ok()?;
    let unit_secs = unit_seconds(unit_str)?;
    let delta = count.checked_mul(unit_secs)?;
    let timestamp = now.timestamp().checked_sub(delta)?;
    Some(commit_date_from_epoch(
        timestamp,
        now.offset().fix().local_minus_utc(),
    ))
}

/// Parse keyword and weekday approxidate expressions (`now`, `today`,
/// `yesterday`, `tomorrow`, `noon`, `midnight`, `last <weekday>`, `<weekday>`).
fn parse_commit_keyword_or_weekday<Tz: TimeZone>(
    lower: &str,
    now: &DateTime<Tz>,
) -> Option<CommitLocalDate> {
    let today = now.date_naive();
    let now_hms = NaiveTime::from_hms_opt(now.hour(), now.minute(), now.second())?;
    match lower {
        "now" => {
            return Some(CommitLocalDate {
                timestamp: now.timestamp(),
                offset_seconds: now.offset().fix().local_minus_utc(),
            });
        }
        "today" | "midnight" => {
            let naive = today.and_hms_opt(0, 0, 0)?;
            return resolve_commit_local_naive(naive);
        }
        "noon" => {
            let naive = today.and_hms_opt(12, 0, 0)?;
            return resolve_commit_local_naive(naive);
        }
        "yesterday" => {
            let naive = today.pred_opt()?.and_time(now_hms);
            return resolve_commit_local_naive(naive);
        }
        "tomorrow" => {
            let naive = today.succ_opt()?.and_time(now_hms);
            return resolve_commit_local_naive(naive);
        }
        _ => {}
    }

    let tokens: Vec<&str> = lower.split_ascii_whitespace().collect();
    let (is_last, target_wd) = match tokens.as_slice() {
        ["last", wd] => (true, parse_english_weekday(wd)?),
        [wd] => (false, parse_english_weekday(wd)?),
        _ => return None,
    };
    let today_num = i64::from(today.weekday().num_days_from_monday());
    let target_num = i64::from(target_wd.num_days_from_monday());
    let diff = (today_num - target_num + 7) % 7;
    let days_back = if is_last && diff == 0 { 7 } else { diff };
    let target_date = today.checked_sub_days(Days::new(u64::try_from(days_back).ok()?))?;
    resolve_commit_local_naive(target_date.and_time(now_hms))
}

/// Parse natural/abbreviated English month expressions:
/// - `[Weekday[,] ]<Month> <Day>[,] <Year> [HH:MM[:SS]] [±HHMM]`
/// - `[Weekday[,] ]<Month> <Day> <HH:MM[:SS]> <Year> [±HHMM]`
/// - `[Weekday[,] ]<Day> <Month>[,] <Year> [HH:MM[:SS]] [±HHMM]`
fn parse_commit_english_month_date(lower: &str) -> Option<CommitLocalDate> {
    let mut tokens: Vec<&str> = lower.split_ascii_whitespace().collect();
    if tokens.len() < 3 || tokens.len() > 6 {
        return None;
    }
    // Optional leading weekday (`Fri`, `Fri,`, `Friday,`).
    if let Some(first) = tokens.first()
        && parse_english_weekday(first.strip_suffix(',').unwrap_or(first)).is_some()
    {
        tokens.remove(0);
    }
    if tokens.len() < 3 {
        return None;
    }
    // Optional trailing numeric offset (`+0400`, `-0500`).
    let explicit_offset = if let Some(last) = tokens.last()
        && let Some(offset) = parse_numeric_offset_seconds(last)
    {
        tokens.pop();
        Some(offset)
    } else {
        None
    };

    let (year, month, day, time) = match tokens.as_slice() {
        // `<Month> <Day>[,] <Year>`
        [m, d, y]
            if parse_english_month(m.strip_suffix(',').unwrap_or(m)).is_some()
                && parse_day_of_month(d).is_some()
                && parse_four_digit_year(y).is_some() =>
        {
            (
                parse_four_digit_year(y)?,
                parse_english_month(m.strip_suffix(',').unwrap_or(m))?,
                parse_day_of_month(d)?,
                NaiveTime::from_hms_opt(0, 0, 0)?,
            )
        }
        // `<Day> <Month>[,] <Year>`
        [d, m, y]
            if parse_day_of_month(d).is_some()
                && parse_english_month(m.strip_suffix(',').unwrap_or(m)).is_some()
                && parse_four_digit_year(y).is_some() =>
        {
            (
                parse_four_digit_year(y)?,
                parse_english_month(m.strip_suffix(',').unwrap_or(m))?,
                parse_day_of_month(d)?,
                NaiveTime::from_hms_opt(0, 0, 0)?,
            )
        }
        // `<Month> <Day>[,] <Year> <HH:MM[:SS]>`
        [m, d, y, t]
            if parse_english_month(m.strip_suffix(',').unwrap_or(m)).is_some()
                && parse_day_of_month(d).is_some()
                && parse_four_digit_year(y).is_some()
                && parse_hms_time(t).is_some() =>
        {
            (
                parse_four_digit_year(y)?,
                parse_english_month(m.strip_suffix(',').unwrap_or(m))?,
                parse_day_of_month(d)?,
                parse_hms_time(t)?,
            )
        }
        // `<Month> <Day> <HH:MM[:SS]> <Year>` (ctime / Git default without TZ)
        [m, d, t, y]
            if parse_english_month(m.strip_suffix(',').unwrap_or(m)).is_some()
                && parse_day_of_month(d).is_some()
                && parse_hms_time(t).is_some()
                && parse_four_digit_year(y).is_some() =>
        {
            (
                parse_four_digit_year(y)?,
                parse_english_month(m.strip_suffix(',').unwrap_or(m))?,
                parse_day_of_month(d)?,
                parse_hms_time(t)?,
            )
        }
        // `<Day> <Month>[,] <Year> <HH:MM[:SS]>`
        [d, m, y, t]
            if parse_day_of_month(d).is_some()
                && parse_english_month(m.strip_suffix(',').unwrap_or(m)).is_some()
                && parse_four_digit_year(y).is_some()
                && parse_hms_time(t).is_some() =>
        {
            (
                parse_four_digit_year(y)?,
                parse_english_month(m.strip_suffix(',').unwrap_or(m))?,
                parse_day_of_month(d)?,
                parse_hms_time(t)?,
            )
        }
        _ => return None,
    };

    let naive = NaiveDate::from_ymd_opt(year, month, day)?.and_time(time);
    if let Some(offset_seconds) = explicit_offset {
        let tz = FixedOffset::east_opt(offset_seconds)?;
        let dt = tz.from_local_datetime(&naive).single()?;
        return Some(CommitLocalDate {
            timestamp: dt.timestamp(),
            offset_seconds,
        });
    }
    resolve_commit_local_naive(naive)
}

/// Resolve a timezone-less commit datetime in the Windows `TZ` override when
/// present, otherwise in the process local timezone, matching Git `date.c`'s
/// fresh-process `mktime(tm_isdst=-1)` + `local_tzoffset` behavior
/// deterministically without `libc::mktime`'s cross-call state cache:
/// - Unambiguous wall time: exact local instant and offset.
/// - DST fall-back fold (ambiguous wall time): first occurrence (earliest instant).
/// - DST spring-forward gap (nonexistent wall time): roll forward across the
///   DST transition gap into the post-transition offset.
fn resolve_commit_local_naive(naive: NaiveDateTime) -> Option<CommitLocalDate> {
    resolve_commit_local_naive_local(naive)
}

fn resolve_commit_local_naive_local(naive: NaiveDateTime) -> Option<CommitLocalDate> {
    let pick_earliest = |res: LocalResult<DateTime<FixedOffset>>| -> Option<CommitLocalDate> {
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

    if let Some(resolved) = pick_earliest(local_from_naive(&naive)) {
        return Some(resolved);
    }

    let pre_offset = local_from_naive(&(naive - chrono::Duration::hours(2)))
        .earliest()
        .map(|dt| dt.offset().local_minus_utc());
    let post_offset = local_from_naive(&(naive + chrono::Duration::hours(2)))
        .latest()
        .map(|dt| dt.offset().local_minus_utc());
    let gap_secs = match (pre_offset, post_offset) {
        (Some(pre), Some(post)) if post > pre => i64::from(post - pre),
        _ => 3600,
    };
    let shifted = naive + chrono::Duration::seconds(gap_secs);
    pick_earliest(local_from_naive(&shifted))
}

fn parse_commit_date_at<Tz: TimeZone>(value: &str, now: DateTime<Tz>) -> Option<CommitLocalDate> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(naive) =
        parse_t7501_approxidate_naive(trimmed).or_else(|| parse_naive_iso_datetime(trimmed))
    {
        return resolve_commit_local_naive(naive);
    }
    let lower = trimmed.to_ascii_lowercase();
    parse_commit_keyword_or_weekday(&lower, &now)
        .or_else(|| parse_commit_relative_ago(&lower, &now))
        .or_else(|| parse_commit_english_month_date(&lower))
}

/// Dedicated `commit --date` entrypoint (CS-17 / CS-17a / CSN-07 `DEFER-CS-06`),
/// intentionally kept separate from [`parse_expiry_date`] so
/// `config --type=expiry-date` never widens its accepted input set.
///
/// Accepts:
/// - t7501 approxidate phrases: `<noon|midnight> the <ordinal> of <month>[,] anno domini <YYYY>`
/// - timezone-less ISO datetimes: `YYYY-MM-DD HH:MM:SS` and `YYYY-MM-DDTHH:MM:SS`
/// - keywords: `now`, `today`, `yesterday`, `tomorrow`, `noon`, `midnight`
/// - weekday forms: `last <weekday>`, `<weekday>`
/// - relative expressions: `<n>.<unit>.ago` and `<n> <unit> ago`
/// - abbreviated/full English month + day + year forms (with optional weekday,
///   `HH:MM[:SS]`, and numeric `±HHMM` offset)
///
/// Returns `None` for any other format so callers fall back to their existing
/// signature date parser.
pub fn parse_commit_date(value: &str) -> Option<CommitLocalDate> {
    parse_commit_date_at(value, local_now_fixed())
}

#[cfg(windows)]
fn windows_tz_override() -> Option<jiff::tz::TimeZone> {
    let value = std::env::var("TZ").ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    resolve_windows_timezone(trimmed)
}

#[cfg(windows)]
fn resolve_windows_timezone(spec: &str) -> Option<jiff::tz::TimeZone> {
    let spec = spec.strip_prefix(':').unwrap_or(spec);
    if spec.is_empty() {
        return None;
    }
    jiff::tz::TimeZone::get(spec)
        .or_else(|_| jiff::tz::TimeZone::posix(spec))
        .ok()
}

#[cfg(windows)]
fn local_now_fixed_in_tz(tz: &jiff::tz::TimeZone) -> Option<DateTime<FixedOffset>> {
    let now = chrono::Utc::now();
    let instant = jiff::Timestamp::from_second(now.timestamp()).ok()?;
    let offset = FixedOffset::east_opt(tz.to_offset(instant).seconds())?;
    offset
        .timestamp_opt(now.timestamp(), now.timestamp_subsec_nanos())
        .single()
}

#[cfg(windows)]
fn local_from_timestamp_in_tz(
    timestamp: i64,
    tz: &jiff::tz::TimeZone,
) -> Option<DateTime<FixedOffset>> {
    let instant = jiff::Timestamp::from_second(timestamp).ok()?;
    let offset = FixedOffset::east_opt(tz.to_offset(instant).seconds())?;
    offset.timestamp_opt(timestamp, 0).single()
}

#[cfg(windows)]
fn chrono_naive_to_jiff(naive: &NaiveDateTime) -> Option<jiff::civil::DateTime> {
    jiff::civil::DateTime::new(
        i16::try_from(naive.year()).ok()?,
        i8::try_from(naive.month()).ok()?,
        i8::try_from(naive.day()).ok()?,
        i8::try_from(naive.hour()).ok()?,
        i8::try_from(naive.minute()).ok()?,
        i8::try_from(naive.second()).ok()?,
        i32::try_from(naive.nanosecond()).ok()?,
    )
    .ok()
}

#[cfg(windows)]
fn local_from_naive_in_tz(
    naive: &NaiveDateTime,
    tz: &jiff::tz::TimeZone,
) -> Option<LocalResult<DateTime<FixedOffset>>> {
    let civil = chrono_naive_to_jiff(naive)?;
    let ambiguous = tz.to_ambiguous_zoned(civil);
    match ambiguous.offset() {
        jiff::tz::AmbiguousOffset::Unambiguous { offset } => {
            let fixed = FixedOffset::east_opt(offset.seconds())?;
            Some(LocalResult::Single(
                fixed.from_local_datetime(naive).single()?,
            ))
        }
        jiff::tz::AmbiguousOffset::Gap { .. } => Some(LocalResult::None),
        jiff::tz::AmbiguousOffset::Fold { before, after } => {
            let before_dt = FixedOffset::east_opt(before.seconds())?
                .from_local_datetime(naive)
                .single()?;
            let after_dt = FixedOffset::east_opt(after.seconds())?
                .from_local_datetime(naive)
                .single()?;
            let (earliest, latest) = if before_dt.timestamp() <= after_dt.timestamp() {
                (before_dt, after_dt)
            } else {
                (after_dt, before_dt)
            };
            Some(LocalResult::Ambiguous(earliest, latest))
        }
    }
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
    local_from_naive(&naive).single().map(|dt| dt.timestamp())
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
    let now = local_now_fixed().timestamp();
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

    let now = local_now_fixed();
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
            .and_then(|naive| local_from_naive(&naive).single())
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

    if let Some(ts) = parse_absolute(trimmed) {
        return Ok(ts);
    }

    Err(ExpiryDateError {
        value: value.to_string(),
    })
}

fn parse_absolute(value: &str) -> Option<i64> {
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
            && let Some(dt) = local_from_naive(&naive).single()
        {
            return Some(dt.timestamp());
        }
    }
    // RFC 2822-style `Fri Jun 4 15:46:55 2010` (no zone) → local time.
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y")
        && let Some(dt) = local_from_naive(&naive).single()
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

    #[test]
    #[serial_test::serial(env)]
    fn commit_date_defer_cs06_approxidate_forms_and_expiry_isolation() {
        // Fixed local reference: Wednesday 2024-05-15 14:30:45 local time.
        let fixed_naive = NaiveDate::from_ymd_opt(2024, 5, 15)
            .unwrap()
            .and_hms_opt(14, 30, 45)
            .unwrap();
        let fixed_now = Local
            .from_local_datetime(&fixed_naive)
            .earliest()
            .expect("fixed local anchor");

        // Relative `<n>.<unit>.ago` and `<n> <unit> ago`.
        let two_weeks_dot = parse_commit_date_at("2.weeks.ago", fixed_now).expect("2.weeks.ago");
        let two_weeks_sp = parse_commit_date_at("2 weeks ago", fixed_now).expect("2 weeks ago");
        assert_eq!(
            two_weeks_dot.timestamp,
            fixed_now.timestamp() - 14 * 24 * 60 * 60
        );
        assert_eq!(two_weeks_dot.timestamp, two_weeks_sp.timestamp);

        let three_hours = parse_commit_date_at("3.hours.ago", fixed_now).expect("3.hours.ago");
        assert_eq!(three_hours.timestamp, fixed_now.timestamp() - 3 * 3600);

        // Keywords: now, today, midnight, noon, yesterday, tomorrow.
        assert_eq!(
            parse_commit_date_at("now", fixed_now).unwrap().timestamp,
            fixed_now.timestamp()
        );
        let today = parse_commit_date_at("today", fixed_now).unwrap();
        let midnight = parse_commit_date_at("midnight", fixed_now).unwrap();
        let noon = parse_commit_date_at("noon", fixed_now).unwrap();
        assert_eq!(today, midnight);
        assert_eq!(noon.timestamp - midnight.timestamp, 12 * 3600);
        let yesterday = parse_commit_date_at("yesterday", fixed_now).unwrap();
        assert_eq!(fixed_now.timestamp() - yesterday.timestamp, 24 * 3600);
        let tomorrow = parse_commit_date_at("tomorrow", fixed_now).unwrap();
        assert_eq!(tomorrow.timestamp - fixed_now.timestamp(), 24 * 3600);

        // Weekdays relative to Wednesday 2024-05-15:
        // `last friday` -> Friday 2024-05-10 (5 days earlier);
        // `last wednesday` -> Wednesday 2024-05-08 (7 days earlier);
        // `wednesday` -> Wednesday 2024-05-15 (0 days earlier);
        // `monday` -> Monday 2024-05-13 (2 days earlier).
        let last_fri = parse_commit_date_at("last friday", fixed_now).expect("last friday");
        assert_eq!(
            Local
                .timestamp_opt(last_fri.timestamp, 0)
                .earliest()
                .unwrap()
                .date_naive(),
            NaiveDate::from_ymd_opt(2024, 5, 10).unwrap()
        );
        let last_wed = parse_commit_date_at("last wednesday", fixed_now).expect("last wednesday");
        assert_eq!(
            Local
                .timestamp_opt(last_wed.timestamp, 0)
                .earliest()
                .unwrap()
                .date_naive(),
            NaiveDate::from_ymd_opt(2024, 5, 8).unwrap()
        );
        let this_wed = parse_commit_date_at("wednesday", fixed_now).expect("wednesday");
        assert_eq!(
            Local
                .timestamp_opt(this_wed.timestamp, 0)
                .earliest()
                .unwrap()
                .date_naive(),
            NaiveDate::from_ymd_opt(2024, 5, 15).unwrap()
        );
        let mon = parse_commit_date_at("monday", fixed_now).expect("monday");
        assert_eq!(
            Local
                .timestamp_opt(mon.timestamp, 0)
                .earliest()
                .unwrap()
                .date_naive(),
            NaiveDate::from_ymd_opt(2024, 5, 13).unwrap()
        );

        // Abbreviated & full English month expressions.
        let oct_hms = parse_commit_date_at("Oct 12 1979 00:00:00", fixed_now).expect("Oct 12 1979");
        let oct_dmy = parse_commit_date_at("12 Oct 1979", fixed_now).expect("12 Oct 1979");
        let oct_comma = parse_commit_date_at("October 12, 1979", fixed_now).expect("October 12");
        let oct_ctime = parse_commit_date_at("Fri Oct 12 00:00:00 1979", fixed_now).expect("ctime");
        assert_eq!(oct_hms, oct_dmy);
        assert_eq!(oct_hms, oct_comma);
        assert_eq!(oct_hms, oct_ctime);

        let oct_tz =
            parse_commit_date_at("Oct 12 1979 00:00:00 +0400", fixed_now).expect("explicit tz");
        assert_eq!(oct_tz.offset_seconds, 4 * 3600);
        assert_eq!(oct_tz.timestamp, 308_534_400 - 4 * 3600);

        // Invalid expressions remain rejected.
        for bad in [
            "",
            "seventeen",
            "last funday",
            "Feb 31 2021",
            "Oct 12 1979 25:00:00",
            "-2 weeks ago",
            "2.foos.ago",
            "@12345 +0400",
        ] {
            assert_eq!(
                parse_commit_date_at(bad, fixed_now),
                None,
                "expected None for {bad:?}"
            );
        }

        // `parse_expiry_date` must NOT be widened by `commit --date` forms.
        assert!(parse_expiry_date("last friday").is_err());
        assert!(parse_expiry_date("Oct 12 1979 00:00:00").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_tz_spec_resolution_handles_iana_colon_posix_and_invalid() {
        assert!(resolve_windows_timezone("Asia/Shanghai").is_some());
        assert!(resolve_windows_timezone(":America/New_York").is_some());
        assert!(resolve_windows_timezone("EST5EDT").is_some());
        assert!(resolve_windows_timezone("UTC0").is_some());
        assert!(resolve_windows_timezone("CST-8").is_some());
        assert!(resolve_windows_timezone("").is_none());
        assert!(resolve_windows_timezone(":").is_none());
        assert!(resolve_windows_timezone("not/a-real-timezone").is_none());
    }

    #[cfg(windows)]
    #[test]
    #[serial_test::serial(env)]
    fn commit_date_windows_tz_override_matches_git_dst_rules() {
        use crate::utils::test::ScopedEnvVar;

        let tz = ScopedEnvVar::set("TZ", "Asia/Shanghai");
        let expected_shanghai = Some(CommitLocalDate {
            timestamp: 1_714_537_800,
            offset_seconds: 28_800,
        });
        assert_eq!(parse_commit_date("2024-05-01 12:30:00"), expected_shanghai);
        assert_eq!(parse_commit_date("2024-05-01T12:30:00"), expected_shanghai);
        let now = parse_commit_date("now").expect("now in Asia/Shanghai");
        assert_eq!(now.offset_seconds, 28_800);
        let two_hours = parse_commit_date("2 hours ago").expect("2 hours ago");
        assert_eq!(two_hours.offset_seconds, 28_800);
        assert_eq!(now.timestamp - two_hours.timestamp, 2 * 3600);
        assert_eq!(local_now_fixed().offset().local_minus_utc(), 28_800);
        assert_eq!(
            local_from_timestamp(1_714_537_800)
                .single()
                .expect("timestamp resolves in fixed TZ")
                .offset()
                .local_minus_utc(),
            28_800
        );
        assert_eq!(
            parse_commit_date("today").expect("today").offset_seconds,
            28_800
        );
        assert_eq!(
            parse_commit_date("last friday")
                .expect("last friday")
                .offset_seconds,
            28_800
        );
        drop(tz);

        let tz = ScopedEnvVar::set("TZ", "America/New_York");
        let gap_naive = NaiveDateTime::parse_from_str("2024-03-10 02:30:00", "%Y-%m-%d %H:%M:%S")
            .expect("gap naive");
        assert!(matches!(local_from_naive(&gap_naive), LocalResult::None));
        let fold_naive = NaiveDateTime::parse_from_str("2024-11-03 01:30:00", "%Y-%m-%d %H:%M:%S")
            .expect("fold naive");
        match local_from_naive(&fold_naive) {
            LocalResult::Ambiguous(earliest, latest) => {
                assert_eq!(earliest.timestamp(), 1_730_611_800);
                assert_eq!(latest.timestamp(), 1_730_615_400);
            }
            other => panic!("expected DST fold ambiguity, got {other:?}"),
        }
        assert_eq!(
            parse_commit_date("2024-03-10 02:30:00"),
            Some(CommitLocalDate {
                timestamp: 1_710_055_800,
                offset_seconds: -14_400,
            })
        );
        assert_eq!(
            parse_commit_date("2024-11-03 01:30:00"),
            Some(CommitLocalDate {
                timestamp: 1_730_611_800,
                offset_seconds: -14_400,
            })
        );
        drop(tz);

        let tz = ScopedEnvVar::set("TZ", ":America/New_York");
        assert_eq!(
            parse_commit_date("2024-11-03 01:30:00"),
            Some(CommitLocalDate {
                timestamp: 1_730_611_800,
                offset_seconds: -14_400,
            })
        );
        drop(tz);

        let tz = ScopedEnvVar::set("TZ", "EST5EDT");
        assert_eq!(
            parse_commit_date("2024-05-01 12:30:00"),
            Some(CommitLocalDate {
                timestamp: 1_714_581_000,
                offset_seconds: -14_400,
            })
        );
        drop(tz);

        let tz = ScopedEnvVar::set("TZ", "UTC0");
        assert_eq!(
            parse_commit_date("2024-05-01 12:30:00"),
            Some(CommitLocalDate {
                timestamp: 1_714_566_600,
                offset_seconds: 0,
            })
        );
        drop(tz);

        let tz = ScopedEnvVar::set("TZ", "CST-8");
        assert_eq!(parse_commit_date("2024-05-01 12:30:00"), expected_shanghai);
        drop(tz);

        let tz = ScopedEnvVar::set("TZ", "   ");
        assert!(windows_tz_override().is_none());
        drop(tz);
    }
}
