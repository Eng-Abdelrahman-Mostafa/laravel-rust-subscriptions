//! The one function that says what state a subscription is in.
//!
//! [`derive`] reads a subscription's dates and the clock; it never trusts the stored status. A
//! subscription whose period ended is past due the moment the period ends, even if the scheduled
//! job hasn't run yet. The job only persists what `derive` says and dispatches the events.

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::model::{Status, Subscription, TrialEndBehavior};
use crate::period::{add_days, add_seconds, days_until};

/// A subscription's state at one moment, with the countdowns a UI shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Derived {
    /// The state.
    pub status: Status,
    /// Whether the subscription grants its plan's features.
    pub entitled: bool,
    /// Whether it is in a trial.
    pub on_trial: bool,
    /// When the trial ends.
    pub trial_ends_at: Option<Timestamp>,
    /// Whole days left in the trial (at least 1 while it runs).
    pub trial_days_remaining: Option<i64>,
    /// The current period's end (shifted by a finished pause); `None` never ends.
    pub period_end: Option<Timestamp>,
    /// Whole days left in the period.
    pub days_remaining: Option<i64>,
    /// Whether it is in the grace period after an unpaid period end.
    pub in_grace: bool,
    /// When grace ends.
    pub grace_ends_at: Option<Timestamp>,
    /// Whole days of grace left.
    pub grace_days_remaining: Option<i64>,
    /// Whether it is suspended (after grace, or by an operator).
    pub suspended: bool,
    /// When it expires if nothing changes; `None` when it never will by itself.
    pub expires_at: Option<Timestamp>,
    /// Whole days until it expires.
    pub days_until_expiry: Option<i64>,
    /// Whether it will end at the period end.
    pub cancel_at_period_end: bool,
    /// The next moment the derived state changes by itself.
    pub next_change_at: Option<Timestamp>,
}

/// The state of `subscription` at `now`.
#[must_use]
pub fn derive(subscription: &Subscription, now: Timestamp) -> Derived {
    let mut derived = Derived {
        status: Status::Active,
        entitled: false,
        on_trial: false,
        trial_ends_at: subscription.trial_ends_at,
        trial_days_remaining: None,
        period_end: effective_period_end(subscription, now),
        days_remaining: None,
        in_grace: false,
        grace_ends_at: None,
        grace_days_remaining: None,
        suspended: false,
        expires_at: None,
        days_until_expiry: None,
        cancel_at_period_end: subscription.cancel_at_period_end,
        next_change_at: None,
    };

    if subscription.ended_at.is_some_and(|ended| ended <= now) {
        derived.status = Status::Expired;
        derived.expires_at = subscription.ended_at;
        return finish(derived, now);
    }
    if subscription.suspended_at.is_some() {
        derived.status = Status::Suspended;
        derived.suspended = true;
        return finish(derived, now);
    }
    if subscription.paused_at.is_some() && subscription.resumes_at.is_none_or(|at| at > now) {
        derived.status = Status::Paused;
        derived.next_change_at = subscription.resumes_at;
        return finish(derived, now);
    }
    if let Some(trial_end) = subscription.trial_ends_at {
        if now < trial_end {
            derived.status = Status::Trialing;
            derived.on_trial = true;
            derived.trial_days_remaining = Some(days_until(now, trial_end));
            derived.period_end = Some(trial_end);
            derived.next_change_at = Some(trial_end);
            derived.expires_at = match subscription.trial_end_behavior {
                TrialEndBehavior::Expire => Some(trial_end),
                TrialEndBehavior::Grace => after_grace(subscription, trial_end),
            };
            return finish(derived, now);
        }
        derived.period_end = Some(trial_end);
        if subscription.trial_end_behavior == TrialEndBehavior::Expire {
            derived.status = Status::Expired;
            derived.expires_at = Some(trial_end);
            return finish(derived, now);
        }
        return past_end(subscription, derived, trial_end, now);
    }
    let Some(end) = derived.period_end else {
        // Lifetime: nothing ends it but a cancellation now.
        derived.status = Status::Active;
        return finish(derived, now);
    };
    if now < end {
        derived.status = if subscription.cancel_at_period_end {
            Status::Canceled
        } else {
            Status::Active
        };
        derived.next_change_at = Some(end);
        derived.expires_at = if subscription.cancel_at_period_end || !subscription.recurring {
            Some(end)
        } else {
            after_grace(subscription, end)
        };
        return finish(derived, now);
    }
    past_end(subscription, derived, end, now)
}

/// The state after the period (or an unpaid trial) ended at `end`.
fn past_end(
    subscription: &Subscription,
    mut derived: Derived,
    end: Timestamp,
    now: Timestamp,
) -> Derived {
    if subscription.cancel_at_period_end
        || !subscription.recurring && subscription.trial_ends_at.is_none()
    {
        derived.status = Status::Expired;
        derived.expires_at = Some(end);
        return finish(derived, now);
    }
    let grace_end = add_days(end, subscription.grace_days).unwrap_or(end);
    let suspension_end = add_days(grace_end, subscription.suspend_days).unwrap_or(grace_end);
    derived.grace_ends_at = Some(grace_end);
    derived.expires_at = Some(suspension_end);
    if now < grace_end {
        derived.status = Status::PastDue;
        derived.in_grace = true;
        derived.grace_days_remaining = Some(days_until(now, grace_end));
        derived.next_change_at = Some(grace_end);
    } else if now < suspension_end {
        derived.status = Status::Suspended;
        derived.suspended = true;
        derived.next_change_at = Some(suspension_end);
    } else {
        derived.status = Status::Expired;
    }
    finish(derived, now)
}

fn after_grace(subscription: &Subscription, end: Timestamp) -> Option<Timestamp> {
    let grace_end = add_days(end, subscription.grace_days).ok()?;
    add_days(grace_end, subscription.suspend_days).ok()
}

fn finish(mut derived: Derived, now: Timestamp) -> Derived {
    derived.entitled = derived.status.is_entitled();
    derived.days_remaining = derived.period_end.map(|end| days_until(now, end));
    derived.days_until_expiry = derived.expires_at.map(|at| days_until(now, at));
    derived
}

/// The period end, pushed back by a pause that has already finished but wasn't applied yet.
fn effective_period_end(subscription: &Subscription, now: Timestamp) -> Option<Timestamp> {
    let end = subscription.period_end?;
    match (subscription.paused_at, subscription.resumes_at) {
        (Some(paused), Some(resumes)) if resumes <= now && resumes > paused => {
            add_seconds(end, resumes.as_second() - paused.as_second()).ok()
        }
        _ => Some(end),
    }
}

/// The renewal period start for a payment at `now` (requirement R25).
///
/// - Early (before the period end) or late by less than one period: continue from the period end,
///   so the billing date stays fixed and late days aren't given back.
/// - Later than one full period, never paid, or no period end: start now.
#[must_use]
pub fn renewal_start(
    period_start: Timestamp,
    period_end: Option<Timestamp>,
    ever_paid: bool,
    now: Timestamp,
) -> Timestamp {
    let Some(end) = period_end else {
        return now;
    };
    if !ever_paid {
        return now.max(end);
    }
    if now <= end {
        return end;
    }
    let length = (end.as_second() - period_start.as_second()).max(0);
    if now.as_second() - end.as_second() > length {
        now
    } else {
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscriber::Subscriber;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn subscription() -> Subscription {
        Subscription {
            id: 1,
            subscriber: Subscriber::new("tenant", 1),
            slot: "default".into(),
            plan_id: 1,
            price_id: Some(1),
            quantity: 1,
            status: Status::Active,
            trial_ends_at: None,
            trial_end_behavior: TrialEndBehavior::Grace,
            started_at: at("2026-01-01T00:00:00Z"),
            period_start: at("2026-01-01T00:00:00Z"),
            period_end: Some(at("2026-02-01T00:00:00Z")),
            grace_days: 5,
            suspend_days: 30,
            recurring: true,
            cancel_at_period_end: false,
            canceled_at: None,
            ended_at: None,
            paused_at: None,
            resumes_at: None,
            suspended_at: None,
            scheduled_plan_id: None,
            scheduled_price_id: None,
            dunning_stage: 0,
            reminder_stage: 0,
            ever_paid: true,
            comped: false,
            auto_renew: true,
            lock_version: 0,
            metadata: serde_json::Value::Null,
        }
    }

    #[test]
    fn active_then_grace_then_suspended_then_expired() {
        let s = subscription();
        let active = derive(&s, at("2026-01-20T00:00:00Z"));
        assert_eq!(active.status, Status::Active);
        assert!(active.entitled);
        assert_eq!(active.days_remaining, Some(12));
        assert_eq!(active.next_change_at, s.period_end);

        // The stored status still says active; the derived state is past due (invariant I1).
        let grace = derive(&s, at("2026-02-01T00:00:00Z"));
        assert_eq!(grace.status, Status::PastDue);
        assert!(grace.entitled && grace.in_grace);
        assert_eq!(grace.grace_ends_at, Some(at("2026-02-06T00:00:00Z")));
        assert_eq!(grace.grace_days_remaining, Some(5));
        let last_hour = derive(&s, at("2026-02-05T23:00:00Z"));
        assert_eq!(last_hour.grace_days_remaining, Some(1));

        let suspended = derive(&s, at("2026-02-06T00:00:00Z"));
        assert_eq!(suspended.status, Status::Suspended);
        assert!(!suspended.entitled && suspended.suspended);
        assert_eq!(suspended.expires_at, Some(at("2026-03-08T00:00:00Z")));
        assert_eq!(suspended.days_until_expiry, Some(30));

        let expired = derive(&s, at("2026-03-08T00:00:00Z"));
        assert_eq!(expired.status, Status::Expired);
        assert!(!expired.entitled);
    }

    #[test]
    fn trials_and_their_end() {
        let mut s = subscription();
        s.trial_ends_at = Some(at("2026-01-15T00:00:00Z"));
        s.period_end = s.trial_ends_at;
        let trial = derive(&s, at("2026-01-10T12:00:00Z"));
        assert_eq!(trial.status, Status::Trialing);
        assert!(trial.on_trial && trial.entitled);
        assert_eq!(trial.trial_days_remaining, Some(5));

        // Unpaid trial, grace behavior: past due, then suspended.
        let after = derive(&s, at("2026-01-16T00:00:00Z"));
        assert_eq!(after.status, Status::PastDue);
        // Expire behavior: over at once.
        s.trial_end_behavior = TrialEndBehavior::Expire;
        let expired = derive(&s, at("2026-01-15T00:00:00Z"));
        assert_eq!(expired.status, Status::Expired);
        assert_eq!(
            derive(&s, at("2026-01-10T00:00:00Z")).expires_at,
            s.trial_ends_at
        );
    }

    #[test]
    fn cancellation_pause_suspension_and_lifetime() {
        let mut s = subscription();
        s.cancel_at_period_end = true;
        assert_eq!(
            derive(&s, at("2026-01-20T00:00:00Z")).status,
            Status::Canceled
        );
        assert!(derive(&s, at("2026-01-20T00:00:00Z")).entitled);
        // A canceled subscription has no grace.
        assert_eq!(
            derive(&s, at("2026-02-01T00:00:00Z")).status,
            Status::Expired
        );

        let mut s = subscription();
        s.ended_at = Some(at("2026-01-10T00:00:00Z"));
        assert_eq!(
            derive(&s, at("2026-01-10T00:00:00Z")).status,
            Status::Expired
        );

        let mut s = subscription();
        s.suspended_at = Some(at("2026-01-05T00:00:00Z"));
        let suspended = derive(&s, at("2026-01-06T00:00:00Z"));
        assert_eq!(suspended.status, Status::Suspended);
        assert!(!suspended.entitled);

        let mut s = subscription();
        s.paused_at = Some(at("2026-01-10T00:00:00Z"));
        s.resumes_at = Some(at("2026-01-20T00:00:00Z"));
        assert_eq!(
            derive(&s, at("2026-01-15T00:00:00Z")).status,
            Status::Paused
        );
        // After the pause the period end moves by the paused time, even before the job runs.
        let resumed = derive(&s, at("2026-02-05T00:00:00Z"));
        assert_eq!(resumed.status, Status::Active);
        assert_eq!(resumed.period_end, Some(at("2026-02-11T00:00:00Z")));

        let mut s = subscription();
        s.period_end = None;
        let lifetime = derive(&s, at("2099-01-01T00:00:00Z"));
        assert_eq!(lifetime.status, Status::Active);
        assert_eq!(lifetime.expires_at, None);
        assert_eq!(lifetime.days_remaining, None);
    }

    #[test]
    fn one_time_purchases_expire_without_grace() {
        let mut s = subscription();
        s.recurring = false;
        let during = derive(&s, at("2026-01-20T00:00:00Z"));
        assert_eq!(during.expires_at, s.period_end);
        assert_eq!(
            derive(&s, at("2026-02-01T00:00:00Z")).status,
            Status::Expired
        );
    }

    #[test]
    fn renewal_starts() {
        let start = at("2026-01-01T00:00:00Z");
        let end_at = at("2026-02-01T00:00:00Z");
        let end = Some(end_at);
        // Early: continue from the end.
        assert_eq!(
            renewal_start(start, end, true, at("2026-01-25T00:00:00Z")),
            end_at
        );
        // Late by less than a period: still from the end (late days aren't given back).
        assert_eq!(
            renewal_start(start, end, true, at("2026-02-10T00:00:00Z")),
            end_at
        );
        // Away for longer than a period: from now.
        let now = at("2026-03-15T00:00:00Z");
        assert_eq!(renewal_start(start, end, true, now), now);
        // Never paid: from now (or the end when that is later).
        let now = at("2026-02-03T00:00:00Z");
        assert_eq!(renewal_start(start, end, false, now), now);
        assert_eq!(
            renewal_start(start, end, false, at("2026-01-20T00:00:00Z")),
            end_at
        );
        assert_eq!(renewal_start(start, None, true, now), now);
    }
}
