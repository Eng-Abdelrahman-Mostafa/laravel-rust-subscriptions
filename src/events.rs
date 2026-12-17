//! Events, dispatched through the framework's event dispatcher after the change commits.
//!
//! Every event has the same shape: the subscriber, the subscription (when there is one), the status
//! before and after, event-specific `data`, and when it happened. Each is also written to the audit
//! trail (`subs_events`) in the same transaction as the change, so the trail and the data never
//! disagree. Listen to one type:
//!
//! ```no_run
//! # use laravel::event::Event;
//! # laravel::Application::configure().with_events(|events, _| {
//! events.listen(async |event: Event<subscriptions::events::SubscriptionExpired>| { /* … */ });
//! # });
//! ```
//!
//! or to [`SubscriptionEvent`], which is dispatched for every event with its name. Events are only
//! dispatched inside a running application (a request, command, job or `Application::scope`). A
//! failing listener is reported, never undoes the change (invariant I8).

use laravel::time::Timestamp;
use serde::Serialize;
use serde_json::Value as Json;

use crate::model::Status;
use crate::subscriber::Subscriber;

macro_rules! events {
    ($($(#[doc = $doc:literal])* $name:ident => $key:literal,)*) => {
        $(
            $(#[doc = $doc])*
            #[derive(Debug, Clone, Serialize)]
            #[non_exhaustive]
            pub struct $name {
                /// Who it happened to.
                pub subscriber: Subscriber,
                /// The subscription, when the event is about one.
                pub subscription_id: Option<i64>,
                /// The status before.
                pub from: Option<Status>,
                /// The status after.
                pub to: Option<Status>,
                /// Event-specific details (see the event's documentation).
                pub data: Json,
                /// When it happened.
                pub occurred_at: Timestamp,
            }
        )*

        /// Every event the package dispatches.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
        #[serde(rename_all = "snake_case")]
        #[non_exhaustive]
        pub enum EventKind {
            $($(#[doc = $doc])* $name,)*
        }

        impl EventKind {
            /// Every event kind.
            pub const ALL: &[EventKind] = &[$(EventKind::$name,)*];

            /// The event name used in the audit trail (`subscription.expired`).
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$name => $key,)*
                }
            }

            async fn dispatch_typed(self, record: &Record) {
                match self {
                    $(Self::$name => {
                        notify($name {
                            subscriber: record.subscriber.clone(),
                            subscription_id: record.subscription_id,
                            from: record.from,
                            to: record.to,
                            data: record.data.clone(),
                            occurred_at: record.occurred_at,
                        })
                        .await;
                    })*
                }
            }
        }
    };
}

events! {
    /// A subscription was created. `data`: `plan`, `price_id`, `comped`.
    SubscriptionCreated => "subscription.created",
    /// A plan trial started. `data`: `plan`, `ends_at`.
    TrialStarted => "trial.started",
    /// A trial was paid for. `data`: `plan`.
    TrialConverted => "trial.converted",
    /// A trial ends soon. `data`: `days`, `ends_at`.
    TrialEnding => "trial.ending",
    /// A trial ended unpaid with no grace. `data`: `plan`.
    TrialExpired => "trial.expired",
    /// A period was paid for. `data`: `invoice_id`, `periods`, `period_start`, `period_end`.
    SubscriptionRenewed => "subscription.renewed",
    /// Charging a renewal failed. `data`: `invoice_id`, `message`.
    RenewalFailed => "renewal.failed",
    /// The plan changed now. `data`: `from_plan`, `to_plan`, `credit`, `charge`, `invoice_id`.
    PlanChanged => "plan.changed",
    /// A plan change waits for the period end. `data`: `to_plan`, `at`.
    PlanChangeScheduled => "plan.change_scheduled",
    /// Canceled. `data`: `immediately`, `reason`, `ends_at`.
    SubscriptionCanceled => "subscription.canceled",
    /// A cancellation at period end was undone.
    SubscriptionResumed => "subscription.resumed",
    /// Paused. `data`: `resumes_at`.
    SubscriptionPaused => "subscription.paused",
    /// A pause ended. `data`: `period_end`.
    SubscriptionUnpaused => "subscription.unpaused",
    /// The period ended unpaid and the grace period started. `data`: `grace_ends_at`.
    EnteredGracePeriod => "subscription.grace_started",
    /// A dunning reminder is due during grace. `data`: `stage`, `days_left`.
    DunningReminder => "subscription.dunning_reminder",
    /// The period ends soon. `data`: `stage`, `days`, `ends_at`.
    RenewalReminder => "subscription.renewal_reminder",
    /// Suspended (grace ran out, or by an operator). `data`: `manual`, `reason`.
    SubscriptionSuspended => "subscription.suspended",
    /// Ended for good. `data`: `plan`.
    SubscriptionExpired => "subscription.expired",
    /// Entitled again after a suspension or expiry. `data`: `reason`.
    SubscriptionReactivated => "subscription.reactivated",
    /// Extended by an operator. `data`: `days`, `period_end`.
    SubscriptionExtended => "subscription.extended",
    /// The quantity or the add-ons changed. `data`: `quantity`, `addon`, `addon_quantity`.
    SubscriptionUpdated => "subscription.updated",
    /// An invoice was written. `data`: `invoice_id`, `number`, `total`, `currency`, `reason`.
    InvoiceCreated => "invoice.created",
    /// An invoice was paid. `data`: `invoice_id`, `reference`, `amount`.
    InvoicePaid => "invoice.paid",
    /// Usage crossed a warning threshold for the first time this period. `data`: `feature`,
    /// `percent`, `used`, `limit`, `period`.
    UsageThresholdReached => "usage.threshold_reached",
    /// A feature trial started. `data`: `feature`, `ends_at`, `uses`.
    FeatureTrialStarted => "feature_trial.started",
    /// An override was granted or removed. `data`: `feature`, `mode`, `value`, `ends_at`, `removed`.
    OverrideChanged => "override.changed",
    /// A plan action of kind `dispatch` ran. `data`: `name`, `payload`, `plan`.
    PlanActionDispatched => "plan_action.dispatched",
}

/// Dispatched for every event, with its name, for listeners that handle many kinds (notifications,
/// webhooks).
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct SubscriptionEvent {
    /// The event.
    pub kind: EventKind,
    /// The event name (`subscription.expired`).
    pub name: &'static str,
    /// Who it happened to.
    pub subscriber: Subscriber,
    /// The subscription, when the event is about one.
    pub subscription_id: Option<i64>,
    /// The status before.
    pub from: Option<Status>,
    /// The status after.
    pub to: Option<Status>,
    /// Event-specific details.
    pub data: Json,
    /// When it happened.
    pub occurred_at: Timestamp,
}

/// An event waiting for its transaction to commit.
#[derive(Debug, Clone)]
pub(crate) struct Record {
    pub(crate) kind: EventKind,
    pub(crate) subscriber: Subscriber,
    pub(crate) subscription_id: Option<i64>,
    pub(crate) from: Option<Status>,
    pub(crate) to: Option<Status>,
    pub(crate) data: Json,
    pub(crate) occurred_at: Timestamp,
}

impl Record {
    pub(crate) async fn dispatch(&self) {
        self.kind.dispatch_typed(self).await;
        notify(SubscriptionEvent {
            kind: self.kind,
            name: self.kind.as_str(),
            subscriber: self.subscriber.clone(),
            subscription_id: self.subscription_id,
            from: self.from,
            to: self.to,
            data: self.data.clone(),
            occurred_at: self.occurred_at,
        })
        .await;
    }
}

/// Dispatch a notification event inside a running application, reporting listener errors.
async fn notify<E: Send + Sync + 'static>(event: E) {
    if laravel::context::Context::current().is_none() {
        return;
    }
    if let Err(error) = laravel::event::dispatch(event).await {
        tracing::error!(%error, "a subscriptions event listener failed");
        laravel::report(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique() {
        let mut names: Vec<_> = EventKind::ALL.iter().map(|kind| kind.as_str()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
    }
}
