//! The single entitlement resolver.
//!
//! [`resolve`] decides, from a subscriber's [`Facts`] and the clock, whether a feature is granted
//! and with which limit. Every caller — the service's `can`, the middleware, the snapshot, the
//! content gates — goes through it, so the rules can't drift apart. It fails closed: an unknown
//! feature, a feature no source grants, or no subscription at all is denied.
//!
//! [`Decision`] is the serializable answer with usage applied, as the frontend receives it.

use std::collections::{BTreeMap, HashMap};

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::lifecycle::{self, Derived};
use crate::model::{
    Display, Feature, FeatureKind, FeatureOverride, FeatureTrial, Overage, OverrideMode, Plan,
    PlanFeature, ResetPeriod, Subscription, SubscriptionAddon,
};
use crate::subscriber::Subscriber;

/// The features registry, by key and id.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Registry {
    by_key: BTreeMap<String, Feature>,
    keys_by_id: HashMap<i64, String>,
}

impl Registry {
    /// A registry of `features`.
    #[must_use]
    pub fn new(features: impl IntoIterator<Item = Feature>) -> Self {
        let mut registry = Self::default();
        for feature in features {
            registry.keys_by_id.insert(feature.id, feature.key.clone());
            registry.by_key.insert(feature.key.clone(), feature);
        }
        registry
    }

    /// The feature with `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Feature> {
        self.by_key.get(key)
    }

    /// The feature with row id `id`.
    #[must_use]
    pub fn by_id(&self, id: i64) -> Option<&Feature> {
        self.keys_by_id
            .get(&id)
            .and_then(|key| self.by_key.get(key))
    }

    /// Every feature, ordered by sort order then key.
    #[must_use]
    pub fn all(&self) -> Vec<&Feature> {
        let mut features: Vec<&Feature> = self.by_key.values().collect();
        features.sort_by(|a, b| a.sort_order.cmp(&b.sort_order).then(a.key.cmp(&b.key)));
        features
    }

    /// How many features there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }
}

/// A plan with its feature settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanFacts {
    /// The plan.
    pub plan: Plan,
    /// Its feature settings.
    pub features: Vec<PlanFeature>,
}

impl PlanFacts {
    /// The settings of feature `feature_id`.
    #[must_use]
    pub fn feature(&self, feature_id: i64) -> Option<&PlanFeature> {
        self.features.iter().find(|f| f.feature_id == feature_id)
    }
}

/// An add-on on a subscription, with its plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddonFacts {
    /// The attachment.
    pub addon: SubscriptionAddon,
    /// The add-on plan and its features.
    pub plan: PlanFacts,
}

/// A subscription with its plan and add-ons.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionFacts {
    /// The subscription.
    pub subscription: Subscription,
    /// Its plan version and features.
    pub plan: PlanFacts,
    /// Its add-ons.
    pub addons: Vec<AddonFacts>,
}

/// Everything about a subscriber that entitlement depends on, except usage. This is what the
/// cache keeps: facts, never derived state, so countdowns are never frozen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Facts {
    /// The subscriber.
    pub subscriber: Subscriber,
    /// Its subscriptions that haven't been ended (whatever their derived state).
    pub subscriptions: Vec<SubscriptionFacts>,
    /// Its feature overrides (active or not).
    pub overrides: Vec<FeatureOverride>,
    /// Its feature trials.
    pub feature_trials: Vec<FeatureTrial>,
    /// The trial scopes it has used.
    pub used_trial_scopes: Vec<String>,
    /// The configured fallback plan for its type, used while no subscription is entitled.
    pub fallback: Option<PlanFacts>,
}

impl Facts {
    /// Facts for a subscriber with nothing.
    #[must_use]
    pub fn empty(subscriber: Subscriber) -> Self {
        Self {
            subscriber,
            subscriptions: Vec::new(),
            overrides: Vec::new(),
            feature_trials: Vec::new(),
            used_trial_scopes: Vec::new(),
            fallback: None,
        }
    }

    /// Each subscription with its derived state at `now`.
    #[must_use]
    pub fn derived(&self, now: Timestamp) -> Vec<(&SubscriptionFacts, Derived)> {
        self.subscriptions
            .iter()
            .map(|facts| (facts, lifecycle::derive(&facts.subscription, now)))
            .collect()
    }
}

/// Why a feature is denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Reason {
    /// No feature has this key.
    UnknownFeature,
    /// An override turned it off for this subscriber.
    Disabled,
    /// The subscriber's plan doesn't include it.
    NotInPlan,
    /// The subscriber has no subscription.
    NoSubscription,
    /// A subscription would grant it, but it is suspended, paused or expired.
    SubscriptionInactive,
    /// The limit is used up.
    QuotaExceeded,
}

impl Reason {
    /// The snake-case code.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownFeature => "unknown_feature",
            Self::Disabled => "disabled",
            Self::NotInPlan => "not_in_plan",
            Self::NoSubscription => "no_subscription",
            Self::SubscriptionInactive => "subscription_inactive",
            Self::QuotaExceeded => "quota_exceeded",
        }
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What grants a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Source {
    /// The feature is always available.
    Always,
    /// A subscription's plan.
    Plan,
    /// An add-on.
    Addon,
    /// Granted with every plan.
    EveryPlan,
    /// The fallback plan.
    Fallback,
    /// A per-subscriber override.
    Override,
    /// A feature trial.
    Trial,
}

/// A granted feature, before usage is applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Grant {
    /// The main source.
    pub source: Source,
    /// The limit; `None` is unlimited.
    pub limit: Option<i64>,
    /// When usage resets.
    pub reset_period: ResetPeriod,
    /// What happens at the limit.
    pub overage: Overage,
    /// The price of one unit over the limit.
    pub unit_price: Option<i64>,
    /// The subscription that grants it (its period is the billing cycle).
    pub subscription_id: Option<i64>,
    /// The granting subscription's period, for `billing_cycle` resets.
    pub cycle: Option<(Timestamp, Option<Timestamp>)>,
    /// The feature trial it runs on, when that is the only source (uses count against it).
    pub trial_id: Option<i64>,
    /// The trial's uses so far.
    pub trial_uses: i64,
    /// When the trial ends.
    pub trial_ends_at: Option<Timestamp>,
}

/// A denied feature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Denial {
    /// Why.
    pub reason: Reason,
}

/// What [`resolve`] decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Resolution {
    /// Granted.
    Granted(Grant),
    /// Denied.
    Denied(Denial),
}

/// Decide whether `feature_key` is granted to the subscriber of `facts` at `now`.
#[must_use]
pub fn resolve(
    registry: &Registry,
    facts: &Facts,
    feature_key: &str,
    now: Timestamp,
) -> Resolution {
    let deny = |reason| Resolution::Denied(Denial { reason });
    let Some(feature) = registry.get(feature_key) else {
        return deny(Reason::UnknownFeature);
    };
    let overrides: Vec<&FeatureOverride> = facts
        .overrides
        .iter()
        .filter(|o| o.feature_id == feature.id && o.is_active(now))
        .collect();
    if overrides.iter().any(|o| o.mode == OverrideMode::Disable) {
        return deny(Reason::Disabled);
    }
    let defaults = |source, limit| Grant {
        source,
        limit,
        reset_period: feature.reset_period,
        overage: feature.overage,
        unit_price: None,
        subscription_id: None,
        cycle: None,
        trial_id: None,
        trial_uses: 0,
        trial_ends_at: None,
    };
    if feature.always_available {
        return Resolution::Granted(defaults(Source::Always, None));
    }

    let derived = facts.derived(now);
    let entitled: Vec<&SubscriptionFacts> = derived
        .iter()
        .filter(|(_, state)| state.entitled)
        .map(|(facts, _)| *facts)
        .collect();

    let mut grant: Option<Grant> = None;
    let add = |grant: &mut Option<Grant>,
               source: Source,
               limit: Option<i64>,
               settings: Option<&PlanFeature>,
               sub: Option<&Subscription>| {
        match grant {
            None => {
                let mut fresh = defaults(source, limit);
                if let Some(settings) = settings {
                    fresh.reset_period = settings.reset_period.unwrap_or(feature.reset_period);
                    fresh.overage = settings.overage.unwrap_or(feature.overage);
                    fresh.unit_price = settings.unit_price;
                }
                if let Some(sub) = sub {
                    fresh.subscription_id = Some(sub.id);
                    fresh.cycle = Some((sub.period_start, sub.period_end));
                }
                *grant = Some(fresh);
            }
            Some(existing) => {
                existing.limit = sum_limits(existing.limit, limit);
                if existing.unit_price.is_none() {
                    existing.unit_price = settings.and_then(|s| s.unit_price);
                }
            }
        }
    };

    for subscription in &entitled {
        if let Some(settings) = subscription.plan.feature(feature.id).filter(|s| s.enabled) {
            add(
                &mut grant,
                Source::Plan,
                settings.limit,
                Some(settings),
                Some(&subscription.subscription),
            );
        } else if feature.every_plan {
            add(
                &mut grant,
                Source::EveryPlan,
                None,
                None,
                Some(&subscription.subscription),
            );
        }
        for addon in &subscription.addons {
            if let Some(settings) = addon.plan.feature(feature.id).filter(|s| s.enabled) {
                let limit = settings
                    .limit
                    .map(|limit| limit.saturating_mul(addon.addon.quantity.max(0)));
                add(
                    &mut grant,
                    Source::Addon,
                    limit,
                    Some(settings),
                    Some(&subscription.subscription),
                );
            }
        }
    }
    if entitled.is_empty()
        && let Some(fallback) = &facts.fallback
    {
        if let Some(settings) = fallback.feature(feature.id).filter(|s| s.enabled) {
            add(
                &mut grant,
                Source::Fallback,
                settings.limit,
                Some(settings),
                None,
            );
        } else if feature.every_plan {
            add(&mut grant, Source::Fallback, None, None, None);
        }
    }

    if grant.is_none()
        && let Some(trial) = facts
            .feature_trials
            .iter()
            .find(|t| t.feature_id == feature.id && t.is_active(now))
    {
        let mut fresh = defaults(Source::Trial, trial.uses_limit);
        fresh.trial_id = Some(trial.id);
        fresh.trial_uses = trial.uses;
        fresh.trial_ends_at = trial.ends_at;
        // A trial counts its own uses; it never bills.
        fresh.reset_period = ResetPeriod::Never;
        fresh.overage = Overage::Block;
        grant = Some(fresh);
    }

    for o in &overrides {
        match (o.mode, grant.as_mut()) {
            (OverrideMode::Disable, _) => {}
            (OverrideMode::Enable, Some(_)) => {}
            (OverrideMode::Enable, None) => grant = Some(defaults(Source::Override, o.value)),
            (OverrideMode::Add, Some(existing)) => {
                existing.limit = existing
                    .limit
                    .map(|l| l.saturating_add(o.value.unwrap_or(0)));
            }
            (OverrideMode::Add | OverrideMode::Set, None) => {
                grant = Some(defaults(Source::Override, Some(o.value.unwrap_or(0))));
            }
            (OverrideMode::Set, Some(existing)) => existing.limit = Some(o.value.unwrap_or(0)),
            (OverrideMode::Unlimited, Some(existing)) => existing.limit = None,
            (OverrideMode::Unlimited, None) => grant = Some(defaults(Source::Override, None)),
        }
    }
    // A limit only applies to quantified features.
    if let Some(grant) = &mut grant
        && feature.kind == FeatureKind::Boolean
    {
        grant.limit = None;
    }

    match grant {
        Some(grant) => Resolution::Granted(grant),
        None => {
            let inactive_would_grant = derived.iter().any(|(sub, state)| {
                !state.entitled
                    && (feature.every_plan
                        || sub.plan.feature(feature.id).is_some_and(|f| f.enabled)
                        || sub
                            .addons
                            .iter()
                            .any(|a| a.plan.feature(feature.id).is_some_and(|f| f.enabled)))
            });
            if inactive_would_grant {
                deny(Reason::SubscriptionInactive)
            } else if facts.subscriptions.is_empty() && facts.fallback.is_none() {
                deny(Reason::NoSubscription)
            } else {
                deny(Reason::NotInPlan)
            }
        }
    }
}

fn sum_limits(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        _ => None,
    }
}

/// The display policy for `feature` for this subscriber: an active override's, then the first
/// plan setting that names one, then the feature's.
#[must_use]
pub fn display_for(feature: &Feature, facts: &Facts, now: Timestamp) -> Display {
    facts
        .overrides
        .iter()
        .filter(|o| o.feature_id == feature.id && o.is_active(now))
        .find_map(|o| o.display)
        .or_else(|| {
            facts
                .subscriptions
                .iter()
                .find_map(|s| s.plan.feature(feature.id).and_then(|f| f.display))
        })
        .unwrap_or(feature.display)
}

/// A suggested plan to unlock a feature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Upsell {
    /// The plan's key.
    pub plan: String,
    /// The plan family.
    pub family: String,
    /// The plan's name per language.
    pub name: crate::model::Translations,
    /// Its cheapest price in minor units, when it has one.
    pub amount: Option<i64>,
    /// That price's currency.
    pub currency: Option<String>,
    /// Whether the subscriber can still start a trial of it.
    pub trial_available: bool,
    /// The trial's length.
    pub trial_days: Option<u32>,
}

/// Whether a feature trial can be started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TrialOffer {
    /// Whether it can be started now.
    pub available: bool,
    /// Its length in days.
    pub days: Option<u32>,
    /// Its number of uses.
    pub uses: Option<i64>,
}

/// The answer to "can this subscriber use this feature", as the frontend receives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Decision {
    /// The feature key.
    pub feature: String,
    /// Whether it may be used now (for the amount asked about).
    pub allowed: bool,
    /// Why not, when denied.
    pub reason: Option<Reason>,
    /// What grants it, when granted.
    pub source: Option<Source>,
    /// The feature's kind.
    pub kind: FeatureKind,
    /// How to show it when not allowed.
    pub display: Display,
    /// Whether the UI should show it at all.
    pub visible: bool,
    /// The limit; `None` with `unlimited` for no limit.
    pub limit: Option<i64>,
    /// Whether there is no limit.
    pub unlimited: bool,
    /// Used in the current window.
    pub used: Option<i64>,
    /// Left in the current window.
    pub remaining: Option<i64>,
    /// Whether usage is over the limit (soft and billed overage).
    pub over: bool,
    /// When usage resets.
    pub resets_at: Option<Timestamp>,
    /// Whether it runs on a feature trial.
    pub on_trial: bool,
    /// When that trial ends.
    pub trial_ends_at: Option<Timestamp>,
    /// A plan that would unlock it.
    pub upsell: Option<Upsell>,
    /// Whether a feature trial can be started.
    pub trial: TrialOffer,
}

impl Decision {
    /// A decision from a resolution, with `used` usage in the window ending at `resets_at`, for
    /// `amount` more units.
    #[must_use]
    pub fn from_resolution(
        feature: &Feature,
        resolution: &Resolution,
        display: Display,
        used: i64,
        resets_at: Option<Timestamp>,
        amount: i64,
    ) -> Self {
        let mut decision = Self {
            feature: feature.key.clone(),
            allowed: false,
            reason: None,
            source: None,
            kind: feature.kind,
            display,
            visible: display != Display::Hidden,
            limit: None,
            unlimited: false,
            used: None,
            remaining: None,
            over: false,
            resets_at: None,
            on_trial: false,
            trial_ends_at: None,
            upsell: None,
            trial: TrialOffer::default(),
        };
        match resolution {
            Resolution::Denied(denial) => {
                decision.reason = Some(denial.reason);
            }
            Resolution::Granted(grant) => {
                decision.source = Some(grant.source);
                decision.on_trial = grant.source == Source::Trial;
                decision.trial_ends_at = grant.trial_ends_at;
                decision.visible = true;
                if feature.kind == FeatureKind::Boolean {
                    decision.allowed = true;
                    decision.unlimited = true;
                    return decision;
                }
                let used = if grant.trial_id.is_some() {
                    grant.trial_uses
                } else {
                    used
                };
                decision.used = Some(used);
                decision.resets_at = if grant.trial_id.is_some() {
                    None
                } else {
                    resets_at
                };
                match grant.limit {
                    None => {
                        decision.unlimited = true;
                        decision.allowed = true;
                    }
                    Some(limit) => {
                        decision.limit = Some(limit);
                        decision.remaining = Some((limit - used).max(0));
                        decision.over = used > limit;
                        let fits = used.saturating_add(amount.max(0)) <= limit;
                        let metered = feature.kind == FeatureKind::Metered;
                        if fits || metered || grant.overage != Overage::Block {
                            decision.allowed = true;
                        } else {
                            decision.reason = Some(Reason::QuotaExceeded);
                        }
                    }
                }
            }
        }
        decision
    }
}

/// The thresholds (percent of `limit`) that `before → after` crosses and that aren't in `notified`
/// (a bitmask over `thresholds`' positions). Returns the crossed percentages and the new mask.
#[must_use]
pub fn crossed_thresholds(
    thresholds: &[u8],
    limit: i64,
    before: i64,
    after: i64,
    notified: i64,
) -> (Vec<u8>, i64) {
    let mut crossed = Vec::new();
    let mut mask = notified;
    if limit <= 0 {
        return (crossed, mask);
    }
    for (position, percent) in thresholds.iter().enumerate().take(62) {
        let bit = 1_i64 << position;
        if mask & bit != 0 {
            continue;
        }
        let product = i128::from(limit) * i128::from(*percent);
        let mark = (product + 99) / 100;
        if i128::from(after) >= mark && i128::from(after) > i128::from(before).min(mark - 1) {
            crossed.push(*percent);
            mask |= bit;
        }
    }
    (crossed, mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PlanKind, Status, TrialEndBehavior};

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn now() -> Timestamp {
        at("2026-06-15T00:00:00Z")
    }

    fn feature(id: i64, key: &str, kind: FeatureKind) -> Feature {
        Feature {
            id,
            key: key.into(),
            name: crate::model::tr("en", key),
            description: Default::default(),
            kind,
            unit: None,
            reset_period: ResetPeriod::Monthly,
            overage: Overage::Block,
            thresholds: vec![80, 100],
            display: Display::LockedTeaser,
            upsell_plan: None,
            always_available: false,
            every_plan: false,
            trial_days: None,
            trial_uses: None,
            sort_order: 0,
            metadata: serde_json::Value::Null,
        }
    }

    fn plan(id: i64, key: &str) -> Plan {
        Plan {
            id,
            key: key.into(),
            family: key.into(),
            version: 1,
            is_latest: true,
            kind: PlanKind::Plan,
            category_id: None,
            name: crate::model::tr("en", key),
            description: Default::default(),
            is_active: true,
            is_public: true,
            is_featured: false,
            sort_order: 0,
            subscriber_types: vec!["tenant".into()],
            all_audiences: true,
            audiences: vec![],
            owner: None,
            trial_days: None,
            trial_scope: None,
            trial_end_behavior: TrialEndBehavior::Grace,
            grace_days: None,
            actions: vec![],
            metadata: serde_json::Value::Null,
        }
    }

    fn pf(plan_id: i64, feature_id: i64, limit: Option<i64>) -> PlanFeature {
        PlanFeature {
            plan_id,
            feature_id,
            enabled: true,
            limit,
            reset_period: None,
            overage: None,
            display: None,
            unit_price: None,
        }
    }

    fn subscription(id: i64, plan_id: i64, end: &str) -> Subscription {
        Subscription {
            id,
            subscriber: Subscriber::new("tenant", 1),
            slot: "default".into(),
            plan_id,
            price_id: None,
            quantity: 1,
            status: Status::Active,
            trial_ends_at: None,
            trial_end_behavior: TrialEndBehavior::Grace,
            started_at: at("2026-06-01T00:00:00Z"),
            period_start: at("2026-06-01T00:00:00Z"),
            period_end: Some(at(end)),
            grace_days: 5,
            suspend_days: 10,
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

    fn registry() -> Registry {
        let mut always = feature(3, "billing", FeatureKind::Boolean);
        always.always_available = true;
        let mut settings = feature(4, "settings", FeatureKind::Boolean);
        settings.every_plan = true;
        Registry::new([
            feature(1, "store", FeatureKind::Boolean),
            feature(2, "ai_credits", FeatureKind::Consumable),
            always,
            settings,
            feature(5, "max_students", FeatureKind::Limit),
        ])
    }

    fn facts_with(subscriptions: Vec<SubscriptionFacts>) -> Facts {
        Facts {
            subscriptions,
            ..Facts::empty(Subscriber::new("tenant", 1))
        }
    }

    fn pro(end: &str) -> SubscriptionFacts {
        SubscriptionFacts {
            subscription: subscription(10, 1, end),
            plan: PlanFacts {
                plan: plan(1, "pro"),
                features: vec![pf(1, 1, None), pf(1, 2, Some(100)), pf(1, 5, Some(500))],
            },
            addons: vec![],
        }
    }

    fn granted(resolution: Resolution) -> Grant {
        match resolution {
            Resolution::Granted(grant) => grant,
            Resolution::Denied(denial) => panic!("denied: {:?}", denial.reason),
        }
    }

    fn denied(resolution: Resolution) -> Reason {
        match resolution {
            Resolution::Denied(denial) => denial.reason,
            Resolution::Granted(grant) => panic!("granted: {grant:?}"),
        }
    }

    #[test]
    fn fails_closed() {
        let registry = registry();
        let empty = Facts::empty(Subscriber::new("tenant", 1));
        assert_eq!(
            denied(resolve(&registry, &empty, "nope", now())),
            Reason::UnknownFeature
        );
        assert_eq!(
            denied(resolve(&registry, &empty, "store", now())),
            Reason::NoSubscription
        );
        // A feature the plan doesn't list is denied, never allowed by default (invariant I3).
        let facts = facts_with(vec![SubscriptionFacts {
            plan: PlanFacts {
                plan: plan(1, "basic"),
                features: vec![],
            },
            ..pro("2026-07-01T00:00:00Z")
        }]);
        assert_eq!(
            denied(resolve(&registry, &facts, "store", now())),
            Reason::NotInPlan
        );
    }

    #[test]
    fn plans_grant_and_lapsed_subscriptions_dont() {
        let registry = registry();
        let facts = facts_with(vec![pro("2026-07-01T00:00:00Z")]);
        let grant = granted(resolve(&registry, &facts, "ai_credits", now()));
        assert_eq!(grant.source, Source::Plan);
        assert_eq!(grant.limit, Some(100));
        assert_eq!(grant.subscription_id, Some(10));

        // In grace: still granted (invariant I6: grace keeps the plan).
        let grace = facts_with(vec![pro("2026-06-12T00:00:00Z")]);
        assert!(matches!(
            resolve(&registry, &grace, "store", now()),
            Resolution::Granted(_)
        ));
        // Suspended after grace: inactive.
        let suspended = facts_with(vec![pro("2026-06-01T00:00:00Z")]);
        assert_eq!(
            denied(resolve(&registry, &suspended, "store", now())),
            Reason::SubscriptionInactive
        );
        // Always-available features survive any state (invariant I5).
        assert_eq!(
            granted(resolve(&registry, &suspended, "billing", now())).source,
            Source::Always
        );
        let empty = Facts::empty(Subscriber::new("tenant", 1));
        assert!(matches!(
            resolve(&registry, &empty, "billing", now()),
            Resolution::Granted(_)
        ));
        // Every-plan features need an entitled subscription.
        assert_eq!(
            granted(resolve(&registry, &facts, "settings", now())).source,
            Source::EveryPlan
        );
        assert_eq!(
            denied(resolve(&registry, &suspended, "settings", now())),
            Reason::SubscriptionInactive
        );
    }

    #[test]
    fn addons_and_overrides_compose_limits() {
        let registry = registry();
        let mut facts = facts_with(vec![pro("2026-07-01T00:00:00Z")]);
        facts.subscriptions[0].addons.push(AddonFacts {
            addon: SubscriptionAddon {
                id: 1,
                subscription_id: 10,
                plan_id: 2,
                price_id: None,
                quantity: 3,
            },
            plan: PlanFacts {
                plan: plan(2, "extra-credits"),
                features: vec![pf(2, 2, Some(50))],
            },
        });
        assert_eq!(
            granted(resolve(&registry, &facts, "ai_credits", now())).limit,
            Some(250)
        );

        let mut o = FeatureOverride {
            id: 1,
            subscriber: facts.subscriber.clone(),
            feature_id: 2,
            mode: OverrideMode::Add,
            value: Some(10),
            display: None,
            starts_at: None,
            ends_at: Some(at("2026-07-01T00:00:00Z")),
            reason: None,
            source: "manual".into(),
        };
        facts.overrides.push(o.clone());
        assert_eq!(
            granted(resolve(&registry, &facts, "ai_credits", now())).limit,
            Some(260)
        );
        // Expired overrides are ignored.
        assert_eq!(
            granted(resolve(
                &registry,
                &facts,
                "ai_credits",
                at("2026-07-02T00:00:00Z")
            ))
            .limit,
            // the subscription is in grace then; the add-on still applies
            Some(250)
        );
        o.id = 2;
        o.mode = OverrideMode::Unlimited;
        facts.overrides.push(o.clone());
        assert_eq!(
            granted(resolve(&registry, &facts, "ai_credits", now())).limit,
            None
        );
        o.id = 3;
        o.mode = OverrideMode::Disable;
        facts.overrides.push(o);
        assert_eq!(
            denied(resolve(&registry, &facts, "ai_credits", now())),
            Reason::Disabled
        );
    }

    #[test]
    fn overrides_alone_and_feature_trials() {
        let registry = registry();
        let mut facts = Facts::empty(Subscriber::new("tenant", 1));
        facts.overrides.push(FeatureOverride {
            id: 1,
            subscriber: facts.subscriber.clone(),
            feature_id: 1,
            mode: OverrideMode::Enable,
            value: None,
            display: None,
            starts_at: None,
            ends_at: None,
            reason: Some("partner".into()),
            source: "manual".into(),
        });
        assert_eq!(
            granted(resolve(&registry, &facts, "store", now())).source,
            Source::Override
        );

        facts.feature_trials.push(FeatureTrial {
            id: 7,
            subscriber: facts.subscriber.clone(),
            feature_id: 2,
            started_at: at("2026-06-10T00:00:00Z"),
            ends_at: Some(at("2026-06-20T00:00:00Z")),
            uses_limit: Some(5),
            uses: 2,
        });
        let trial = granted(resolve(&registry, &facts, "ai_credits", now()));
        assert_eq!(trial.source, Source::Trial);
        assert_eq!(trial.trial_id, Some(7));
        assert_eq!(trial.limit, Some(5));
        assert_eq!(trial.trial_uses, 2);
        assert_eq!(
            denied(resolve(
                &registry,
                &facts,
                "ai_credits",
                at("2026-06-21T00:00:00Z")
            )),
            Reason::NoSubscription
        );
    }

    #[test]
    fn fallback_plans_apply_only_without_an_entitled_subscription() {
        let registry = registry();
        let mut facts = Facts::empty(Subscriber::new("tenant", 1));
        facts.fallback = Some(PlanFacts {
            plan: plan(9, "free"),
            features: vec![pf(9, 2, Some(5))],
        });
        let grant = granted(resolve(&registry, &facts, "ai_credits", now()));
        assert_eq!((grant.source, grant.limit), (Source::Fallback, Some(5)));
        assert_eq!(
            denied(resolve(&registry, &facts, "store", now())),
            Reason::NotInPlan
        );
        facts.subscriptions.push(pro("2026-07-01T00:00:00Z"));
        assert_eq!(
            granted(resolve(&registry, &facts, "ai_credits", now())).limit,
            Some(100)
        );
    }

    #[test]
    fn decisions_apply_usage() {
        let registry = registry();
        let facts = facts_with(vec![pro("2026-07-01T00:00:00Z")]);
        let feature = registry.get("ai_credits").unwrap();
        let resolution = resolve(&registry, &facts, "ai_credits", now());
        let resets = Some(at("2026-07-01T00:00:00Z"));
        let ok =
            Decision::from_resolution(feature, &resolution, Display::LockedTeaser, 99, resets, 1);
        assert!(ok.allowed);
        assert_eq!(
            (ok.limit, ok.used, ok.remaining),
            (Some(100), Some(99), Some(1))
        );
        let over =
            Decision::from_resolution(feature, &resolution, Display::LockedTeaser, 100, resets, 1);
        assert!(!over.allowed);
        assert_eq!(over.reason, Some(Reason::QuotaExceeded));
        assert!(over.visible);

        let store = registry.get("store").unwrap();
        let denied = Decision::from_resolution(
            store,
            &Resolution::Denied(Denial {
                reason: Reason::NotInPlan,
            }),
            Display::Hidden,
            0,
            None,
            1,
        );
        assert!(!denied.allowed && !denied.visible);
        // Display never grants (invariant I14).
        let teaser = Decision::from_resolution(
            store,
            &Resolution::Denied(Denial {
                reason: Reason::NotInPlan,
            }),
            Display::LockedTeaser,
            0,
            None,
            1,
        );
        assert!(!teaser.allowed && teaser.visible);
    }

    #[test]
    fn soft_and_billed_overage_allow() {
        let registry = registry();
        let mut facts = facts_with(vec![pro("2026-07-01T00:00:00Z")]);
        facts.subscriptions[0].plan.features[2].overage = Some(Overage::AllowAndBill);
        facts.subscriptions[0].plan.features[2].unit_price = Some(300);
        let feature = registry.get("max_students").unwrap();
        let resolution = resolve(&registry, &facts, "max_students", now());
        assert_eq!(granted(resolution.clone()).unit_price, Some(300));
        let decision =
            Decision::from_resolution(feature, &resolution, Display::Hidden, 650, None, 1);
        assert!(decision.allowed && decision.over);
        assert_eq!(decision.remaining, Some(0));
    }

    #[test]
    fn display_precedence() {
        let registry = registry();
        let store = registry.get("store").unwrap();
        let mut facts = facts_with(vec![pro("2026-07-01T00:00:00Z")]);
        assert_eq!(display_for(store, &facts, now()), Display::LockedTeaser);
        facts.subscriptions[0].plan.features[0].display = Some(Display::Hidden);
        assert_eq!(display_for(store, &facts, now()), Display::Hidden);
        facts.overrides.push(FeatureOverride {
            id: 1,
            subscriber: facts.subscriber.clone(),
            feature_id: 1,
            mode: OverrideMode::Add,
            value: Some(0),
            display: Some(Display::VisibleDisabled),
            starts_at: None,
            ends_at: None,
            reason: None,
            source: "manual".into(),
        });
        assert_eq!(display_for(store, &facts, now()), Display::VisibleDisabled);
    }

    #[test]
    fn thresholds_fire_once() {
        let (crossed, mask) = crossed_thresholds(&[80, 100], 100, 70, 85, 0);
        assert_eq!(crossed, vec![80]);
        let (crossed, mask) = crossed_thresholds(&[80, 100], 100, 85, 90, mask);
        assert!(crossed.is_empty());
        let (crossed, mask) = crossed_thresholds(&[80, 100], 100, 90, 120, mask);
        assert_eq!(crossed, vec![100]);
        assert_eq!(mask, 0b11);
        let (crossed, _) = crossed_thresholds(&[80, 100], 100, 0, 100, 0);
        assert_eq!(crossed, vec![80, 100]);
        assert!(crossed_thresholds(&[80], 0, 0, 10, 0).0.is_empty());
    }
}
