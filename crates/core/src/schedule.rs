//! Cron schedules for `run` mode (`BACKUP_SCHEDULE`), always in UTC.
//!
//! Five fields: minute (0-59), hour (0-23), day of month (1-31), month (1-12) and day
//! of week (0-7, 0 and 7 are Sunday). Each field is `*`, a number, a range `a-b`, a step
//! `*/n` or `a-b/n`, or a comma-separated list of those. As in classic cron, when both
//! day fields are restricted, a day matches if either does. The aliases `@hourly`,
//! `@daily` (`@midnight`), `@weekly`, `@monthly` and `@yearly` (`@annually`) are
//! accepted. Written here instead of taken from a crate because the cron crates depend
//! on chrono; this one is small, has no dependencies beyond jiff, and is fuzzed.

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};

/// A parsed schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    source: String,
    minutes: u64,
    hours: u32,
    days_of_month: u32,
    months: u16,
    days_of_week: u8,
    day_of_month_any: bool,
    day_of_week_any: bool,
}

/// How many steps `next_after` may take before giving up: comfortably more than the
/// eight years a February 29 schedule can need.
const MAX_STEPS: u32 = 200_000;

impl Schedule {
    /// Parses a schedule; also rejects one that never fires (`0 0 30 2 *`).
    pub fn parse(source: &str) -> Result<Self, String> {
        let source = source.trim();
        let expanded = match source {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            other if other.starts_with('@') => {
                return Err(format!("unknown schedule alias `{other}`"));
            }
            other => other,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let [minute, hour, day_of_month, month, weekday] = fields.as_slice() else {
            return Err(format!(
                "`{source}` must have five fields (minute hour day-of-month month day-of-week), e.g. `0 1 * * *`"
            ));
        };

        let mut days_of_week = field(weekday, 0, 7, "day of week")?;
        // 7 is Sunday as well as 0.
        if days_of_week & (1 << 7) != 0 {
            days_of_week |= 1;
        }

        let schedule = Self {
            source: source.to_owned(),
            minutes: field(minute, 0, 59, "minute")?,
            hours: narrow(field(hour, 0, 23, "hour")?),
            days_of_month: narrow(field(day_of_month, 1, 31, "day of month")?),
            months: narrow(field(month, 1, 12, "month")?),
            days_of_week: narrow(days_of_week & 0x7f),
            day_of_month_any: *day_of_month == "*",
            day_of_week_any: *weekday == "*",
        };
        if schedule.next_after(Timestamp::UNIX_EPOCH).is_none() {
            return Err(format!("`{source}` never fires"));
        }

        Ok(schedule)
    }

    /// The schedule as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// The first matching minute strictly after `after`.
    #[must_use]
    pub fn next_after(&self, after: Timestamp) -> Option<Timestamp> {
        let start = after.to_zoned_datetime(TimeZone::UTC).datetime();
        let mut at = start
            .with()
            .second(0)
            .subsec_nanosecond(0)
            .build()
            .ok()?
            .checked_add(1.minute())
            .ok()?;

        for _ in 0..MAX_STEPS {
            if !bit(u64::from(self.months), at.month()) {
                at = at
                    .date()
                    .first_of_month()
                    .checked_add(1.month())
                    .ok()?
                    .to_datetime(jiff::civil::Time::midnight());
            } else if !self.day_matches(at) {
                at = at
                    .date()
                    .tomorrow()
                    .ok()?
                    .to_datetime(jiff::civil::Time::midnight());
            } else if !bit(u64::from(self.hours), at.hour()) {
                at = at
                    .with()
                    .minute(0)
                    .build()
                    .ok()?
                    .checked_add(1.hour())
                    .ok()?;
            } else if !bit(self.minutes, at.minute()) {
                at = at.checked_add(1.minute()).ok()?;
            } else {
                return at
                    .to_zoned_datetime(TimeZone::UTC)
                    .ok()
                    .map(|zoned| zoned.timestamp());
            }
        }

        None
    }

    fn day_matches(&self, at: DateTime) -> bool {
        let day_of_month = bit(u64::from(self.days_of_month), at.day());
        let day_of_week = bit(
            u64::from(self.days_of_week),
            at.weekday().to_sunday_zero_offset(),
        );
        match (self.day_of_month_any, self.day_of_week_any) {
            (true, true) => true,
            (true, false) => day_of_week,
            (false, true) => day_of_month,
            (false, false) => day_of_month || day_of_week,
        }
    }
}

fn bit(set: u64, index: impl Into<i64>) -> bool {
    u32::try_from(index.into())
        .ok()
        .and_then(|index| 1_u64.checked_shl(index))
        .is_some_and(|mask| set & mask != 0)
}

fn narrow<T: TryFrom<u64> + Default>(value: u64) -> T {
    T::try_from(value).unwrap_or_default()
}

/// Parses one field into a bit set over `min..=max`.
fn field(spec: &str, min: u32, max: u32, name: &str) -> Result<u64, String> {
    let invalid = |why: &str| format!("{name} `{spec}` is invalid: {why}");
    let number = |text: &str| -> Result<u32, String> {
        let value: u32 = text
            .parse()
            .map_err(|_| invalid(&format!("`{text}` is not a number")))?;
        if value < min || value > max {
            return Err(invalid(&format!("{value} is outside {min}-{max}")));
        }
        Ok(value)
    };

    let mut set = 0_u64;
    for part in spec.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step
                    .parse()
                    .map_err(|_| invalid("the step is not a number"))?;
                if step == 0 {
                    return Err(invalid("the step must be at least 1"));
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (from, to) = match range {
            "*" => (min, max),
            range => match range.split_once('-') {
                Some((from, to)) => (number(from)?, number(to)?),
                None if step > 1 => (number(range)?, max),
                None => {
                    let value = number(range)?;
                    (value, value)
                }
            },
        };
        if from > to {
            return Err(invalid(&format!("the range {from}-{to} is reversed")));
        }

        let mut value = from;
        while value <= to {
            set |= 1_u64.checked_shl(value).unwrap_or(0);
            value = value.saturating_add(step);
            if value == u32::MAX {
                break;
            }
        }
    }

    Ok(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(schedule: &str, after: &str) -> String {
        Schedule::parse(schedule)
            .unwrap()
            .next_after(after.parse().unwrap())
            .unwrap()
            .to_string()
    }

    #[test]
    fn daily_at_one() {
        assert_eq!(
            next("0 1 * * *", "2026-12-18T00:30:00Z"),
            "2026-12-18T01:00:00Z"
        );
        assert_eq!(
            next("0 1 * * *", "2026-12-18T01:00:00Z"),
            "2026-12-19T01:00:00Z",
            "strictly after"
        );
        assert_eq!(
            next("0 1 * * *", "2026-12-31T05:00:00Z"),
            "2027-01-01T01:00:00Z"
        );
        assert_eq!(
            next("@daily", "2026-12-18T00:00:30Z"),
            "2026-12-19T00:00:00Z"
        );
    }

    #[test]
    fn steps_ranges_and_lists() {
        assert_eq!(
            next("*/15 * * * *", "2026-12-18T10:07:00Z"),
            "2026-12-18T10:15:00Z"
        );
        assert_eq!(
            next("30 9-17/4 * * *", "2026-12-18T10:00:00Z"),
            "2026-12-18T13:30:00Z"
        );
        assert_eq!(
            next("0 3,15 * * *", "2026-12-18T04:00:00Z"),
            "2026-12-18T15:00:00Z"
        );
        assert_eq!(
            next("5/20 * * * *", "2026-12-18T10:30:00Z"),
            "2026-12-18T10:45:00Z"
        );
    }

    #[test]
    fn days_of_week_and_month() {
        // 2026-12-18 is a Friday.
        assert_eq!(
            next("0 2 * * 1", "2026-12-18T00:00:00Z"),
            "2026-12-21T02:00:00Z"
        );
        assert_eq!(
            next("0 2 * * 7", "2026-12-18T00:00:00Z"),
            "2026-12-20T02:00:00Z",
            "7 is Sunday"
        );
        assert_eq!(
            next("0 0 1 * *", "2026-12-18T00:00:00Z"),
            "2027-01-01T00:00:00Z"
        );
        // Both restricted: the 1st of the month OR a Monday.
        assert_eq!(
            next("0 0 1 * 1", "2026-12-18T00:00:00Z"),
            "2026-12-21T00:00:00Z"
        );
        assert_eq!(
            next("0 0 29 2 *", "2026-12-18T00:00:00Z"),
            "2028-02-29T00:00:00Z"
        );
    }

    #[test]
    fn invalid_schedules() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-1 * * * *",
            "a * * * *",
            "@sometimes",
            "0 0 30 2 *",
            "0 0 31 4 *",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }
}
