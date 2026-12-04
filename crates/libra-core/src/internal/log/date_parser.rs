//! Date parsing helpers for log/reflog-style revision filters.
//!
//! Boundary: parser accepts Git-like relative and absolute date strings, returning
//! contextual errors for malformed input instead of silently broadening filters. Log
//! command tests cover valid aliases, invalid dates, and timezone-sensitive cases.

use anyhow::{Result, anyhow};
use chrono::{DateTime, Duration, NaiveDate, Utc};

/// Parse date strings used by `log` filters and `archive --mtime`.
/// Supports absolute dates (`YYYY-MM-DD`), full timestamps with timezone
/// (`YYYY-MM-DD HH:MM:SS ±HHMM`, RFC 3339, and ISO 8601 basic numeric offsets
/// `YYYY-MM-DDTHH:MM:SS±HHMM`), unix timestamps, and relative forms like
/// `1 week ago`, `3 days ago`, `2 hours ago`, `15 minutes ago`, `2 months ago`,
/// or `1 year ago`.
pub fn parse_date(input: &str) -> Result<i64> {
    let trimmed = input.trim();

    if let Some(ts) = parse_relative_date(trimmed) {
        return Ok(ts);
    }

    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let datetime = date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| anyhow!("invalid date: {trimmed}"))?
            .and_utc();
        return Ok(datetime.timestamp());
    }

    if let Ok(datetime) = DateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S %z") {
        return Ok(datetime.timestamp());
    }

    if let Ok(datetime) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(datetime.timestamp());
    }

    // ADR-AR-06-date: accept ISO 8601 `T`-separated basic numeric offsets
    // (`YYYY-MM-DDTHH:MM:SS±HHMM`) without altering existing space-separated or
    // RFC 3339 colon-offset parsing.
    if let Ok(datetime) = DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%z") {
        return Ok(datetime.timestamp());
    }

    if let Ok(timestamp) = trimmed.parse::<i64>() {
        return Ok(timestamp);
    }

    Err(anyhow!("invalid date format: {input}"))
}

fn parse_relative_date(input: &str) -> Option<i64> {
    let lower = input.to_lowercase();
    if !lower.contains("ago") {
        return None;
    }

    let mut parts = lower.split_whitespace();
    let value: i64 = parts.next()?.parse().ok()?;
    let unit = parts.next().unwrap_or_default();

    let delta = match unit {
        u if u.starts_with("week") => Duration::try_weeks(value)?,
        u if u.starts_with("day") => Duration::try_days(value)?,
        u if u.starts_with("hour") => Duration::try_hours(value)?,
        u if u.starts_with("min") => Duration::try_minutes(value)?,
        u if u.starts_with("month") => Duration::try_days(value.checked_mul(30)?)?,
        u if u.starts_with("year") => Duration::try_days(value.checked_mul(365)?)?,
        _ => return None,
    };

    let ts = Utc::now().checked_sub_signed(delta)?;
    Some(ts.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_absolute_date() {
        let ts = parse_date("2024-01-01").unwrap();
        assert!(ts > 0);
    }

    #[test]
    fn parse_relative_week() {
        let ts = parse_date("1 week ago").unwrap();
        assert!(ts < Utc::now().timestamp());
    }

    #[test]
    fn parse_relative_month_and_year() {
        let now = Utc::now().timestamp();
        let two_months = parse_date("2 months ago").unwrap();
        let one_year = parse_date("1 year ago").unwrap();

        assert!(two_months < now);
        assert!(one_year < now);
        assert!(two_months <= now - Duration::days(59).num_seconds());
        assert!(one_year <= now - Duration::days(364).num_seconds());
    }

    #[test]
    fn ar06_date_parser_t_basic_positive_offset() {
        let ts = parse_date("2005-04-07T22:13:13+0530").unwrap();
        let expected = parse_date("2005-04-07T22:13:13+05:30").unwrap();
        assert_eq!(ts, expected);
        assert_eq!(ts, 1_112_892_193);
    }

    #[test]
    fn ar06_date_parser_t_basic_negative_offset() {
        let ts = parse_date("2005-04-07T22:13:13-0200").unwrap();
        let expected = parse_date("2005-04-07T22:13:13-02:00").unwrap();
        assert_eq!(ts, expected);
        assert_eq!(ts, 1_112_919_193);
    }

    #[test]
    fn ar06_date_parser_rejects_invalid_basic_offset() {
        for invalid in [
            "2005-04-07T22:13:13-2500",
            "2005-04-07T22:13:13+2400",
            "2005-04-07T22:13:13+0060",
            "2005-04-07 22:13:13 -2500",
        ] {
            assert!(
                parse_date(invalid).is_err(),
                "invalid basic offset '{invalid}' must be rejected"
            );
        }
    }

    #[test]
    fn ar06_date_parser_extended_offset_regression() {
        assert_eq!(
            parse_date("2005-04-07T22:13:13-02:00").unwrap(),
            1_112_919_193
        );
        assert_eq!(
            parse_date("2005-04-07T22:13:13+05:30").unwrap(),
            1_112_892_193
        );
        assert_eq!(parse_date("2005-04-07T22:13:13Z").unwrap(), 1_112_911_993);
        assert_eq!(
            parse_date("2005-04-07 22:13:13 -0200").unwrap(),
            1_112_919_193
        );
        assert_eq!(
            parse_date("2005-04-07 22:13:13 +0530").unwrap(),
            1_112_892_193
        );
    }

    #[test]
    fn parse_relative_date_rejects_out_of_range_values_without_panicking() {
        for overflow in [
            "9223372036854775807 weeks ago",
            "-9223372036854775808 weeks ago",
            "9223372036854775807 days ago",
            "9223372036854775807 hours ago",
            "9223372036854775807 minutes ago",
            "9223372036854775807 months ago",
            "9223372036854775807 years ago",
            "999999999999 days ago",
        ] {
            assert!(
                parse_date(overflow).is_err(),
                "out-of-range relative date '{overflow}' must return Err instead of panicking"
            );
        }
    }
}
