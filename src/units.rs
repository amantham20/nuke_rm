//! Parsing and formatting of human-readable sizes and durations.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

/// Which side of the threshold a `--size` filter selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeFilter {
    LargerThan(u64),
    SmallerThan(u64),
}

const KB: u64 = 1 << 10;
const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;
const TB: u64 = 1 << 40;

const SECOND: u64 = 1_000_000_000;
const MINUTE: u64 = 60 * SECOND;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// `1536` -> `1.50 KB`. Binary multiples, two decimals, plain `N B` under 1 KB.
pub fn format_size(bytes: u64) -> String {
    for (unit, name) in [(TB, "TB"), (GB, "GB"), (MB, "MB"), (KB, "KB")] {
        if bytes >= unit {
            return format!("{:.2} {name}", bytes as f64 / unit as f64);
        }
    }
    format!("{bytes} B")
}

/// `100`, `1K`, `1.5MB`, `2 gb` -> bytes (binary multiples, case-insensitive).
pub fn parse_size(s: &str) -> Result<u64> {
    let text = s.trim();
    ensure!(!text.is_empty(), "empty size");
    let help = || {
        format!(
            "invalid size \"{text}\": expected a number with an optional unit (B, K, M, G, T), such as 100M or 1.5GB"
        )
    };

    let (number, unit) = split_number(text).with_context(help)?;
    let multiplier = match unit.trim_start().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" => KB,
        "M" | "MB" => MB,
        "G" | "GB" => GB,
        "T" | "TB" => TB,
        _ => bail!(help()),
    };
    scale(number, multiplier)
        .and_then(|n| u64::try_from(n).ok())
        .with_context(|| format!("size \"{text}\" is too large"))
}

/// `+100M` (larger), `-1G` (smaller); no sign means larger.
pub fn parse_size_filter(s: &str) -> Result<SizeFilter> {
    let text = s.trim();
    match text.strip_prefix('-') {
        Some(size) => parse_size(size).map(SizeFilter::SmallerThan),
        None => parse_size(text.strip_prefix('+').unwrap_or(text)).map(SizeFilter::LargerThan),
    }
}

/// `30d`, `1.5h`, `2 weeks`, and compound forms such as `1h30m`.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let text = s.trim();
    ensure!(!text.is_empty(), "empty duration");
    ensure!(
        !text.starts_with('-'),
        "duration \"{text}\" must not be negative"
    );
    if text == "0" {
        return Ok(Duration::ZERO);
    }
    let help = || {
        format!(
            "invalid duration \"{text}\": expected a number and a unit (s, m, h, d, w, mo, y), such as 30d, 1.5h or 1h30m"
        )
    };
    let too_long = || format!("duration \"{text}\" is too long");

    let mut total: u128 = 0;
    let mut rest = text;
    while !rest.is_empty() {
        let (number, after) = split_number(rest).with_context(help)?;
        let after = after.trim_start();
        let end = after
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(after.len());
        let (unit, after) = after.split_at(end);
        // Taking a month for a minute would delete far too much.
        ensure!(
            unit != "M",
            "ambiguous unit \"M\" in duration \"{text}\": use \"m\" for minutes or \"mo\" for months"
        );
        let nanos = match unit.to_ascii_lowercase().as_str() {
            "s" | "sec" | "second" | "seconds" => SECOND,
            "m" | "min" | "minute" | "minutes" => MINUTE,
            "h" | "hr" | "hour" | "hours" => HOUR,
            "d" | "day" | "days" => DAY,
            "w" | "week" | "weeks" => 7 * DAY,
            "mo" | "month" | "months" => 30 * DAY,
            "y" | "year" | "years" => 365 * DAY,
            _ => bail!(help()),
        };
        total = scale(number, nanos)
            .and_then(|n| total.checked_add(n))
            .with_context(too_long)?;
        rest = after.trim_start();
    }

    let second = u128::from(SECOND);
    let seconds = u64::try_from(total / second).ok().with_context(too_long)?;
    Ok(Duration::new(seconds, (total % second) as u32))
}

/// A decimal number as its whole part and its fraction (`0.5`, or 0).
type Number = (Option<u64>, f64);

/// Splits `1.5KB` into the number and `KB`. Keeping the whole part an integer
/// avoids the rounding of large values that a plain `f64` would bring.
fn split_number(s: &str) -> Option<(Number, &str)> {
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();

    let (whole, mut rest) = s.split_at(digits(s));
    if whole.is_empty() {
        return None;
    }
    let mut fraction = 0.0;
    if let Some(after) = rest.strip_prefix('.') {
        let len = digits(after);
        if len == 0 {
            return None;
        }
        fraction = format!("0.{}", &after[..len]).parse().ok()?;
        rest = &after[len..];
    }
    // Only overflow can fail here; `scale` reports it.
    Some(((whole.parse().ok(), fraction), rest))
}

/// `number * multiplier`, rounded down; `None` if the number was too large.
fn scale((whole, fraction): Number, multiplier: u64) -> Option<u128> {
    Some(u128::from(whole?) * u128::from(multiplier) + (fraction * multiplier as f64) as u128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes() {
        for (bytes, expected) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.00 KB"),
            (1536, "1.50 KB"),
            (MB, "1.00 MB"),
            (5 * GB / 2, "2.50 GB"),
            (TB, "1.00 TB"),
            (2048 * TB, "2048.00 TB"),
        ] {
            assert_eq!(format_size(bytes), expected);
        }
    }

    #[test]
    fn parses_sizes() {
        for (input, expected) in [
            ("0", 0),
            ("100", 100),
            ("100B", 100),
            ("1K", KB),
            ("1KB", KB),
            ("1M", MB),
            ("1MB", MB),
            ("1G", GB),
            ("1GB", GB),
            ("1T", TB),
            ("1TB", TB),
            ("1.5K", 1536),
            ("1.5mb", 3 * MB / 2),
            (" 2 gb ", 2 * GB),
            ("18446744073709551615", u64::MAX),
            ("9007199254740993", 9_007_199_254_740_993),
        ] {
            assert_eq!(parse_size(input).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn rejects_bad_sizes() {
        for input in [
            "", "  ", "invalid", "1X", "K", "1.K", ".5K", "1.2.3", "-5", "+5", "1KK", "1e3", "inf",
            "NaN", "1,5M", "١K",
        ] {
            assert!(parse_size(input).is_err(), "{input}");
        }
        for input in ["18446744073709551616", "16777216T", "99999999999999999999K"] {
            let error = parse_size(input).unwrap_err().to_string();
            assert!(error.contains("too large"), "{error}");
        }
        assert!(parse_size("1X").unwrap_err().to_string().contains("\"1X\""));
    }

    #[test]
    fn parses_size_filters() {
        use SizeFilter::{LargerThan, SmallerThan};
        for (input, expected) in [
            ("+100M", LargerThan(100 * MB)),
            ("100M", LargerThan(100 * MB)),
            ("-1G", SmallerThan(GB)),
            (" - 1G", SmallerThan(GB)),
            ("+0", LargerThan(0)),
            ("-0", SmallerThan(0)),
        ] {
            assert_eq!(parse_size_filter(input).unwrap(), expected, "{input}");
        }
        for input in ["", "+", "-", "+-1", "--1", "-x"] {
            assert!(parse_size_filter(input).is_err(), "{input}");
        }
    }

    #[test]
    fn parses_durations() {
        const H: u64 = 3600;
        const D: u64 = 24 * H;
        for (input, seconds) in [
            ("0", 0),
            ("0d", 0),
            ("1s", 1),
            ("2sec", 2),
            ("1 second", 1),
            ("3seconds", 3),
            ("1m", 60),
            ("1min", 60),
            ("1minute", 60),
            ("5 minutes", 300),
            ("1h", H),
            ("1hr", H),
            ("1hour", H),
            ("2hours", 2 * H),
            ("1d", D),
            ("1day", D),
            ("30 days", 30 * D),
            ("1w", 7 * D),
            ("1week", 7 * D),
            ("2 weeks", 14 * D),
            ("1mo", 30 * D),
            ("1month", 30 * D),
            ("6MO", 180 * D),
            ("6months", 180 * D),
            ("1y", 365 * D),
            ("1year", 365 * D),
            ("2years", 730 * D),
            ("2.5h", 2 * H + 1800),
            ("1h30m", H + 1800),
            ("1H 30Min", H + 1800),
            ("1mo1m", 30 * D + 60),
        ] {
            let expected = Duration::from_secs(seconds);
            assert_eq!(parse_duration(input).unwrap(), expected, "{input}");
        }
        assert_eq!(parse_duration("0.5s").unwrap(), Duration::from_millis(500));
    }

    #[test]
    fn rejects_bad_durations() {
        for input in [
            "", "invalid", "10", "1h30", "d", "-1d", "1h-5m", "1.d", ".5h", "1x", "inf", "nan",
            "1d,",
        ] {
            assert!(parse_duration(input).is_err(), "{input}");
        }
        for input in ["99999999999999999999s", "18446744073709551615y"] {
            let error = parse_duration(input).unwrap_err().to_string();
            assert!(error.contains("too long"), "{error}");
        }
        let error = parse_duration("6M").unwrap_err().to_string();
        assert!(error.contains("\"mo\" for months"), "{error}");
    }
}
