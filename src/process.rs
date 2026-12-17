//! The scheduled job (`subscriptions:process`, requirements R27–R29, R43): finish pauses, apply
//! scheduled plan changes, renew comped and auto-renewing subscriptions, persist the derived
//! status (with its events), and send trial, renewal and dunning reminders exactly once per stage.
//!
//! Everything here is idempotent: running it twice in a row does nothing the second time
//! (invariant I8), and a dry run changes nothing.

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::error::Result;
use crate::events::EventKind;
use crate::lifecycle::Derived;
use crate::model::{InvoiceStatus, Status, Subscription};
use crate::service::{Catalog, Subscriptions};
use crate::subscriber::Subscriber;

/// How many subscriptions are loaded per page.
const PAGE: usize = 200;

/// One thing the job did (or, in a dry run, would do).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProcessAction {
    /// The subscription.
    pub subscription_id: i64,
    /// Its subscriber.
    pub subscriber: Subscriber,
    /// `resume`, `apply_scheduled_change`, `renew_comped`, `renew`, `status`, `expire`,
    /// `trial_reminder`, `renewal_reminder` or `dunning_reminder`.
    pub action: String,
    /// The details.
    pub detail: Json,
}

/// What a run of the job did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProcessReport {
    /// Whether nothing was written.
    pub dry_run: bool,
    /// Subscriptions looked at.
    pub examined: usize,
    /// What was done, in order.
    pub actions: Vec<ProcessAction>,
    /// Subscriptions that failed, with the error (the others still ran).
    pub errors: Vec<(i64, String)>,
}

impl ProcessReport {
    /// How many actions of a kind ran.
    #[must_use]
    pub fn count(&self, action: &str) -> usize {
        self.actions.iter().filter(|a| a.action == action).count()
    }

    fn push(&mut self, subscription: &Subscription, action: &str, detail: Json) {
        self.actions.push(ProcessAction {
            subscription_id: subscription.id,
            subscriber: subscription.subscriber.clone(),
            action: action.to_owned(),
            detail,
        });
    }
}

/// The reminder stage reached: how many of `days` (days before or after a moment) have passed.
fn stage(days: &[u32], reached: impl Fn(i64) -> bool) -> i32 {
    i32::try_from(days.iter().filter(|day| reached(i64::from(**day))).count()).unwrap_or(i32::MAX)
}

impl Subscriptions {
    /// Run the scheduled job over every current subscription of the configured realm.
    ///
    /// # Errors
    ///
    /// Fails only when the subscriptions can't be listed; a failing subscription is reported in
    /// [`ProcessReport::errors`] and the others still run.
    pub async fn process(&self, dry_run: bool) -> Result<ProcessReport> {
        self.enter(async move {
        let mut report = ProcessReport {
            dry_run,
            ..ProcessReport::default()
        };
        let catalog = self.load_catalog().await?;
        let mut after = 0;
        loop {
            let connection = self.connection().await?;
            let page = self.store().current_page(&connection, after, PAGE).await?;
            drop(connection);
            let Some(last) = page.last() else {
                break;
            };
            after = last.id;
            for subscription in page {
                report.examined += 1;
                let id = subscription.id;
                if let Err(error) = self
                    .process_one(&catalog, subscription, dry_run, &mut report)
                    .await
                {
                    tracing::warn!(%error, subscription = id, "processing a subscription failed");
                    report.errors.push((id, error.to_string()));
                }
            }
        }
        Ok(report)
    })
        .await
    }

    async fn process_one(
        &self,
        catalog: &Catalog,
        mut subscription: Subscription,
        dry_run: bool,
        report: &mut ProcessReport,
    ) -> Result<()> {
        let now = Self::now();
        let id = subscription.id;

        // 1. A pause whose resume time has come.
        if subscription.paused_at.is_some() && subscription.resumes_at.is_some_and(|at| at <= now) {
            report.push(
                &subscription,
                "resume",
                json!({"resumes_at": subscription.resumes_at}),
            );
            if dry_run {
                return Ok(());
            }
            self.write(async |connection, outbox| {
                let mut fresh = self.load_subscription(connection, id).await?;
                self.finish_pause(connection, outbox, &mut fresh, Status::Paused)
                    .await
            })
            .await?;
            subscription = self.reload(id).await?;
        }

        let state = Self::state(&subscription);
        let period_over = state.period_end.is_some_and(|end| end <= now);

        // 2. A scheduled change that needs no payment (comped, or a free price).
        if period_over
            && !state.on_trial
            && subscription.scheduled_plan_id.is_some()
            && !subscription.cancel_at_period_end
            && (subscription.comped || self.scheduled_is_free(catalog, &subscription))
            && state.status != Status::Expired
        {
            report.push(
                &subscription,
                "apply_scheduled_change",
                json!({"plan_id": subscription.scheduled_plan_id, "price_id": subscription.scheduled_price_id}),
            );
            if dry_run {
                return Ok(());
            }
            self.apply_scheduled(catalog, id).await?;
            subscription = self.reload(id).await?;
        }

        let state = Self::state(&subscription);
        let period_over = state.period_end.is_some_and(|end| end <= now);

        // 3. Comped recurring subscriptions renew for free.
        if period_over
            && subscription.comped
            && subscription.recurring
            && !subscription.cancel_at_period_end
            && !state.on_trial
            && subscription.trial_ends_at.is_none()
            && state.status != Status::Expired
            && subscription.suspended_at.is_none()
        {
            report.push(
                &subscription,
                "renew_comped",
                json!({"period_end": state.period_end}),
            );
            if dry_run {
                return Ok(());
            }
            self.renew_comped(catalog, id).await?;
            subscription = self.reload(id).await?;
        }

        let state = Self::state(&subscription);

        // 4. Auto-renewal: one renewal invoice per period end, charged through the gateway.
        if self.renewal_due(&subscription, &state, now) {
            let connection = self.connection().await?;
            let open = self.store().open_invoices(&connection, id).await?;
            drop(connection);
            if open.is_empty() {
                let key = format!(
                    "renewal:{}:{}",
                    id,
                    state.period_end.map_or(0, |end| end.as_second())
                );
                report.push(
                    &subscription,
                    "renew",
                    json!({"idempotency_key": key, "period_end": state.period_end}),
                );
                if !dry_run {
                    let renewal = self.renew(id, 1, self.gateway().is_some()).await;
                    match renewal {
                        Ok(renewal) => {
                            if renewal.invoice.status == InvoiceStatus::Paid {
                                subscription = self.reload(id).await?;
                            }
                        }
                        Err(error) => {
                            report.errors.push((id, format!("renewal: {error}")));
                        }
                    }
                }
            }
        }

        // 5. Persist the derived status, with its events.
        let state = Self::state(&subscription);
        if state.status != subscription.status
            || state.status == Status::Expired && subscription.ended_at.is_none()
        {
            let from = subscription.status;
            let action = if state.status == Status::Expired {
                "expire"
            } else {
                "status"
            };
            report.push(
                &subscription,
                action,
                json!({"from": from, "to": state.status}),
            );
            if dry_run {
                return Ok(());
            }
            self.persist_status(id, state.clone()).await?;
            subscription = self.reload(id).await?;
            if state.status == Status::Expired {
                return Ok(());
            }
        }

        // 6. Reminders, each stage at most once (forward only).
        let state = Self::state(&subscription);
        self.reminders(&subscription, &state, now, dry_run, report)
            .await
    }

    async fn reload(&self, id: i64) -> Result<Subscription> {
        let connection = self.connection().await?;
        self.load_subscription(&connection, id).await
    }

    fn scheduled_is_free(&self, catalog: &Catalog, subscription: &Subscription) -> bool {
        let Some(plan_id) = subscription.scheduled_plan_id else {
            return false;
        };
        match subscription
            .scheduled_price_id
            .and_then(|id| catalog.price(id))
        {
            Some(price) => price.amount == 0,
            None => catalog
                .prices_of(plan_id)
                .iter()
                .all(|p| !p.active || p.amount == 0),
        }
    }

    fn renewal_due(&self, subscription: &Subscription, state: &Derived, now: Timestamp) -> bool {
        self.effective_config().auto_renew
            && subscription.auto_renew
            && subscription.recurring
            && !subscription.comped
            && !subscription.cancel_at_period_end
            && subscription.suspended_at.is_none()
            && subscription.paused_at.is_none()
            && !state.on_trial
            && matches!(
                state.status,
                Status::Active | Status::PastDue | Status::Suspended
            )
            && state.period_end.is_some_and(|end| end <= now)
    }

    /// Apply a scheduled change that costs nothing: switch the plan and start the next period.
    async fn apply_scheduled(&self, catalog: &Catalog, id: i64) -> Result<()> {
        self.write(async |connection, outbox| {
            let now = Self::now();
            let mut subscription = self.load_subscription(connection, id).await?;
            let Some(plan_id) = subscription.scheduled_plan_id else {
                return Ok(());
            };
            let state = Self::state(&subscription);
            let from_plan = subscription.plan_id;
            let price = subscription
                .scheduled_price_id
                .and_then(|p| catalog.price(p))
                .or_else(|| catalog.default_price(plan_id, None));
            let start = state.period_end.unwrap_or(now);
            subscription.plan_id = plan_id;
            subscription.price_id = price.map(|p| p.id);
            subscription.scheduled_plan_id = None;
            subscription.scheduled_price_id = None;
            subscription.period_start = start;
            subscription.period_end = self.next_end(price, start, now)?;
            subscription.recurring = price
                .is_some_and(|p| !p.interval().is_lifetime() && p.interval_count > 0)
                || subscription.recurring && price.is_none();
            subscription.dunning_stage = 0;
            subscription.reminder_stage = 0;
            let from = subscription.status;
            subscription.status = Self::state(&subscription).status;
            self.store()
                .save_subscription(connection, &mut subscription, now)
                .await?;
            self.emit(
                connection,
                outbox,
                EventKind::PlanChanged,
                &subscription.subscriber.clone(),
                Some(id),
                Some(from),
                Some(subscription.status),
                json!({"from_plan_id": from_plan, "to_plan_id": plan_id, "scheduled": true}),
                None,
            )
            .await?;
            outbox.touch(&subscription.subscriber);
            self.run_actions(connection, outbox, catalog, &mut subscription)
                .await
        })
        .await
    }

    /// The end of the period that contains `now`, starting at `start` (skipping whole periods
    /// that passed while nobody ran the job).
    fn next_end(
        &self,
        price: Option<&crate::model::Price>,
        start: Timestamp,
        now: Timestamp,
    ) -> Result<Option<Timestamp>> {
        let mut end = self.period_end_for(price, start, 1)?;
        let mut guard = 0;
        while let Some(current) = end
            && current <= now
            && guard < 10_000
        {
            end = self.period_end_for(price, current, 1)?;
            guard += 1;
        }
        Ok(end)
    }

    async fn renew_comped(&self, catalog: &Catalog, id: i64) -> Result<()> {
        self.write(async |connection, outbox| {
            let now = Self::now();
            let mut subscription = self.load_subscription(connection, id).await?;
            let state = Self::state(&subscription);
            let price = subscription.price_id.and_then(|p| catalog.price(p));
            let Some(end) = state.period_end else {
                return Ok(());
            };
            let next = self.next_end(price, end, now)?;
            if next.is_none() || next == Some(end) {
                return Ok(());
            }
            let from = subscription.status;
            subscription.period_start = end;
            subscription.period_end = next;
            subscription.dunning_stage = 0;
            subscription.reminder_stage = 0;
            subscription.status = Self::state(&subscription).status;
            self.store().save_subscription(connection, &mut subscription, now).await?;
            outbox.touch(&subscription.subscriber);
            self.emit(
                connection,
                outbox,
                EventKind::SubscriptionRenewed,
                &subscription.subscriber.clone(),
                Some(id),
                Some(from),
                Some(subscription.status),
                json!({"comped": true, "period_start": subscription.period_start, "period_end": subscription.period_end}),
                None,
            )
            .await
        })
        .await
    }

    /// Save the derived status and emit the events of the transition.
    async fn persist_status(&self, id: i64, state: Derived) -> Result<()> {
        self.write(async |connection, outbox| {
            let now = Self::now();
            let mut subscription = self.load_subscription(connection, id).await?;
            let from = subscription.status;
            let to = state.status;
            let subscriber = subscription.subscriber.clone();
            if from == Status::Trialing && to != Status::Trialing {
                self.emit(
                    connection,
                    outbox,
                    EventKind::TrialExpired,
                    &subscriber,
                    Some(id),
                    Some(from),
                    Some(to),
                    json!({"trial_ended_at": subscription.trial_ends_at}),
                    None,
                )
                .await?;
            }
            if to == Status::Expired {
                outbox.touch(&subscriber);
                return self
                    .close(connection, outbox, &mut subscription, from, now)
                    .await;
            }
            subscription.status = to;
            self.store()
                .save_subscription(connection, &mut subscription, now)
                .await?;
            outbox.touch(&subscriber);
            let kind = match to {
                Status::PastDue => Some(EventKind::EnteredGracePeriod),
                Status::Suspended => Some(EventKind::SubscriptionSuspended),
                _ => Some(EventKind::SubscriptionUpdated),
            };
            if let Some(kind) = kind {
                self.emit(
                    connection,
                    outbox,
                    kind,
                    &subscriber,
                    Some(id),
                    Some(from),
                    Some(to),
                    json!({
                        "grace_ends_at": state.grace_ends_at,
                        "expires_at": state.expires_at,
                        "period_end": state.period_end,
                    }),
                    None,
                )
                .await?;
            }
            Ok(())
        })
        .await
    }

    async fn reminders(
        &self,
        subscription: &Subscription,
        state: &Derived,
        now: Timestamp,
        dry_run: bool,
        report: &mut ProcessReport,
    ) -> Result<()> {
        let config = self.effective_config();
        let mut planned: Option<(EventKind, &str, bool, i32, Json)> = None;
        if state.on_trial
            && let Some(remaining) = state.trial_days_remaining
        {
            let reached = stage(&config.trial_reminder_days, |day| remaining <= day);
            if reached > subscription.reminder_stage {
                planned = Some((
                    EventKind::TrialEnding,
                    "trial_reminder",
                    false,
                    reached,
                    json!({"days_remaining": remaining, "trial_ends_at": state.trial_ends_at}),
                ));
            }
        } else if matches!(state.status, Status::Active)
            && subscription.recurring
            && !subscription.cancel_at_period_end
            && !subscription.comped
            && let Some(remaining) = state.days_remaining
        {
            let reached = stage(&config.renewal_reminder_days, |day| remaining <= day);
            if reached > subscription.reminder_stage {
                planned = Some((
                    EventKind::RenewalReminder,
                    "renewal_reminder",
                    false,
                    reached,
                    json!({"days_remaining": remaining, "period_end": state.period_end}),
                ));
            }
        } else if matches!(state.status, Status::PastDue | Status::Suspended)
            && subscription.suspended_at.is_none()
            && let Some(end) = state.period_end
        {
            let overdue = (now.as_second() - end.as_second()).max(0) / 86_400;
            let reached = stage(&config.dunning_days, |day| overdue >= day);
            if reached > subscription.dunning_stage {
                planned = Some((
                    EventKind::DunningReminder,
                    "dunning_reminder",
                    true,
                    reached,
                    json!({
                        "days_overdue": overdue,
                        "grace_ends_at": state.grace_ends_at,
                        "expires_at": state.expires_at,
                        "status": state.status,
                    }),
                ));
            }
        }
        let Some((kind, action, dunning, reached, detail)) = planned else {
            return Ok(());
        };
        report.push(subscription, action, detail.clone());
        if dry_run {
            return Ok(());
        }
        let id = subscription.id;
        self.write(async |connection, outbox| {
            let mut fresh = self.load_subscription(connection, id).await?;
            let current = if dunning {
                fresh.dunning_stage
            } else {
                fresh.reminder_stage
            };
            if reached <= current {
                return Ok(());
            }
            if dunning {
                fresh.dunning_stage = reached;
            } else {
                fresh.reminder_stage = reached;
            }
            self.store()
                .save_subscription(connection, &mut fresh, now)
                .await?;
            let mut data = detail.clone();
            data["stage"] = json!(reached);
            self.emit(
                connection,
                outbox,
                kind,
                &fresh.subscriber.clone(),
                Some(id),
                None,
                Some(state.status),
                data,
                None,
            )
            .await
        })
        .await
    }

    /// Delete usage counters of periods that ended more than `days` days ago.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn prune_usage(&self, days: u32) -> Result<u64> {
        self.enter(async move {
            let before = Timestamp::from_second(Self::now().as_second() - i64::from(days) * 86_400)
                .map_err(|error| crate::SubscriptionError::Invalid(error.to_string()))?;
            let connection = self.connection().await?;
            self.store().prune_usage(&connection, before).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::stage;

    #[test]
    fn stages_count_the_thresholds_reached() {
        let days = [7, 3, 1];
        assert_eq!(stage(&days, |day| 10 <= day), 0);
        assert_eq!(stage(&days, |day| 5 <= day), 1);
        assert_eq!(stage(&days, |day| 2 <= day), 2);
        assert_eq!(stage(&days, |day| 0 <= day), 3);
        let dunning = [0, 3, 6];
        assert_eq!(stage(&dunning, |day| 0 >= day), 1);
        assert_eq!(stage(&dunning, |day| 4 >= day), 2);
    }
}
