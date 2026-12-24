//! UTC time helpers.
//!
//! Mirrors `src/dbs/core/timeutil.py` in baileyrd/Daily-Backup-System
//! (pinned `@6cc6491`). All timestamps in the database are TEXT ISO-8601
//! in UTC with a trailing `Z`, so lexicographic string comparison of
//! timestamps is also chronological. `jiff::Timestamp` is already
//! always UTC and always timezone-aware in the type system, so this module
//! is smaller than the reference — it doesn't need the reference's
//! naive-vs-aware branch on the *output* side, only on parsing untrusted
//! input text.

use jiff::{
    civil::{Date, DateTime},
    tz::TimeZone,
    SignedDuration, Timestamp,
};

/// Formats `ts` as canonical ISO-8601 UTC with a `Z` suffix (fractional
/// seconds only when non-zero, as 3, 6 or 9 digits; matching Python's
/// `datetime.isoformat()` for the whole-second case).
pub fn iso_z(ts: Timestamp) -> String {
    let base = ts.strftime("%Y-%m-%dT%H:%M:%S");
    // The calendar nanosecond is non-negative; `Timestamp::subsec_nanosecond`
    // is signed (negative before the epoch) and would not match `strftime`.
    let ns = ts.to_zoned_datetime(TimeZone::UTC).subsec_nanosecond();
    match ns {
        0 => format!("{base}Z"),
        n if n % 1_000_000 == 0 => format!("{base}.{:03}Z", n / 1_000_000),
        n if n % 1_000 == 0 => format!("{base}.{:06}Z", n / 1_000),
        n => format!("{base}.{n:09}Z"),
    }
}

/// `ts` minus `secs` seconds, saturating at the representable range
/// instead of panicking (used for incremental-overlap windows).
pub fn minus_secs(ts: Timestamp, secs: i64) -> Timestamp {
    ts.saturating_sub(SignedDuration::from_secs(secs))
        .unwrap_or(ts)
}

/// Midnight UTC at the start of a `YYYY-MM-DD` date.
pub fn parse_ymd(text: &str) -> Result<Timestamp, jiff::Error> {
    let at = Date::strptime("%Y-%m-%d", text)?.at(0, 0, 0, 0);
    Ok(at.to_zoned_datetime(TimeZone::UTC)?.timestamp())
}

/// Milliseconds from `from` to `to`, floored at zero (and saturating at
/// `i64::MAX`).
pub fn elapsed_ms(from: Timestamp, to: Timestamp) -> i64 {
    i64::try_from(to.duration_since(from).as_millis().max(0)).unwrap_or(i64::MAX)
}

/// Parses a compact age such as `90s`, `45m`, `36h` or `2d` (positive,
/// integer, one unit suffix required).
pub fn parse_age(text: &str) -> Option<SignedDuration> {
    let text = text.trim();
    let unit = text.chars().last()?;
    let n: i64 = text[..text.len() - unit.len_utf8()]
        .parse()
        .ok()
        .filter(|n| *n > 0)?;
    let secs = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return None,
    };
    n.checked_mul(secs).map(SignedDuration::from_secs)
}

/// Parses an ISO-8601 timestamp (`Z`, an explicit offset, or no offset at
/// all) into an aware UTC timestamp. A `None` value, an empty/
/// whitespace-only string, or unparseable text all return `None`. A
/// naive (no-offset) string is treated as already being UTC, matching the
/// reference's behavior for a timezone-less input.
pub fn parse_iso(value: Option<&str>) -> Option<Timestamp> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(ts) = text.parse::<Timestamp>() {
        return Some(ts);
    }
    // No offset/Z present in the input — treat as naive UTC.
    let naive: DateTime = text.parse().ok()?;
    naive
        .to_zoned_datetime(TimeZone::UTC)
        .ok()
        .map(|z| z.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_age_accepts_units_and_rejects_junk() {
        assert_eq!(parse_age("36h"), Some(SignedDuration::from_hours(36)));
        assert_eq!(parse_age(" 2d "), Some(SignedDuration::from_hours(48)));
        assert_eq!(parse_age("90s"), Some(SignedDuration::from_secs(90)));
        for bad in [
            "",
            "h",
            "36",
            "0h",
            "-1h",
            "1.5h",
            "3w",
            "9223372036854775807d",
        ] {
            assert_eq!(parse_age(bad), None, "{bad}");
        }
    }
    use jiff::civil::date;
    fn ts(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
        date(y, mo, d)
            .at(h, mi, s, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn iso_z_formats_with_z_suffix_no_fractional_when_zero() {
        let dt = ts(2024, 1, 1, 0, 0, 0);
        assert_eq!(iso_z(dt), "2024-01-01T00:00:00Z");
    }

    #[test]
    fn iso_z_fraction_width_matches_chrono_auto_si() {
        let at = |ns: i32| Timestamp::new(1_704_067_200, ns).unwrap();
        assert_eq!(iso_z(at(500_000_000)), "2024-01-01T00:00:00.500Z");
        assert_eq!(iso_z(at(1_000)), "2024-01-01T00:00:00.000001Z");
        assert_eq!(iso_z(at(1)), "2024-01-01T00:00:00.000000001Z");
    }

    #[test]
    fn iso_z_formats_pre_epoch_fractions_and_round_trips() {
        let before = Timestamp::new(-1, 500_000_000).unwrap();
        assert_eq!(iso_z(before), "1969-12-31T23:59:59.500Z");
        let half_before = Timestamp::new(0, -500_000_000).unwrap();
        assert_eq!(iso_z(half_before), "1969-12-31T23:59:59.500Z");
        assert_eq!(parse_iso(Some(&iso_z(before))), Some(before));
    }

    #[test]
    fn parse_iso_accepts_naive_fractional_input() {
        let parsed = parse_iso(Some("2024-01-01T00:00:00.5")).unwrap();
        assert_eq!(parsed, Timestamp::new(1_704_067_200, 500_000_000).unwrap());
    }

    #[test]
    fn parse_ymd_is_midnight_utc() {
        assert_eq!(parse_ymd("2024-01-01").unwrap(), ts(2024, 1, 1, 0, 0, 0));
        assert!(parse_ymd("2024-13-01").is_err());
    }

    #[test]
    fn minus_secs_saturates_instead_of_panicking() {
        assert_eq!(
            minus_secs(ts(2024, 1, 1, 0, 0, 5), 5),
            ts(2024, 1, 1, 0, 0, 0)
        );
        assert_eq!(minus_secs(Timestamp::MIN, i64::MAX), Timestamp::MIN);
    }

    #[test]
    fn parse_iso_none_and_empty_return_none() {
        assert!(parse_iso(None).is_none());
        assert!(parse_iso(Some("")).is_none());
        assert!(parse_iso(Some("   ")).is_none());
    }

    #[test]
    fn parse_iso_handles_z_suffix() {
        let parsed = parse_iso(Some("2024-01-01T00:00:00Z")).unwrap();
        assert_eq!(parsed, ts(2024, 1, 1, 0, 0, 0));
    }

    #[test]
    fn parse_iso_converts_explicit_offset_to_utc() {
        let parsed = parse_iso(Some("2024-01-01T05:00:00+05:00")).unwrap();
        assert_eq!(parsed, ts(2024, 1, 1, 0, 0, 0));
    }

    #[test]
    fn parse_iso_treats_naive_input_as_utc() {
        let parsed = parse_iso(Some("2024-01-01T00:00:00")).unwrap();
        assert_eq!(parsed, ts(2024, 1, 1, 0, 0, 0));
    }

    #[test]
    fn parse_iso_rejects_garbage() {
        assert!(parse_iso(Some("not a timestamp")).is_none());
    }

    #[test]
    fn round_trips_through_iso_z_and_parse_iso() {
        let dt = ts(2026, 8, 12, 16, 30, 45);
        let text = iso_z(dt);
        assert_eq!(parse_iso(Some(&text)).unwrap(), dt);
    }
}
