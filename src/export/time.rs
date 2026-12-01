//! Timestamp parsing for exports.

use chrono::{DateTime, Duration, FixedOffset, Local, NaiveDateTime, TimeZone, Utc};

/// Earliest timestamp accepted (well before Telegram existed, but some
/// exports contain forwarded content from other services).
const MIN_YEAR: i32 = 2000;

/// Parse an HTML export date tooltip such as
/// `27.12.2018 10:28:30 UTC+01:00` (newer exports) or
/// `27.12.2018 10:28:30` (older exports, local time).
///
/// Returns the naive local time and the UTC offset if one was given.
pub(crate) fn parse_html_title(title: &str) -> Option<(NaiveDateTime, Option<FixedOffset>)> {
    let first_line = title.lines().next()?.trim();
    let date_part = first_line.get(..19)?;
    let rest = first_line.get(19..)?.trim();
    let naive = NaiveDateTime::parse_from_str(date_part, "%d.%m.%Y %H:%M:%S").ok()?;
    if rest.is_empty() {
        return Some((naive, None));
    }
    let offset_text = rest
        .strip_prefix("UTC")?
        .split_whitespace()
        .next()
        .unwrap_or("");
    let offset = parse_offset(offset_text)?;
    Some((naive, Some(offset)))
}

/// Parse `+01:00`, `-05:30`, `+0100`, `+1` or the empty string (UTC).
pub fn parse_offset(text: &str) -> Option<FixedOffset> {
    let text = text.trim();
    if text.is_empty() || text == "Z" {
        return FixedOffset::east_opt(0);
    }
    let (sign, rest) = match text.chars().next()? {
        '+' => (1, text.get(1..)?),
        '-' => (-1, text.get(1..)?),
        _ => return None,
    };
    let (hours, minutes) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 4 {
        (rest.get(..2)?, rest.get(2..)?)
    } else {
        (rest, "0")
    };
    if !hours.chars().all(|c| c.is_ascii_digit()) || !minutes.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = hours.parse().ok()?;
    let minutes: i32 = minutes.parse().ok()?;
    if hours > 14 || minutes > 59 {
        return None;
    }
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// Convert a naive local time to UTC using the given offset, or the
/// machine's local time zone when the export did not record one.
pub(crate) fn to_utc(naive: NaiveDateTime, offset: Option<FixedOffset>) -> Option<DateTime<Utc>> {
    let utc = match offset {
        Some(offset) => offset
            .from_local_datetime(&naive)
            .single()?
            .with_timezone(&Utc),
        None => Local
            .from_local_datetime(&naive)
            .earliest()
            // A time inside a daylight-saving "spring forward" gap does not
            // exist locally; such a clock reading was an hour off, so shift it
            // rather than dropping the message.
            .or_else(|| {
                Local
                    .from_local_datetime(&naive.checked_add_signed(Duration::hours(1))?)
                    .earliest()
            })?
            .with_timezone(&Utc),
    };
    plausible(utc).then_some(utc)
}

/// Convert Unix seconds to UTC, rejecting implausible values.
pub(crate) fn from_unix(seconds: i64) -> Option<DateTime<Utc>> {
    let utc = DateTime::<Utc>::from_timestamp(seconds, 0)?;
    plausible(utc).then_some(utc)
}

/// Reject timestamps before 2000 or more than two days in the future.
fn plausible(ts: DateTime<Utc>) -> bool {
    let min = Utc.with_ymd_and_hms(MIN_YEAR, 1, 1, 0, 0, 0).single();
    let max = Utc::now() + Duration::days(2);
    min.is_some_and(|min| ts >= min) && ts <= max
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_titles() {
        let (naive, offset) = parse_html_title("27.12.2018 10:28:30 UTC+01:00").unwrap();
        assert_eq!(naive.to_string(), "2018-12-27 10:28:30");
        assert_eq!(offset, FixedOffset::east_opt(3600));
        let utc = to_utc(naive, offset).unwrap();
        assert_eq!(utc.to_rfc3339(), "2018-12-27T09:28:30+00:00");

        let (_, offset) = parse_html_title("01.07.2020 23:59:59 UTC-05:30").unwrap();
        assert_eq!(offset, FixedOffset::west_opt(5 * 3600 + 1800));

        let (_, offset) = parse_html_title("27.12.2018 10:28:30").unwrap();
        assert_eq!(offset, None);

        let (_, offset) =
            parse_html_title("27.12.2018 10:28:30 UTC+01:00\nEdited 28.12.2018").unwrap();
        assert_eq!(offset, FixedOffset::east_opt(3600));

        assert!(parse_html_title("garbage").is_none());
        assert!(parse_html_title("32.13.2018 10:28:30").is_none());
        assert!(parse_html_title("27.12.2018 10:28:30 UTC+99:00").is_none());
        assert!(parse_html_title("27.12.2018 10:28:30 GMT").is_none());
        assert!(parse_html_title("").is_none());
        assert!(parse_html_title("27.12.2018 10:28:3é").is_none());
    }

    #[test]
    fn offsets() {
        assert_eq!(parse_offset(""), FixedOffset::east_opt(0));
        assert_eq!(parse_offset("+0100"), FixedOffset::east_opt(3600));
        assert_eq!(parse_offset("+5"), FixedOffset::east_opt(5 * 3600));
        assert_eq!(
            parse_offset("-03:30"),
            FixedOffset::west_opt(3 * 3600 + 1800)
        );
        assert!(parse_offset("01:00").is_none());
        assert!(parse_offset("+1x").is_none());
        assert!(parse_offset("+15:00").is_none());
    }

    #[test]
    fn plausibility() {
        assert!(from_unix(1_545_902_910).is_some());
        assert!(from_unix(0).is_none());
        assert!(from_unix(i64::MAX).is_none());
        assert!(from_unix(-5).is_none());
        let far_future = (Utc::now() + Duration::days(30)).timestamp();
        assert!(from_unix(far_future).is_none());
    }
}
