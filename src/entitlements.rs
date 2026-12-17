//! Entitlement checks, atomic consumption, overrides, feature trials and the snapshot
//! (requirements R15–R17, R20, R30–R35).

use std::collections::BTreeMap;

use laravel::db::Connection;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::entitlement::{
    Decision, Facts, Grant, Reason, Resolution, TrialOffer, Upsell, crossed_thresholds,
    display_for, resolve,
};
use crate::error::{Result, SubscriptionError};
use crate::events::EventKind;
use crate::lifecycle::Derived;
use crate::model::{
    Display, Feature, FeatureKind, FeatureOverride, FeatureTrial, Overage, OverrideMode, Plan,
    PlanKind, Status,
};
use crate::period::{Window, add_days, window};
use crate::service::{Catalog, SubscriberRows, Subscriptions};
use crate::subscriber::Subscriber;

/// A per-subscriber override of a feature (requirement R17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OverrideGrant {
    /// How it changes the feature.
    pub mode: OverrideMode,
    /// The amount for `add` and `set`.
    pub value: Option<i64>,
    /// The display policy while it is active.
    pub display: Option<Display>,
    /// When it starts; `None` is now.
    pub starts_at: Option<Timestamp>,
    /// When it ends; `None` never.
    pub ends_at: Option<Timestamp>,
    /// Length in days from the start (used when `ends_at` is not set).
    pub days: Option<u32>,
    /// Why, for the audit trail.
    pub reason: Option<String>,
    /// Where it comes from (`manual`, `support`, `promo`).
    pub source: String,
}

impl OverrideGrant {
    fn mode(mode: OverrideMode, value: Option<i64>) -> Self {
        Self {
            mode,
            value,
            display: None,
            starts_at: None,
            ends_at: None,
            days: None,
            reason: None,
            source: "manual".into(),
        }
    }

    /// Turn the feature on (with the feature's or plan's limit, unlimited when none).
    #[must_use]
    pub fn enable() -> Self {
        Self::mode(OverrideMode::Enable, None)
    }

    /// Turn the feature off whatever the plan says.
    #[must_use]
    pub fn disable() -> Self {
        Self::mode(OverrideMode::Disable, None)
    }

    /// Raise the limit by `amount`.
    #[must_use]
    pub fn add(amount: i64) -> Self {
        Self::mode(OverrideMode::Add, Some(amount))
    }

    /// Set the limit to `limit`.
    #[must_use]
    pub fn set(limit: i64) -> Self {
        Self::mode(OverrideMode::Set, Some(limit.max(0)))
    }

    /// Remove the limit.
    #[must_use]
    pub fn unlimited() -> Self {
        Self::mode(OverrideMode::Unlimited, None)
    }

    /// End at an instant.
    #[must_use]
    pub fn until(mut self, at: Timestamp) -> Self {
        self.ends_at = Some(at);
        self
    }

    /// Last `days` days.
    #[must_use]
    pub fn for_days(mut self, days: u32) -> Self {
        self.days = Some(days);
        self
    }

    /// Start at an instant.
    #[must_use]
    pub fn starting(mut self, at: Timestamp) -> Self {
        self.starts_at = Some(at);
        self
    }

    /// The display policy while active.
    #[must_use]
    pub fn display(mut self, display: Display) -> Self {
        self.display = Some(display);
        self
    }

    /// Why.
    #[must_use]
    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// Where it comes from.
    #[must_use]
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }
}

/// One subscription in a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SnapshotSubscription {
    /// The row id.
    pub id: i64,
    /// The slot.
    pub slot: String,
    /// The plan version key.
    pub plan: String,
    /// The plan family.
    pub family: String,
    /// The plan name in the configured locale.
    pub plan_name: String,
    /// The quantity.
    pub quantity: i64,
    /// Whether it was granted without payment.
    pub comped: bool,
    /// The state now.
    pub lifecycle: Derived,
}

/// Everything a frontend needs to render locks, upsells and lifecycle banners (requirement R35).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Snapshot {
    /// The subscriber.
    pub subscriber: Subscriber,
    /// Its current subscriptions.
    pub subscriptions: Vec<SnapshotSubscription>,
    /// The default slot's lifecycle (`status`, `trial_days_remaining`, `grace_days_remaining`, …),
    /// `None` without a subscription there.
    pub lifecycle: Option<Derived>,
    /// Every feature that is granted or not hidden, with its decision.
    pub features: BTreeMap<String, Decision>,
    /// The granted feature keys (the flat list an admin SPA reads).
    pub enabled_features: Vec<String>,
    /// `{key: true}` for every granted feature (the map a student SPA reads).
    pub feature_map: BTreeMap<String, bool>,
}

impl Subscriptions {
    pub(crate) async fn facts_for(
        &self,
        subscriber: &Subscriber,
    ) -> Result<(Catalog, SubscriberRows, Facts)> {
        let catalog = self.catalog().await?;
        let rows = self.rows(subscriber).await?;
        let facts = self.facts(&catalog, subscriber, &rows);
        Ok((catalog, rows, facts))
    }

    /// The usage window and current usage of a granted, quantified feature.
    async fn measured(
        &self,
        connection: &Connection,
        feature: &Feature,
        grant: &Grant,
        subscriber: &Subscriber,
        now: Timestamp,
    ) -> Result<(Window, i64)> {
        let window = window(
            grant.reset_period,
            now,
            &self.effective_config().timezone,
            grant.cycle,
        )?;
        let used = match self.meter(&feature.key) {
            Some(meter) => meter.measure(subscriber, &window).await?,
            None => {
                self.store()
                    .usage(connection, subscriber, feature.id, &window.key)
                    .await?
                    .0
            }
        };
        Ok((window, used))
    }

    /// A decision for `amount` more units at `now`, with the upsell and trial offer when denied.
    pub(crate) async fn decide(
        &self,
        connection: &Connection,
        catalog: &Catalog,
        facts: &Facts,
        feature_key: &str,
        amount: i64,
        now: Timestamp,
    ) -> Result<Decision> {
        let registry = catalog.registry();
        let resolution = resolve(&registry, facts, feature_key, now);
        let Some(feature) = catalog.feature(feature_key) else {
            return Ok(unknown(feature_key));
        };
        let display = display_for(feature, facts, now);
        let (used, resets_at) = match &resolution {
            Resolution::Granted(grant)
                if feature.kind.is_quantified() && grant.trial_id.is_none() =>
            {
                let (window, used) = self
                    .measured(connection, feature, grant, &facts.subscriber, now)
                    .await?;
                (used, window.end)
            }
            _ => (0, None),
        };
        let mut decision =
            Decision::from_resolution(feature, &resolution, display, used, resets_at, amount);
        if !decision.allowed {
            decision.upsell = self.upsell(catalog, feature, facts).await;
            decision.trial = TrialOffer {
                available: feature.has_trial()
                    && self.effective_config().trials_enabled
                    && !facts
                        .feature_trials
                        .iter()
                        .any(|t| t.feature_id == feature.id)
                    && decision.reason != Some(Reason::Disabled),
                days: feature.trial_days,
                uses: feature.trial_uses,
            };
        }
        Ok(decision)
    }

    /// The plan to suggest for a feature: the feature's configured plan, else the cheapest plan
    /// offered to the subscriber that includes it (requirement R15).
    async fn upsell(&self, catalog: &Catalog, feature: &Feature, facts: &Facts) -> Option<Upsell> {
        let audiences = self.audiences_of(&facts.subscriber).await;
        let held: Vec<i64> = facts
            .subscriptions
            .iter()
            .map(|s| s.subscription.plan_id)
            .collect();
        let to_upsell = |plan: &Plan| -> Upsell {
            let price = catalog
                .prices_of(plan.id)
                .into_iter()
                .filter(|p| p.active)
                .min_by_key(|p| p.amount);
            let trial_days = self.trial_days_for(plan);
            Upsell {
                plan: plan.key.clone(),
                family: plan.family.clone(),
                name: plan.name.clone(),
                amount: price.map(|p| p.amount),
                currency: price.map(|p| p.currency.clone()),
                trial_available: trial_days.is_some()
                    && !facts
                        .used_trial_scopes
                        .iter()
                        .any(|scope| scope == plan.trial_scope()),
                trial_days,
            }
        };
        if let Some(family) = &feature.upsell_plan
            && let Some(plan) = catalog.latest(family)
        {
            return Some(to_upsell(plan));
        }
        catalog
            .plans
            .iter()
            .filter(|plan| {
                !held.contains(&plan.id)
                    && Self::offered(plan, &facts.subscriber, &audiences, &[], plan.kind, true)
                    && (feature.every_plan && plan.kind == PlanKind::Plan
                        || catalog
                            .plan_facts(plan)
                            .feature(feature.id)
                            .is_some_and(|settings| settings.enabled && settings.limit != Some(0)))
            })
            .min_by_key(|plan| {
                (
                    plan.kind != PlanKind::Plan,
                    catalog
                        .prices_of(plan.id)
                        .into_iter()
                        .filter(|p| p.active)
                        .map(|p| p.amount)
                        .min()
                        .unwrap_or(i64::MAX),
                    plan.sort_order,
                )
            })
            .map(to_upsell)
    }

    /// The decision for one more unit of a feature (requirement R32): allowed or why not, the
    /// display policy, limit, used, remaining, reset time, upsell plan and trial offer.
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read; callers deny on error (invariant I3).
    pub async fn check(&self, subscriber: &Subscriber, feature: &str) -> Result<Decision> {
        self.enter(async move { self.check_amount(subscriber, feature, 1).await })
            .await
    }

    /// The decision for `amount` more units.
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn check_amount(
        &self,
        subscriber: &Subscriber,
        feature: &str,
        amount: i64,
    ) -> Result<Decision> {
        self.enter(async move {
            let (catalog, _, facts) = self.facts_for(subscriber).await?;
            let connection = self.connection().await?;
            self.decide(&connection, &catalog, &facts, feature, amount, Self::now())
                .await
        })
        .await
    }

    /// Whether the subscriber can use one more unit of the feature. Any error denies.
    pub async fn can(&self, subscriber: &Subscriber, feature: &str) -> bool {
        match self.check(subscriber, feature).await {
            Ok(decision) => decision.allowed,
            Err(error) => {
                tracing::warn!(%error, feature, %subscriber, "an entitlement check failed; denying");
                false
            }
        }
    }

    /// What is left of a feature this period: `None` when unlimited, `Some(0)` when not entitled.
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn remaining(&self, subscriber: &Subscriber, feature: &str) -> Result<Option<i64>> {
        self.enter(async move {
            let decision = self.check_amount(subscriber, feature, 0).await?;
            if decision.source.is_none() {
                return Ok(Some(0));
            }
            if decision.unlimited {
                return Ok(None);
            }
            Ok(Some(decision.remaining.unwrap_or(0)))
        })
        .await
    }

    /// The usage of a feature in its current window.
    ///
    /// # Errors
    ///
    /// Fails when the feature is unknown or the database can't be read.
    pub async fn usage(&self, subscriber: &Subscriber, feature: &str) -> Result<i64> {
        self.enter(async move {
            let decision = self.check_amount(subscriber, feature, 0).await?;
            if decision.reason == Some(Reason::UnknownFeature) {
                return Err(SubscriptionError::FeatureNotFound(feature.to_owned()).into());
            }
            Ok(decision.used.unwrap_or(0))
        })
        .await
    }

    /// Use `amount` units of a feature, atomically (requirement R31, invariant I15): with a `block`
    /// limit, the check and the increment are one statement, so concurrent requests can never go
    /// over. An `idempotency_key` makes a retried request count once. Denials are errors
    /// ([`SubscriptionError::NotEntitled`], [`SubscriptionError::QuotaExceeded`]); see
    /// [`try_consume`](Self::try_consume) for a decision instead.
    ///
    /// # Errors
    ///
    /// Fails when denied or the database fails.
    pub async fn consume(
        &self,
        subscriber: &Subscriber,
        feature: &str,
        amount: i64,
        idempotency_key: Option<&str>,
    ) -> Result<Decision> {
        self.enter(async move {
            let decision = self
                .try_consume(subscriber, feature, amount, idempotency_key)
                .await?;
            if decision.allowed {
                return Ok(decision);
            }
            Err(denial_error(&decision, amount).into())
        })
        .await
    }

    /// Like [`consume`](Self::consume), returning the decision (with `allowed = false` and the
    /// reason) instead of an error when denied.
    ///
    /// # Errors
    ///
    /// Fails when the database fails or the feature is measured by a meter.
    pub async fn try_consume(
        &self,
        subscriber: &Subscriber,
        feature_key: &str,
        amount: i64,
        idempotency_key: Option<&str>,
    ) -> Result<Decision> {
        self.enter(async move {
        if amount < 1 {
            return Err(SubscriptionError::Invalid("consume at least 1 unit".into()).into());
        }
        if self.meter(feature_key).is_some() {
            return Err(SubscriptionError::Invalid(format!(
                "`{feature_key}` is measured by a meter; it can't be consumed"
            ))
            .into());
        }
        let (catalog, _, facts) = self.facts_for(subscriber).await?;
        let now = Self::now();
        let registry = catalog.registry();
        let resolution = resolve(&registry, &facts, feature_key, now);
        let Resolution::Granted(grant) = resolution else {
            let connection = self.connection().await?;
            let mut decision = self
                .decide(&connection, &catalog, &facts, feature_key, amount, now)
                .await?;
            // A retry of the request that used the source up (a feature trial's last uses) was
            // already counted: it stays allowed.
            if let (Some(key), Some(feature)) = (idempotency_key, catalog.feature(feature_key))
                && self
                    .store()
                    .usage_record_exists(&connection, subscriber, feature.id, key)
                    .await?
            {
                decision.allowed = true;
                decision.reason = None;
                decision.upsell = None;
            }
            return Ok(decision);
        };
        let feature = catalog
            .feature(feature_key)
            .cloned()
            .ok_or_else(|| SubscriptionError::FeatureNotFound(feature_key.to_owned()))?;
        if !feature.kind.is_quantified() {
            let connection = self.connection().await?;
            return self
                .decide(&connection, &catalog, &facts, feature_key, amount, now)
                .await;
        }
        let consumed = self
            .write_retrying(async |connection, outbox| {
                let store = self.store();
                if let Some(trial_id) = grant.trial_id {
                    // The ledger row first, so a retried request counts once on a trial too.
                    if let Some(key) = idempotency_key
                        && !store
                            .insert_usage_record(connection, subscriber, feature.id, Some(key), amount, "trial", None, now)
                            .await?
                    {
                        return Ok(true);
                    }
                    if !store.use_feature_trial(connection, trial_id, amount).await? {
                        if let Some(key) = idempotency_key {
                            store.delete_usage_record(connection, subscriber, feature.id, key).await?;
                        }
                        return Ok(false);
                    }
                    outbox.touch(subscriber);
                    return Ok(true);
                }
                let window = window(grant.reset_period, now, &self.effective_config().timezone, grant.cycle)?;
                if let Some(key) = idempotency_key
                    && !store
                        .insert_usage_record(connection, subscriber, feature.id, Some(key), amount, &window.key, grant.subscription_id, now)
                        .await?
                {
                    // Already counted: a retried request.
                    return Ok(true);
                }
                store.ensure_usage(connection, subscriber, feature.id, &window, now).await?;
                let blocking = grant.overage == Overage::Block && feature.kind != FeatureKind::Metered;
                let limit = if blocking { grant.limit } else { None };
                if !store
                    .add_usage(connection, subscriber, feature.id, &window.key, amount, limit, now)
                    .await?
                {
                    if let Some(key) = idempotency_key {
                        store.delete_usage_record(connection, subscriber, feature.id, key).await?;
                    }
                    return Ok(false);
                }
                if idempotency_key.is_none() {
                    store
                        .insert_usage_record(connection, subscriber, feature.id, None, amount, &window.key, grant.subscription_id, now)
                        .await?;
                }
                if let Some(limit) = grant.limit
                    && !feature.thresholds.is_empty()
                {
                    let (after, notified) = store.usage(connection, subscriber, feature.id, &window.key).await?;
                    let (crossed, mask) = crossed_thresholds(&feature.thresholds, limit, after - amount, after, notified);
                    if !crossed.is_empty()
                        && store.set_notified(connection, subscriber, feature.id, &window.key, notified, mask).await?
                    {
                        for percent in crossed {
                            self.emit(
                                connection,
                                outbox,
                                EventKind::UsageThresholdReached,
                                subscriber,
                                grant.subscription_id,
                                None,
                                None,
                                json!({"feature": feature.key, "percent": percent, "used": after, "limit": limit, "period": window.key}),
                                None,
                            )
                            .await?;
                        }
                    }
                }
                Ok(true)
            })
            .await?;
        let connection = self.connection().await?;
        let (catalog, _, facts) = if grant.trial_id.is_some() {
            self.facts_from_db(subscriber).await?
        } else {
            (catalog, SubscriberRows::default(), facts)
        };
        let mut decision = self
            .decide(&connection, &catalog, &facts, feature_key, 0, now)
            .await?;
        if !consumed {
            decision.allowed = false;
            decision.reason = Some(Reason::QuotaExceeded);
            if decision.upsell.is_none() {
                decision.upsell = self.upsell(&catalog, &feature, &facts).await;
            }
        } else if !decision.allowed {
            // The units were taken, and that used up the source (a feature trial's last uses):
            // this request is allowed, the next one won't be.
            let used = grant.trial_uses.saturating_add(amount);
            decision.allowed = true;
            decision.reason = None;
            decision.source = Some(grant.source);
            decision.on_trial = grant.trial_id.is_some();
            decision.trial_ends_at = grant.trial_ends_at;
            decision.limit = grant.limit;
            decision.unlimited = grant.limit.is_none();
            decision.used = Some(used);
            decision.remaining = grant.limit.map(|limit| (limit - used).max(0));
            decision.upsell = None;
        }
        Ok(decision)
    })
        .await
    }

    async fn facts_from_db(
        &self,
        subscriber: &Subscriber,
    ) -> Result<(Catalog, SubscriberRows, Facts)> {
        let catalog = self.catalog().await?;
        let rows = self.load_rows(subscriber).await?;
        let facts = self.facts(&catalog, subscriber, &rows);
        Ok((catalog, rows, facts))
    }

    /// Give back `amount` units used this period (a canceled message, a deleted upload). Usage
    /// never goes below zero.
    ///
    /// # Errors
    ///
    /// Fails when the feature is unknown or the database fails.
    pub async fn release(
        &self,
        subscriber: &Subscriber,
        feature_key: &str,
        amount: i64,
    ) -> Result<()> {
        self.enter(async move {
            let (catalog, _, facts) = self.facts_for(subscriber).await?;
            let feature = catalog
                .feature(feature_key)
                .cloned()
                .ok_or_else(|| SubscriptionError::FeatureNotFound(feature_key.to_owned()))?;
            let now = Self::now();
            let (reset, cycle) = match resolve(&catalog.registry(), &facts, feature_key, now) {
                Resolution::Granted(grant) => (grant.reset_period, grant.cycle),
                Resolution::Denied(_) => (feature.reset_period, None),
            };
            let window = window(reset, now, &self.effective_config().timezone, cycle)?;
            self.write_retrying(async |connection, _outbox| {
                let (used, _) = self
                    .store()
                    .usage(connection, subscriber, feature.id, &window.key)
                    .await?;
                let give_back = amount.clamp(0, used);
                if give_back > 0 {
                    self.store()
                        .add_usage(
                            connection,
                            subscriber,
                            feature.id,
                            &window.key,
                            -give_back,
                            None,
                            now,
                        )
                        .await?;
                }
                Ok(())
            })
            .await
        })
        .await
    }

    /// Set the measured value of a feature for its current window (students enrolled, bytes
    /// stored) — for `limit` features the application counts itself.
    ///
    /// # Errors
    ///
    /// Fails when the feature is unknown, `value` is negative, or the database fails.
    pub async fn set_usage(
        &self,
        subscriber: &Subscriber,
        feature_key: &str,
        value: i64,
    ) -> Result<()> {
        self.enter(async move {
        if value < 0 {
            return Err(SubscriptionError::Invalid("usage can't be negative".into()).into());
        }
        let (catalog, _, facts) = self.facts_for(subscriber).await?;
        let feature = catalog
            .feature(feature_key)
            .cloned()
            .ok_or_else(|| SubscriptionError::FeatureNotFound(feature_key.to_owned()))?;
        let now = Self::now();
        let grant = match resolve(&catalog.registry(), &facts, feature_key, now) {
            Resolution::Granted(grant) => Some(grant),
            Resolution::Denied(_) => None,
        };
        let (reset, cycle) = grant
            .as_ref()
            .map_or((feature.reset_period, None), |g| (g.reset_period, g.cycle));
        let window = window(reset, now, &self.effective_config().timezone, cycle)?;
        self.write_retrying(async |connection, outbox| {
            let store = self.store();
            store.ensure_usage(connection, subscriber, feature.id, &window, now).await?;
            let (before, notified) = store.usage(connection, subscriber, feature.id, &window.key).await?;
            store.set_usage(connection, subscriber, feature.id, &window.key, value, now).await?;
            if let Some(limit) = grant.as_ref().and_then(|g| g.limit)
                && value > before
            {
                let (crossed, mask) = crossed_thresholds(&feature.thresholds, limit, before, value, notified);
                if !crossed.is_empty() && store.set_notified(connection, subscriber, feature.id, &window.key, notified, mask).await? {
                    for percent in crossed {
                        self.emit(
                            connection,
                            outbox,
                            EventKind::UsageThresholdReached,
                            subscriber,
                            grant.as_ref().and_then(|g| g.subscription_id),
                            None,
                            None,
                            json!({"feature": feature.key, "percent": percent, "used": value, "limit": limit, "period": window.key}),
                            None,
                        )
                        .await?;
                    }
                }
            }
            Ok(())
        })
        .await
    })
        .await
    }

    /// Override a feature for one subscriber (requirement R17).
    ///
    /// # Errors
    ///
    /// Fails when the feature is unknown or `add`/`set` has no value.
    pub async fn grant(
        &self,
        subscriber: &Subscriber,
        feature_key: &str,
        grant: OverrideGrant,
    ) -> Result<FeatureOverride> {
        self.enter(async move {
        if matches!(grant.mode, OverrideMode::Add | OverrideMode::Set) && grant.value.is_none() {
            return Err(SubscriptionError::Invalid(
                "`add` and `set` overrides need a value".into(),
            )
            .into());
        }
        let catalog = self.load_catalog().await?;
        let feature = catalog
            .feature(feature_key)
            .cloned()
            .ok_or_else(|| SubscriptionError::FeatureNotFound(feature_key.to_owned()))?;
        self.write(async |connection, outbox| {
            let now = Self::now();
            let starts_at = grant.starts_at.unwrap_or(now);
            let ends_at = match (grant.ends_at, grant.days) {
                (Some(at), _) => Some(at),
                (None, Some(days)) => Some(add_days(starts_at, days)?),
                (None, None) => None,
            };
            let mut row = FeatureOverride {
                id: 0,
                subscriber: subscriber.clone(),
                feature_id: feature.id,
                mode: grant.mode,
                value: grant.value,
                display: grant.display,
                starts_at: Some(starts_at),
                ends_at,
                reason: grant.reason.clone(),
                source: grant.source.clone(),
            };
            row.id = self.store().insert_override(connection, &row, now).await?;
            self.emit(
                connection,
                outbox,
                EventKind::OverrideChanged,
                subscriber,
                None,
                None,
                None,
                json!({"feature": feature.key, "mode": row.mode, "value": row.value, "ends_at": row.ends_at, "reason": row.reason, "removed": false}),
                None,
            )
            .await?;
            Ok(row)
        })
        .await
    })
        .await
    }

    /// Remove an override.
    ///
    /// # Errors
    ///
    /// Fails when the subscriber has no override with this id.
    pub async fn revoke(&self, subscriber: &Subscriber, override_id: i64) -> Result<()> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                if self
                    .store()
                    .delete_override(connection, subscriber, override_id)
                    .await?
                    == 0
                {
                    return Err(SubscriptionError::Invalid(format!(
                        "override #{override_id} not found"
                    ))
                    .into());
                }
                self.emit(
                    connection,
                    outbox,
                    EventKind::OverrideChanged,
                    subscriber,
                    None,
                    None,
                    None,
                    json!({"override_id": override_id, "removed": true}),
                    None,
                )
                .await
            })
            .await
        })
        .await
    }

    /// The subscriber's overrides (active or not).
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn overrides(&self, subscriber: &Subscriber) -> Result<Vec<FeatureOverride>> {
        self.enter(async move {
            let connection = self.connection().await?;
            self.store().overrides(&connection, subscriber).await
        })
        .await
    }

    /// Start a feature trial (requirement R20): once per subscriber and feature, for the feature's
    /// days and/or uses.
    ///
    /// # Errors
    ///
    /// Fails when the feature has no trial, trials are off, the subscriber already has the feature
    /// or used its trial.
    pub async fn start_feature_trial(
        &self,
        subscriber: &Subscriber,
        feature_key: &str,
    ) -> Result<FeatureTrial> {
        self.enter(async move {
            let (catalog, _, facts) = self.facts_for(subscriber).await?;
            let feature = catalog
                .feature(feature_key)
                .cloned()
                .ok_or_else(|| SubscriptionError::FeatureNotFound(feature_key.to_owned()))?;
            if !feature.has_trial() || !self.effective_config().trials_enabled {
                return Err(SubscriptionError::NoTrial(feature.key.clone()).into());
            }
            if facts
                .feature_trials
                .iter()
                .any(|t| t.feature_id == feature.id)
            {
                return Err(SubscriptionError::TrialUsed(feature.key.clone()).into());
            }
            if let Resolution::Granted(_) =
                resolve(&catalog.registry(), &facts, feature_key, Self::now())
            {
                return Err(SubscriptionError::Invalid(format!(
                    "the subscriber already has `{feature_key}`"
                ))
                .into());
            }
            self.write(async |connection, outbox| {
                let now = Self::now();
                let trial = FeatureTrial {
                    id: 0,
                    subscriber: subscriber.clone(),
                    feature_id: feature.id,
                    started_at: now,
                    ends_at: feature
                        .trial_days
                        .map(|days| add_days(now, days))
                        .transpose()?,
                    uses_limit: feature.trial_uses,
                    uses: 0,
                };
                if !self
                    .store()
                    .insert_feature_trial(connection, &trial)
                    .await?
                {
                    return Err(SubscriptionError::TrialUsed(feature.key.clone()).into());
                }
                self.emit(
                connection,
                outbox,
                EventKind::FeatureTrialStarted,
                subscriber,
                None,
                None,
                None,
                json!({"feature": feature.key, "ends_at": trial.ends_at, "uses": trial.uses_limit}),
                None,
            )
            .await?;
                let stored = self
                    .store()
                    .feature_trials(connection, subscriber)
                    .await?
                    .into_iter()
                    .find(|t| t.feature_id == feature.id)
                    .unwrap_or(trial);
                Ok(stored)
            })
            .await
        })
        .await
    }

    /// The entitlements snapshot of a subscriber (requirement R35).
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn snapshot(&self, subscriber: &Subscriber) -> Result<Snapshot> {
        self.enter(async move {
            let (catalog, rows, facts) = self.facts_for(subscriber).await?;
            let connection = self.connection().await?;
            let now = Self::now();
            let mut features = BTreeMap::new();
            let mut enabled = Vec::new();
            let mut map = BTreeMap::new();
            let mut ordered: Vec<&Feature> = catalog.features.iter().collect();
            ordered.sort_by_key(|f| (f.sort_order, f.id));
            for feature in ordered {
                let decision = self
                    .decide(&connection, &catalog, &facts, &feature.key, 1, now)
                    .await?;
                if decision.source.is_some() {
                    enabled.push(feature.key.clone());
                    map.insert(feature.key.clone(), true);
                }
                if decision.source.is_some() || decision.visible {
                    features.insert(feature.key.clone(), decision);
                }
            }
            let subscriptions: Vec<SnapshotSubscription> = rows
                .subscriptions
                .iter()
                .filter_map(|s| {
                    let plan = catalog.plan_by_id(s.plan_id)?;
                    Some(SnapshotSubscription {
                        id: s.id,
                        slot: s.slot.clone(),
                        plan: plan.key.clone(),
                        family: plan.family.clone(),
                        plan_name: plan.display_name(&self.effective_config().locale),
                        quantity: s.quantity,
                        comped: s.comped,
                        lifecycle: Self::state(s),
                    })
                })
                .collect();
            let lifecycle = subscriptions
                .iter()
                .find(|s| s.slot == crate::subscribing::DEFAULT_SLOT)
                .map(|s| s.lifecycle.clone());
            Ok(Snapshot {
                subscriber: subscriber.clone(),
                subscriptions,
                lifecycle,
                features,
                enabled_features: enabled,
                feature_map: map,
            })
        })
        .await
    }

    /// Every usage counter of the subscriber: `(feature key, period key, used)`, oldest first.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn usage_history(
        &self,
        subscriber: &Subscriber,
    ) -> Result<Vec<(String, String, i64)>> {
        self.enter(async move {
            let catalog = self.catalog().await?;
            let connection = self.connection().await?;
            Ok(self
                .store()
                .usage_rows(&connection, subscriber)
                .await?
                .into_iter()
                .filter_map(|(feature_id, period, used)| {
                    let feature = catalog.features.iter().find(|f| f.id == feature_id)?;
                    Some((feature.key.clone(), period, used))
                })
                .collect())
        })
        .await
    }

    /// Whether the subscriber has an entitled subscription (in `slot`, or any slot).
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn has_entitled_subscription(
        &self,
        subscriber: &Subscriber,
        slot: Option<&str>,
    ) -> Result<Option<Status>> {
        self.enter(async move {
            let rows = self.rows(subscriber).await?;
            let mut best: Option<Status> = None;
            for subscription in rows
                .subscriptions
                .iter()
                .filter(|s| slot.is_none_or(|slot| s.slot == slot))
            {
                let state = Self::state(subscription);
                if state.entitled {
                    return Ok(Some(state.status));
                }
                best.get_or_insert(state.status);
            }
            Ok(best)
        })
        .await
    }
}

fn unknown(feature: &str) -> Decision {
    let probe = Feature::new(feature, FeatureKind::Boolean);
    Decision::from_resolution(
        &probe,
        &Resolution::Denied(crate::entitlement::Denial {
            reason: Reason::UnknownFeature,
        }),
        Display::Hidden,
        0,
        None,
        0,
    )
}

/// The error for a denied decision.
#[must_use]
pub fn denial_error(decision: &Decision, requested: i64) -> SubscriptionError {
    match decision.reason {
        Some(Reason::QuotaExceeded) => SubscriptionError::QuotaExceeded {
            feature: decision.feature.clone(),
            limit: decision.limit.unwrap_or(0),
            used: decision.used.unwrap_or(0),
            requested,
        },
        reason => SubscriptionError::NotEntitled {
            feature: decision.feature.clone(),
            reason: reason.map_or("denied", Reason::as_str).to_owned(),
        },
    }
}
