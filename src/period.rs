//! Calendar math: billing intervals, usage reset windows and whole-day counts.
//!
//! Every instant is a UTC [`Timestamp`]. Calendar boundaries (midnight, the first of the month,
//! "one month later") are computed in code, in the configured timezone, never with SQL `NOW()`.

use laravel::time::{Timestamp, ToSpan as _, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::error::SubscriptionError;
use crate::model::{IntervalUnit, ResetPeriod};

/// A billing interval: `count` × `unit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interval {
    /// The unit.
    pub unit: IntervalUnit,
    /// How many units.
    pub count: u32,
}

impl Interval {
    /// `count` × `unit` (a count of 0 is treated as 1).
    #[must_use]
    pub fn new(unit: IntervalUnit, count: u32) -> Self {
        Self {
            unit,
            count: count.max(1),
        }
    }

    /// Whether the interval never ends.
    #[must_use]
    pub fn is_lifetime(self) -> bool {
        self.unit == IntervalUnit::Lifetime
    }

    /// The end of `times` intervals starting at `start`, in `timezone`; `None` for lifetime.
    ///
    /// # Errors
    ///
    /// Fails for an unknown timezone or a date out of range.
    pub fn add_to(
        self,
        start: Timestamp,
        times: u32,
        timezone: &str,
    ) -> Result<Option<Timestamp>, SubscriptionError> {
        let n = i64::from(self.count) * i64::from(times.max(1));
        let zoned = zoned(start, timezone)?;
        let end = match self.unit {
            IntervalUnit::Lifetime => return Ok(None),
            IntervalUnit::Day => zoned.checked_add(n.days()),
            IntervalUnit::Week => zoned.checked_add(n.weeks()),
            IntervalUnit::Month => zoned.checked_add(n.months()),
            IntervalUnit::Year => zoned.checked_add(n.years()),
        }
        .map_err(|error| SubscriptionError::Invalid(format!("date out of range: {error}")))?;
        Ok(Some(end.timestamp()))
    }
}

/// `timestamp` in `timezone`.
///
/// # Errors
///
/// Fails for an unknown timezone.
pub fn zoned(timestamp: Timestamp, timezone: &str) -> Result<ZonedDateTime, SubscriptionError> {
    timestamp
        .in_tz(timezone)
        .map_err(|error| SubscriptionError::Config(format!("timezone `{timezone}`: {error}")))
}

/// `days` whole days after `start`.
///
/// # Errors
///
/// Fails when the result is out of range.
pub fn add_days(start: Timestamp, days: u32) -> Result<Timestamp, SubscriptionError> {
    start
        .checked_add(i64::from(days).hours() * 24)
        .map_err(|error| SubscriptionError::Invalid(format!("date out of range: {error}")))
}

/// `seconds` after `start`.
///
/// # Errors
///
/// Fails when the result is out of range.
pub fn add_seconds(start: Timestamp, seconds: i64) -> Result<Timestamp, SubscriptionError> {
    Timestamp::from_second(start.as_second().saturating_add(seconds))
        .map_err(|error| SubscriptionError::Invalid(format!("date out of range: {error}")))
}

/// Whole days from `now` until `until`, rounded up, and 0 once `until` has passed. A deadline
/// later today counts as 1 day, so an open countdown never reads 0.
#[must_use]
pub fn days_until(now: Timestamp, until: Timestamp) -> i64 {
    let seconds = until.as_second() - now.as_second();
    if seconds <= 0 {
        0
    } else {
        (seconds + 86_399) / 86_400
    }
}

/// Whole days elapsed from `since` to `now`, rounded down, never negative.
#[must_use]
pub fn days_since(since: Timestamp, now: Timestamp) -> i64 {
    ((now.as_second() - since.as_second()) / 86_400).max(0)
}

/// The usage window a moment falls in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// The stored key of the window (`d:2026-12-17`, `m:2026-12`, `c:1765000000`, `never`).
    pub key: String,
    /// When it started; `None` for `never`.
    pub start: Option<Timestamp>,
    /// When it ends (usage resets); `None` for `never`.
    pub end: Option<Timestamp>,
}

/// The usage window of `reset` containing `now`.
///
/// `billing_cycle` uses `cycle` (the subscription's period start and end); without one, or for a
/// period that never ends, it falls back to calendar months.
///
/// # Errors
///
/// Fails for an unknown timezone.
pub fn window(
    reset: ResetPeriod,
    now: Timestamp,
    timezone: &str,
    cycle: Option<(Timestamp, Option<Timestamp>)>,
) -> Result<Window, SubscriptionError> {
    let local = zoned(now, timezone)?;
    let out_of_range =
        |error: laravel::time::Error| SubscriptionError::Invalid(format!("date: {error}"));
    let window = match reset {
        ResetPeriod::Never => Window {
            key: "never".into(),
            start: None,
            end: None,
        },
        ResetPeriod::Daily => {
            let start = local.start_of_day().map_err(out_of_range)?;
            let end = start.checked_add(1.day()).map_err(out_of_range)?;
            Window {
                key: format!("d:{}", start.date()),
                start: Some(start.timestamp()),
                end: Some(end.timestamp()),
            }
        }
        ResetPeriod::Weekly => {
            let offset = i64::from(local.weekday().to_monday_zero_offset());
            let start = local
                .start_of_day()
                .and_then(|day| day.checked_sub(offset.days()))
                .map_err(out_of_range)?;
            let end = start.checked_add(1.week()).map_err(out_of_range)?;
            Window {
                key: format!("w:{}", start.date()),
                start: Some(start.timestamp()),
                end: Some(end.timestamp()),
            }
        }
        ResetPeriod::Monthly => month_window(&local)?,
        ResetPeriod::Yearly => {
            let start = local
                .first_of_year()
                .and_then(|day| day.start_of_day())
                .map_err(out_of_range)?;
            let end = start.checked_add(1.year()).map_err(out_of_range)?;
            Window {
                key: format!("y:{}", start.year()),
                start: Some(start.timestamp()),
                end: Some(end.timestamp()),
            }
        }
        ResetPeriod::BillingCycle => match cycle {
            Some((start, Some(end))) if start < end && now < end => Window {
                key: format!("c:{}", start.as_second()),
                start: Some(start),
                end: Some(end),
            },
            _ => month_window(&local)?,
        },
    };
    Ok(window)
}

fn month_window(local: &ZonedDateTime) -> Result<Window, SubscriptionError> {
    let out_of_range =
        |error: laravel::time::Error| SubscriptionError::Invalid(format!("date: {error}"));
    let start = local
        .first_of_month()
        .and_then(|day| day.start_of_day())
        .map_err(out_of_range)?;
    let end = start.checked_add(1.month()).map_err(out_of_range)?;
    Ok(Window {
        key: format!("m:{:04}-{:02}", start.year(), start.month()),
        start: Some(start.timestamp()),
        end: Some(end.timestamp()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn intervals_follow_the_calendar() {
        let start = at("2026-01-31T10:00:00Z");
        let month = Interval::new(IntervalUnit::Month, 1);
        assert_eq!(
            month.add_to(start, 1, "UTC").unwrap(),
            Some(at("2026-02-28T10:00:00Z"))
        );
        assert_eq!(
            Interval::new(IntervalUnit::Year, 1)
                .add_to(start, 2, "UTC")
                .unwrap(),
            Some(at("2028-01-31T10:00:00Z"))
        );
        assert_eq!(
            Interval::new(IntervalUnit::Day, 30)
                .add_to(start, 1, "UTC")
                .unwrap(),
            Some(at("2026-03-02T10:00:00Z"))
        );
        assert_eq!(
            Interval::new(IntervalUnit::Week, 2)
                .add_to(start, 1, "UTC")
                .unwrap(),
            Some(at("2026-02-14T10:00:00Z"))
        );
        assert_eq!(
            Interval::new(IntervalUnit::Lifetime, 1)
                .add_to(start, 1, "UTC")
                .unwrap(),
            None
        );
        assert!(month.add_to(start, 1, "Not/AZone").is_err());
    }

    #[test]
    fn whole_day_counts() {
        let now = at("2026-03-01T12:00:00Z");
        assert_eq!(days_until(now, at("2026-03-01T13:00:00Z")), 1);
        assert_eq!(days_until(now, at("2026-03-02T12:00:00Z")), 1);
        assert_eq!(days_until(now, at("2026-03-02T12:00:01Z")), 2);
        assert_eq!(days_until(now, now), 0);
        assert_eq!(days_until(now, at("2026-02-01T00:00:00Z")), 0);
        assert_eq!(days_since(at("2026-02-27T13:00:00Z"), now), 1);
        assert_eq!(days_since(now, at("2026-02-01T00:00:00Z")), 0);
        assert_eq!(add_days(now, 2).unwrap(), at("2026-03-03T12:00:00Z"));
    }

    #[test]
    fn reset_windows_use_the_local_calendar() {
        // 23:30 UTC on Dec 31 is already Jan 1 in Cairo (UTC+2).
        let now = at("2026-12-31T23:30:00Z");
        let utc = window(ResetPeriod::Daily, now, "UTC", None).unwrap();
        assert_eq!(utc.key, "d:2026-12-31");
        let cairo = window(ResetPeriod::Daily, now, "Africa/Cairo", None).unwrap();
        assert_eq!(cairo.key, "d:2027-01-01");
        assert_eq!(cairo.start, Some(at("2026-12-31T22:00:00Z")));
        assert_eq!(cairo.end, Some(at("2027-01-01T22:00:00Z")));

        let month = window(ResetPeriod::Monthly, now, "UTC", None).unwrap();
        assert_eq!(month.key, "m:2026-12");
        assert_eq!(month.end, Some(at("2027-01-01T00:00:00Z")));
        let year = window(ResetPeriod::Yearly, now, "Africa/Cairo", None).unwrap();
        assert_eq!(year.key, "y:2027");

        // 2026-12-31 is a Thursday; the week started on Monday the 28th.
        let week = window(ResetPeriod::Weekly, now, "UTC", None).unwrap();
        assert_eq!(week.key, "w:2026-12-28");
        assert_eq!(week.end, Some(at("2027-01-04T00:00:00Z")));

        let never = window(ResetPeriod::Never, now, "UTC", None).unwrap();
        assert_eq!(never.key, "never");
        assert_eq!(never.end, None);
    }

    #[test]
    fn billing_cycle_windows() {
        let start = at("2026-12-15T08:00:00Z");
        let end = at("2027-01-15T08:00:00Z");
        let now = at("2026-12-31T23:30:00Z");
        let cycle = window(
            ResetPeriod::BillingCycle,
            now,
            "UTC",
            Some((start, Some(end))),
        )
        .unwrap();
        assert_eq!(cycle.key, format!("c:{}", start.as_second()));
        assert_eq!(cycle.end, Some(end));
        // Lifetime or missing periods fall back to calendar months.
        let fallback = window(ResetPeriod::BillingCycle, now, "UTC", Some((start, None))).unwrap();
        assert_eq!(fallback.key, "m:2026-12");
        let none = window(ResetPeriod::BillingCycle, now, "UTC", None).unwrap();
        assert_eq!(none.key, "m:2026-12");
    }
}
