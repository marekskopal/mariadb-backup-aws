//! Parsers for the scalar value formats used in configuration: durations (`30s`, `6h`),
//! byte sizes (`16MiB`), booleans and bounded integers.

use std::time::Duration;

/// Parses a duration written as a whole number followed by a unit: `s`, `m`, `h` or `d`.
///
/// A unit is required, so `30` is rejected instead of silently meaning seconds or
/// minutes. Zero is rejected: every duration in the configuration is a limit.
pub fn parse_duration(value: &str) -> Result<Duration, String> {
    const HINT: &str = "expected a whole number followed by s, m, h or d, e.g. 30s or 6h";

    let (number, unit) = split_number(value).ok_or(HINT)?;
    let multiplier: u64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err(HINT.to_owned()),
    };
    let seconds = number
        .checked_mul(multiplier)
        .ok_or_else(|| "duration is too large".to_owned())?;
    if seconds == 0 {
        return Err("duration must be greater than zero".to_owned());
    }

    Ok(Duration::from_secs(seconds))
}

/// Parses a byte size: a whole number with an optional IEC unit (`B`, `KiB`, `MiB`, `GiB`).
/// A bare number means bytes. Units are matched case-insensitively.
pub fn parse_size(value: &str) -> Result<u64, String> {
    const HINT: &str =
        "expected a whole number with an optional unit B, KiB, MiB or GiB, e.g. 16MiB";

    let (number, unit) = split_number(value).ok_or(HINT)?;
    let multiplier: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        _ => return Err(HINT.to_owned()),
    };

    number
        .checked_mul(multiplier)
        .ok_or_else(|| "size is too large".to_owned())
}

/// Parses `true` or `false`, case-insensitively. Nothing else is accepted, so a typo such
/// as `ture` is an error instead of quietly meaning `false`.
pub fn parse_bool(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err("expected true or false".to_owned()),
    }
}

/// Parses an integer and checks it lies within `min..=max`.
pub fn parse_bounded<T>(value: &str, min: T, max: T) -> Result<T, String>
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display + Copy,
{
    let parsed: T = value
        .trim()
        .parse()
        .map_err(|_| format!("expected a whole number from {min} to {max}"))?;
    if parsed < min || parsed > max {
        return Err(format!("must be from {min} to {max}, got {parsed}"));
    }

    Ok(parsed)
}

/// Splits `"16MiB"` into `(16, "MiB")`. Returns `None` when there is no leading number.
fn split_number(value: &str) -> Option<(u64, &str)> {
    let value = value.trim();
    let digits_end = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, unit) = value.split_at_checked(digits_end)?;
    if digits.is_empty() {
        return None;
    }

    Some((digits.parse().ok()?, unit.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("15m"), Ok(Duration::from_mins(15)));
        assert_eq!(parse_duration(" 6h "), Ok(Duration::from_hours(6)));
        assert_eq!(parse_duration("2d"), Ok(Duration::from_hours(48)));
        for bad in [
            "",
            "30",
            "s",
            "0s",
            "-5s",
            "1.5h",
            "5 minutes",
            "18446744073709551615d",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("16MiB"), Ok(16 << 20));
        assert_eq!(parse_size("16mib"), Ok(16 << 20));
        assert_eq!(parse_size("1GiB"), Ok(1 << 30));
        assert_eq!(parse_size("512KiB"), Ok(512 << 10));
        assert_eq!(parse_size("1024"), Ok(1024));
        assert_eq!(parse_size("7B"), Ok(7));
        for bad in [
            "",
            "MiB",
            "16MB",
            "16M",
            "1.5GiB",
            "-1",
            "99999999999999GiB",
        ] {
            assert!(parse_size(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn bools() {
        assert_eq!(parse_bool("TRUE"), Ok(true));
        assert_eq!(parse_bool("false"), Ok(false));
        for bad in ["", "1", "yes", "ture"] {
            assert!(parse_bool(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn bounded() {
        assert_eq!(parse_bounded::<u16>("3306", 1, u16::MAX), Ok(3306));
        assert!(parse_bounded::<u16>("0", 1, u16::MAX).is_err());
        assert!(parse_bounded::<u16>("65536", 1, u16::MAX).is_err());
        assert!(parse_bounded::<u8>("20", 1, 19).is_err());
    }
}
