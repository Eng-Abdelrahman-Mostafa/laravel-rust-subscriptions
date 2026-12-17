//! The records the crate stores and the vocabularies they use.
//!
//! Every enum is stored as its snake-case name and serializes the same way, so API payloads, the
//! database and the frontend share one vocabulary.

use std::collections::BTreeMap;

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::subscriber::Subscriber;

macro_rules! vocabulary {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[non_exhaustive]
        pub enum $name {
            $($(#[$vmeta])* $variant),+
        }

        impl $name {
            /// Every value, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The stored (snake-case) name.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            /// Parse a stored name.
            ///
            /// # Errors
            ///
            /// Returns [`SubscriptionError::Invalid`](crate::SubscriptionError::Invalid) for
            /// unknown names.
            pub fn parse(text: &str) -> Result<Self, crate::SubscriptionError> {
                match text {
                    $($text => Ok($name::$variant),)+
                    other => Err(crate::SubscriptionError::Invalid(format!(
                        "`{other}` is not a valid {}",
                        stringify!($name)
                    ))),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = crate::SubscriptionError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::parse(text)
            }
        }
    };
}

vocabulary!(
    /// What a feature measures.
    FeatureKind {
        /// On or off.
        Boolean => "boolean",
        /// A cap on something the application counts (students, instructors, storage bytes). The
        /// application reports the current count with `set_usage`, or claims and releases seats.
        Limit => "limit",
        /// A balance that is used up and resets (AI credits, messages per day).
        Consumable => "consumable",
        /// Usage recorded and billed after the fact, with no cap.
        Metered => "metered",
    }
);

impl FeatureKind {
    /// Whether the feature has a quantity (everything but `boolean`).
    #[must_use]
    pub fn is_quantified(self) -> bool {
        self != FeatureKind::Boolean
    }
}

vocabulary!(
    /// When a consumable's usage starts again from zero.
    ResetPeriod {
        /// Never: the usage accumulates for the subscription's life.
        Never => "never",
        /// Every day at midnight in the configured timezone.
        Daily => "daily",
        /// Every Monday at midnight.
        Weekly => "weekly",
        /// On the first of every month.
        Monthly => "monthly",
        /// On the first of January.
        Yearly => "yearly",
        /// At the start of each billing period of the subscription.
        BillingCycle => "billing_cycle",
    }
);

vocabulary!(
    /// What happens when usage reaches the limit.
    Overage {
        /// Refuse anything over the limit.
        Block => "block",
        /// Allow it and report the subscriber as over.
        Soft => "soft",
        /// Allow it and bill the excess at the plan feature's unit price on renewal.
        AllowAndBill => "allow_and_bill",
    }
);

vocabulary!(
    /// How a feature the subscriber isn't entitled to is shown.
    Display {
        /// Not shown at all.
        Hidden => "hidden",
        /// Shown with a lock and an upsell plan.
        LockedTeaser => "locked_teaser",
        /// Shown disabled, with the reason.
        VisibleDisabled => "visible_disabled",
    }
);

vocabulary!(
    /// A base plan or an add-on.
    PlanKind {
        /// A plan a subscription is based on.
        Plan => "plan",
        /// An add-on attached to a subscription with a quantity.
        Addon => "addon",
    }
);

vocabulary!(
    /// The unit of a price's interval.
    IntervalUnit {
        /// Days.
        Day => "day",
        /// Weeks.
        Week => "week",
        /// Calendar months.
        Month => "month",
        /// Calendar years.
        Year => "year",
        /// Forever: no end, no renewal.
        Lifetime => "lifetime",
    }
);

vocabulary!(
    /// A subscription's state, derived from its dates and the clock
    /// ([`lifecycle::derive`](crate::lifecycle::derive)).
    Status {
        /// In a free trial.
        Trialing => "trialing",
        /// Paid (or free) and running.
        Active => "active",
        /// Canceled, but entitled until the period ends.
        Canceled => "canceled",
        /// The period ended unpaid; still entitled during the grace period.
        PastDue => "past_due",
        /// Grace is over (or an operator suspended it); not entitled.
        Suspended => "suspended",
        /// Paused; not entitled until it resumes.
        Paused => "paused",
        /// Ended; not entitled.
        Expired => "expired",
    }
);

impl Status {
    /// Whether a subscription in this state grants its plan's features.
    #[must_use]
    pub fn is_entitled(self) -> bool {
        matches!(
            self,
            Status::Trialing | Status::Active | Status::Canceled | Status::PastDue
        )
    }

    /// Whether the subscription is over for good.
    #[must_use]
    pub fn is_ended(self) -> bool {
        self == Status::Expired
    }
}

vocabulary!(
    /// What happens when a trial ends without payment.
    TrialEndBehavior {
        /// The subscription expires at once.
        Expire => "expire",
        /// The subscription goes past due and the grace period starts.
        Grace => "grace",
    }
);

vocabulary!(
    /// How a per-subscriber override changes a feature.
    OverrideMode {
        /// Turn the feature on (with the plan's limit, or unlimited when no plan grants it).
        Enable => "enable",
        /// Turn the feature off, whatever the plan says.
        Disable => "disable",
        /// Add `value` to the limit (and turn the feature on).
        Add => "add",
        /// Replace the limit with `value`.
        Set => "set",
        /// Remove the limit.
        Unlimited => "unlimited",
    }
);

vocabulary!(
    /// An invoice's state.
    InvoiceStatus {
        /// Being built.
        Draft => "draft",
        /// Waiting for payment.
        Open => "open",
        /// Paid.
        Paid => "paid",
        /// Canceled; never to be paid.
        Void => "void",
    }
);

vocabulary!(
    /// What an invoice line charges for.
    LineKind {
        /// The plan's price.
        Plan => "plan",
        /// An add-on's price.
        Addon => "addon",
        /// A proration credit or charge after a plan change.
        Proration => "proration",
        /// Usage over the included limit.
        Overage => "overage",
        /// Metered usage.
        Metered => "metered",
        /// A discount.
        Discount => "discount",
        /// A manual adjustment.
        Adjustment => "adjustment",
    }
);

vocabulary!(
    /// Whether a per-item override opens or closes an item.
    ItemEffect {
        /// Open the item.
        Grant => "grant",
        /// Lock the item.
        Deny => "deny",
    }
);

/// Text in several languages: `{"ar": "...", "en": "..."}`.
pub type Translations = BTreeMap<String, String>;

/// The text for `locale`, then `en`, then any language.
#[must_use]
pub fn translate<'a>(text: &'a Translations, locale: &str) -> Option<&'a str> {
    text.get(locale)
        .or_else(|| text.get("en"))
        .or_else(|| text.values().next())
        .map(String::as_str)
}

/// One translation, for building records: `tr("en", "Pro")`.
#[must_use]
pub fn tr(locale: &str, text: &str) -> Translations {
    let mut map = Translations::new();
    map.insert(locale.to_owned(), text.to_owned());
    map
}

/// A plan category.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Category {
    /// The row id.
    pub id: i64,
    /// The unique slug.
    pub slug: String,
    /// The name per language.
    pub name: Translations,
    /// An icon name or URL.
    pub icon: Option<String>,
    /// The listing order.
    pub sort_order: i32,
    /// Whether it is listed.
    pub is_active: bool,
}

/// Something that happens when a subscription becomes active. A closed set: no class names or
/// callbacks come from stored data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PlanAction {
    /// Give the subscriber a feature override for `days` (forever when `None`).
    GrantFeature {
        /// The feature key.
        feature: String,
        /// How the override changes the feature.
        mode: OverrideMode,
        /// The value for `add` and `set`.
        #[serde(default)]
        value: Option<i64>,
        /// How long it lasts.
        #[serde(default)]
        days: Option<u32>,
    },
    /// Open a gated item for `days` (forever when `None`).
    GrantItem {
        /// The item type.
        item_type: String,
        /// The item id.
        item_id: String,
        /// How long it lasts.
        #[serde(default)]
        days: Option<u32>,
    },
    /// Dispatch a [`PlanActionDispatched`](crate::events::PlanActionDispatched) event named
    /// `name`, for the application to handle (notifications, balance top-ups, permissions).
    Dispatch {
        /// The action name.
        name: String,
        /// Data for the handler.
        #[serde(default)]
        payload: serde_json::Value,
    },
}

/// A plan or an add-on. Each version of a plan is its own row; subscriptions point at the version
/// they bought.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Plan {
    /// The row id.
    pub id: i64,
    /// The version's unique key (`pro`, `pro@2`).
    pub key: String,
    /// The plan family every version shares (`pro`).
    pub family: String,
    /// The version number, from 1.
    pub version: i32,
    /// Whether this is the newest version of the family (the only one offered).
    pub is_latest: bool,
    /// Plan or add-on.
    pub kind: PlanKind,
    /// The category id.
    pub category_id: Option<i64>,
    /// The name per language.
    pub name: Translations,
    /// The description per language.
    pub description: Translations,
    /// Whether it can be subscribed to at all.
    pub is_active: bool,
    /// Whether it is listed to subscribers (a non-public plan can still be assigned).
    pub is_public: bool,
    /// Highlighted in listings ("most popular").
    pub is_featured: bool,
    /// The listing order.
    pub sort_order: i32,
    /// The subscriber types it is offered to; empty means none.
    pub subscriber_types: Vec<String>,
    /// Offered to every audience of those types.
    pub all_audiences: bool,
    /// The audiences it is offered to (tenant types, countries, levels) when not `all_audiences`.
    pub audiences: Vec<String>,
    /// When set, the plan is private to this subscriber.
    pub owner: Option<Subscriber>,
    /// Trial length: `None` uses the configured default, `Some(0)` offers none.
    pub trial_days: Option<u32>,
    /// The one-trial-per-subscriber scope; defaults to the family.
    pub trial_scope: Option<String>,
    /// What happens when the trial ends unpaid.
    pub trial_end_behavior: TrialEndBehavior,
    /// Grace days after an unpaid period end; `None` uses the configured default.
    pub grace_days: Option<u32>,
    /// What runs when a subscription becomes active.
    pub actions: Vec<PlanAction>,
    /// Anything else: marketing bullets, module texts, display settings.
    pub metadata: serde_json::Value,
}

impl Plan {
    /// The name for `locale`, falling back to English, then any language, then the key.
    #[must_use]
    pub fn display_name(&self, locale: &str) -> String {
        translate(&self.name, locale).map_or_else(|| self.key.clone(), str::to_owned)
    }

    /// The scope its trial counts against.
    #[must_use]
    pub fn trial_scope(&self) -> &str {
        self.trial_scope.as_deref().unwrap_or(&self.family)
    }
}

/// A price of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Price {
    /// The row id.
    pub id: i64,
    /// The plan id.
    pub plan_id: i64,
    /// The interval unit.
    pub interval_unit: IntervalUnit,
    /// How many units one period lasts.
    pub interval_count: u32,
    /// Whether it renews; a non-renewing price buys one period of access.
    pub recurring: bool,
    /// The ISO 4217 currency code.
    pub currency: String,
    /// The amount in minor units (cents, piastres).
    pub amount: i64,
    /// A "was" amount for sale display.
    pub compare_at: Option<i64>,
    /// An option label per language (`Monthly`, `Full year`).
    pub label: Translations,
    /// The plan's default price for its currency.
    pub is_default: bool,
    /// Whether it can be bought.
    pub active: bool,
    /// The listing order.
    pub sort_order: i32,
}

impl Price {
    /// The period's interval.
    #[must_use]
    pub fn interval(&self) -> crate::period::Interval {
        crate::period::Interval::new(self.interval_unit, self.interval_count)
    }
}

/// A feature in the registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Feature {
    /// The row id.
    pub id: i64,
    /// The unique key (`ai_credits`, `max_students`, `store`).
    pub key: String,
    /// The name per language.
    pub name: Translations,
    /// The description per language.
    pub description: Translations,
    /// What it measures.
    pub kind: FeatureKind,
    /// The unit label (`credits`, `students`, `bytes`).
    pub unit: Option<String>,
    /// When usage resets.
    pub reset_period: ResetPeriod,
    /// What happens at the limit.
    pub overage: Overage,
    /// Usage percentages that fire `UsageThresholdReached` once per period (`[80, 100]`).
    pub thresholds: Vec<u8>,
    /// How it's shown when not entitled.
    pub display: Display,
    /// The plan family to suggest when it isn't entitled; computed when `None`.
    pub upsell_plan: Option<String>,
    /// Entitled in every subscription state, even with no subscription (billing pages).
    pub always_available: bool,
    /// Granted by every plan while a subscription is entitled.
    pub every_plan: bool,
    /// A feature trial's length in days.
    pub trial_days: Option<u32>,
    /// A feature trial's number of uses.
    pub trial_uses: Option<i64>,
    /// The listing order.
    pub sort_order: i32,
    /// Anything else.
    pub metadata: serde_json::Value,
}

impl Feature {
    /// Whether the feature offers a trial.
    #[must_use]
    pub fn has_trial(&self) -> bool {
        self.trial_days.is_some_and(|days| days > 0) || self.trial_uses.is_some_and(|uses| uses > 0)
    }
}

/// A feature's settings in one plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlanFeature {
    /// The plan id.
    pub plan_id: i64,
    /// The feature id.
    pub feature_id: i64,
    /// Whether the plan grants it.
    pub enabled: bool,
    /// The included quantity; `None` is unlimited.
    pub limit: Option<i64>,
    /// Overrides the feature's reset period.
    pub reset_period: Option<ResetPeriod>,
    /// Overrides the feature's overage rule.
    pub overage: Option<Overage>,
    /// Overrides the feature's display policy.
    pub display: Option<Display>,
    /// The price of one unit over the limit, in the subscription's currency's minor units.
    pub unit_price: Option<i64>,
}

/// A subscription.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Subscription {
    /// The row id.
    pub id: i64,
    /// Who holds it.
    pub subscriber: Subscriber,
    /// The slot: a subscriber has at most one current subscription per slot.
    pub slot: String,
    /// The plan version.
    pub plan_id: i64,
    /// The price it renews at.
    pub price_id: Option<i64>,
    /// Seats or units of the plan.
    pub quantity: i64,
    /// The last persisted status (the truth is [`lifecycle::derive`](crate::lifecycle::derive)).
    pub status: Status,
    /// When the trial ends, while trialing (cleared when the trial converts).
    pub trial_ends_at: Option<Timestamp>,
    /// What happens if the trial ends unpaid.
    pub trial_end_behavior: TrialEndBehavior,
    /// When the subscription started.
    pub started_at: Timestamp,
    /// The current period's start.
    pub period_start: Timestamp,
    /// The current period's end; `None` never ends.
    pub period_end: Option<Timestamp>,
    /// Grace days after an unpaid period end.
    pub grace_days: u32,
    /// Days suspended after grace, before it expires.
    pub suspend_days: u32,
    /// Whether it renews.
    pub recurring: bool,
    /// Whether it ends at the period end.
    pub cancel_at_period_end: bool,
    /// When it was canceled.
    pub canceled_at: Option<Timestamp>,
    /// When it ended for good.
    pub ended_at: Option<Timestamp>,
    /// When it was paused.
    pub paused_at: Option<Timestamp>,
    /// When a pause ends by itself.
    pub resumes_at: Option<Timestamp>,
    /// When an operator suspended it.
    pub suspended_at: Option<Timestamp>,
    /// A plan change waiting for the period end.
    pub scheduled_plan_id: Option<i64>,
    /// The price of the scheduled change.
    pub scheduled_price_id: Option<i64>,
    /// The last dunning reminder stage sent.
    pub dunning_stage: i32,
    /// The last renewal reminder stage sent.
    pub reminder_stage: i32,
    /// Whether money was ever received for it.
    pub ever_paid: bool,
    /// Granted without payment by an operator.
    pub comped: bool,
    /// Whether the scheduled job renews it.
    pub auto_renew: bool,
    /// The optimistic-lock version.
    pub lock_version: i64,
    /// Anything else.
    pub metadata: serde_json::Value,
}

/// An add-on attached to a subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SubscriptionAddon {
    /// The row id.
    pub id: i64,
    /// The subscription.
    pub subscription_id: i64,
    /// The add-on plan.
    pub plan_id: i64,
    /// The add-on's price.
    pub price_id: Option<i64>,
    /// How many.
    pub quantity: i64,
}

/// A per-subscriber change to a feature for a time window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FeatureOverride {
    /// The row id.
    pub id: i64,
    /// Who it applies to.
    pub subscriber: Subscriber,
    /// The feature id.
    pub feature_id: i64,
    /// How it changes the feature.
    pub mode: OverrideMode,
    /// The value for `add` and `set`.
    pub value: Option<i64>,
    /// How to show the feature to this subscriber when not entitled.
    pub display: Option<Display>,
    /// When it starts.
    pub starts_at: Option<Timestamp>,
    /// When it ends.
    pub ends_at: Option<Timestamp>,
    /// Why (shown to operators).
    pub reason: Option<String>,
    /// Where it came from (`manual`, `plan_action`, `promo`).
    pub source: String,
}

impl FeatureOverride {
    /// Whether it applies at `now`.
    #[must_use]
    pub fn is_active(&self, now: Timestamp) -> bool {
        self.starts_at.is_none_or(|start| start <= now) && self.ends_at.is_none_or(|end| end > now)
    }
}

/// A feature trial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FeatureTrial {
    /// The row id.
    pub id: i64,
    /// Who it belongs to.
    pub subscriber: Subscriber,
    /// The feature id.
    pub feature_id: i64,
    /// When it started.
    pub started_at: Timestamp,
    /// When it ends; `None` lasts until the uses run out.
    pub ends_at: Option<Timestamp>,
    /// How many uses it allows; `None` is unlimited for its duration.
    pub uses_limit: Option<i64>,
    /// How many were used.
    pub uses: i64,
}

impl FeatureTrial {
    /// Whether it still grants the feature at `now`.
    #[must_use]
    pub fn is_active(&self, now: Timestamp) -> bool {
        self.ends_at.is_none_or(|end| end > now)
            && self.uses_limit.is_none_or(|limit| self.uses < limit)
    }
}

/// An invoice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Invoice {
    /// The row id.
    pub id: i64,
    /// A human-readable number (`SUB-000042`).
    pub number: String,
    /// Who pays it.
    pub subscriber: Subscriber,
    /// The subscription it bills.
    pub subscription_id: Option<i64>,
    /// Its state.
    pub status: InvoiceStatus,
    /// The ISO 4217 currency.
    pub currency: String,
    /// The sum of the positive lines, in minor units.
    pub subtotal: i64,
    /// The sum of discounts and credits (a positive number).
    pub discount: i64,
    /// What is owed: `subtotal - discount`, never below zero.
    pub total: i64,
    /// The period it pays for.
    pub period_start: Option<Timestamp>,
    /// The end of that period.
    pub period_end: Option<Timestamp>,
    /// Why it exists (`subscribe`, `renewal`, `plan_change`, `manual`).
    pub reason: String,
    /// How many periods it pays for.
    pub periods: i64,
    /// The idempotency key it was created with.
    pub idempotency_key: Option<String>,
    /// When it is due.
    pub due_at: Option<Timestamp>,
    /// When it was paid.
    pub paid_at: Option<Timestamp>,
    /// The payment reference it was paid with.
    pub payment_reference: Option<String>,
    /// A payment link from the gateway.
    pub payment_url: Option<String>,
    /// When it was created.
    pub created_at: Timestamp,
    /// Its lines.
    pub lines: Vec<InvoiceLine>,
    /// Anything else.
    pub metadata: serde_json::Value,
}

/// One line of an invoice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct InvoiceLine {
    /// What it charges for.
    pub kind: LineKind,
    /// A description.
    pub description: String,
    /// The plan, add-on or feature key it refers to.
    pub reference: Option<String>,
    /// The quantity.
    pub quantity: i64,
    /// The price of one, in minor units.
    pub unit_amount: i64,
    /// The line's amount (negative for credits and discounts).
    pub amount: i64,
}

impl InvoiceLine {
    /// A line of `quantity × unit_amount`.
    #[must_use]
    pub fn new(
        kind: LineKind,
        description: impl Into<String>,
        reference: Option<String>,
        quantity: i64,
        unit_amount: i64,
    ) -> Self {
        Self {
            kind,
            description: description.into(),
            reference,
            quantity,
            unit_amount,
            amount: quantity.saturating_mul(unit_amount),
        }
    }

    /// A line with an explicit amount (prorations, credits).
    #[must_use]
    pub fn amount(
        kind: LineKind,
        description: impl Into<String>,
        reference: Option<String>,
        amount: i64,
    ) -> Self {
        Self {
            kind,
            description: description.into(),
            reference,
            quantity: 1,
            unit_amount: amount,
            amount,
        }
    }
}

/// A payment received for an invoice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Payment {
    /// The row id.
    pub id: i64,
    /// The invoice.
    pub invoice_id: i64,
    /// The gateway's unique reference.
    pub reference: String,
    /// The amount in minor units.
    pub amount: i64,
    /// The currency.
    pub currency: String,
    /// The gateway or method name.
    pub method: Option<String>,
    /// When it was received.
    pub paid_at: Timestamp,
}

/// One audit-trail entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AuditEntry {
    /// The row id.
    pub id: i64,
    /// Whose subscription.
    pub subscriber: Subscriber,
    /// The subscription, when the entry is about one.
    pub subscription_id: Option<i64>,
    /// What happened (`created`, `renewed`, `suspended`, ...).
    pub event: String,
    /// The status before.
    pub from_status: Option<String>,
    /// The status after.
    pub to_status: Option<String>,
    /// Who did it (`system`, an operator id).
    pub actor: Option<String>,
    /// Details.
    pub data: serde_json::Value,
    /// When.
    pub created_at: Timestamp,
}

/// What a gated item requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Requirement {
    /// Open to everyone.
    Free,
    /// Any entitled subscription (in `slot`, or any slot).
    AnySubscription {
        /// Only subscriptions in this slot.
        #[serde(default)]
        slot: Option<String>,
    },
    /// An entitled subscription to one of these plan families.
    Plans {
        /// The plan families.
        plans: Vec<String>,
    },
    /// The feature is entitled.
    Feature {
        /// The feature key.
        feature: String,
    },
}

/// An item (course, section, lesson, exam) behind a gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct GatedItem {
    /// The row id.
    pub id: i64,
    /// The item type (`bootcamp`, `lesson`).
    pub item_type: String,
    /// The item id.
    pub item_id: String,
    /// What it requires.
    pub requirement: Requirement,
    /// Unlocks this many days after the granting subscription started.
    pub drip_days: Option<u32>,
    /// Unlocks at this time.
    pub unlock_at: Option<Timestamp>,
    /// Access lasts this many days after the granting subscription started (and never past its
    /// period).
    pub access_days: Option<u32>,
    /// Open as a preview to anyone.
    pub free_preview: bool,
    /// Named custom conditions that must all pass.
    pub conditions: Vec<String>,
}

/// A per-subscriber grant or lock on an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ItemOverride {
    /// The row id.
    pub id: i64,
    /// Who it applies to.
    pub subscriber: Subscriber,
    /// The item type.
    pub item_type: String,
    /// The item id.
    pub item_id: String,
    /// Grant or deny.
    pub effect: ItemEffect,
    /// When it ends.
    pub ends_at: Option<Timestamp>,
    /// Why.
    pub reason: Option<String>,
}

impl ItemOverride {
    /// Whether it applies at `now`.
    #[must_use]
    pub fn is_active(&self, now: Timestamp) -> bool {
        self.ends_at.is_none_or(|end| end > now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabularies_round_trip() {
        for status in Status::ALL {
            assert_eq!(Status::parse(status.as_str()).unwrap(), *status);
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                serde_json::json!(status.as_str())
            );
        }
        assert!(Status::parse("nope").is_err());
        assert_eq!(
            "allow_and_bill".parse::<Overage>().unwrap(),
            Overage::AllowAndBill
        );
        assert_eq!(Display::LockedTeaser.to_string(), "locked_teaser");
    }

    #[test]
    fn entitled_states() {
        let entitled: Vec<Status> = Status::ALL
            .iter()
            .copied()
            .filter(|s| s.is_entitled())
            .collect();
        assert_eq!(
            entitled,
            vec![
                Status::Trialing,
                Status::Active,
                Status::Canceled,
                Status::PastDue
            ]
        );
    }

    #[test]
    fn translations_fall_back() {
        let mut name = tr("ar", "احترافي");
        assert_eq!(translate(&name, "en"), Some("احترافي"));
        name.insert("en".into(), "Pro".into());
        assert_eq!(translate(&name, "fr"), Some("Pro"));
        assert_eq!(translate(&name, "ar"), Some("احترافي"));
        assert_eq!(translate(&Translations::new(), "ar"), None);
    }

    #[test]
    fn plan_actions_are_a_closed_tagged_set() {
        let action: PlanAction = serde_json::from_value(serde_json::json!({
            "type": "grant_feature", "feature": "ai", "mode": "add", "value": 50, "days": 30
        }))
        .unwrap();
        assert_eq!(
            action,
            PlanAction::GrantFeature {
                feature: "ai".into(),
                mode: OverrideMode::Add,
                value: Some(50),
                days: Some(30)
            }
        );
        assert!(
            serde_json::from_value::<PlanAction>(
                serde_json::json!({"type": "custom", "class": "App\\X"})
            )
            .is_err()
        );
        let requirement: Requirement =
            serde_json::from_value(serde_json::json!({"type": "plans", "plans": ["pro"]})).unwrap();
        assert_eq!(
            requirement,
            Requirement::Plans {
                plans: vec!["pro".into()]
            }
        );
    }
}
