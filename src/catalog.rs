//! The catalog: categories, plans and their versions, prices, features, plan features — and the
//! builders to create them.
//!
//! ```no_run
//! # use subscriptions::Subscriptions;
//! # use subscriptions::model::*;
//! # async fn example() -> subscriptions::Result<()> {
//! let subs = Subscriptions::current().await?;
//! subs.define_feature(Feature::new("ai_credits", FeatureKind::Consumable)
//!     .name("en", "AI credits")
//!     .reset(ResetPeriod::Monthly)
//!     .thresholds([80, 100])
//!     .display(Display::LockedTeaser)
//!     .upsell("pro")).await?;
//! subs.create_plan(Plan::new("pro").name("en", "Pro").for_types(["tenant"]).all_audiences().trial_days(14)).await?;
//! subs.add_price("pro", Price::recurring(49_900, "EGP", IntervalUnit::Month, 1).default_price()).await?;
//! subs.set_plan_feature("pro", "ai_credits", PlanFeature::limit(1_000)).await?;
//! # Ok(())
//! # }
//! ```

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SubscriptionError};
use crate::model::{
    Category, Display, Feature, FeatureKind, GatedItem, IntervalUnit, Overage, Plan, PlanAction,
    PlanFeature, PlanKind, Price, Requirement, ResetPeriod, Translations, TrialEndBehavior,
};
use crate::service::{Catalog, Subscriptions};
use crate::subscriber::Subscriber;

fn set_text(map: &mut Translations, locale: &str, text: &str) {
    map.insert(locale.to_owned(), text.to_owned());
}

fn check_key(key: &str) -> Result<()> {
    let valid = !key.is_empty()
        && key.len() <= 120
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '@' | ':'));
    if valid {
        Ok(())
    } else {
        Err(SubscriptionError::Invalid(format!(
            "`{key}` is not a valid key (ASCII letters, digits, `_-.@:`, at most 120)"
        ))
        .into())
    }
}

impl Category {
    /// A new category.
    #[must_use]
    pub fn new(slug: impl Into<String>) -> Self {
        Self {
            id: 0,
            slug: slug.into(),
            name: Translations::new(),
            icon: None,
            sort_order: 0,
            is_active: true,
        }
    }

    /// The name in `locale`.
    #[must_use]
    pub fn name(mut self, locale: &str, text: &str) -> Self {
        set_text(&mut self.name, locale, text);
        self
    }

    /// The icon.
    #[must_use]
    pub fn icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    /// The listing order.
    #[must_use]
    pub fn sort_order(mut self, order: i32) -> Self {
        self.sort_order = order;
        self
    }

    /// Whether it is shown.
    #[must_use]
    pub fn active(mut self, active: bool) -> Self {
        self.is_active = active;
        self
    }
}

impl Feature {
    /// A new feature: hidden when not entitled, no reset, blocking overage.
    #[must_use]
    pub fn new(key: impl Into<String>, kind: FeatureKind) -> Self {
        Self {
            id: 0,
            key: key.into(),
            name: Translations::new(),
            description: Translations::new(),
            kind,
            unit: None,
            reset_period: ResetPeriod::Never,
            overage: Overage::Block,
            thresholds: Vec::new(),
            display: Display::Hidden,
            upsell_plan: None,
            always_available: false,
            every_plan: false,
            trial_days: None,
            trial_uses: None,
            sort_order: 0,
            metadata: serde_json::Value::Null,
        }
    }

    /// The name in `locale`.
    #[must_use]
    pub fn name(mut self, locale: &str, text: &str) -> Self {
        set_text(&mut self.name, locale, text);
        self
    }

    /// The description in `locale`.
    #[must_use]
    pub fn description(mut self, locale: &str, text: &str) -> Self {
        set_text(&mut self.description, locale, text);
        self
    }

    /// The unit (`credits`, `students`, `GB`).
    #[must_use]
    pub fn unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    /// When usage resets.
    #[must_use]
    pub fn reset(mut self, period: ResetPeriod) -> Self {
        self.reset_period = period;
        self
    }

    /// What happens over the limit.
    #[must_use]
    pub fn overage(mut self, overage: Overage) -> Self {
        self.overage = overage;
        self
    }

    /// Warning thresholds in percent of the limit.
    #[must_use]
    pub fn thresholds(mut self, thresholds: impl IntoIterator<Item = u8>) -> Self {
        self.thresholds = thresholds.into_iter().collect();
        self
    }

    /// How it shows when not entitled.
    #[must_use]
    pub fn display(mut self, display: Display) -> Self {
        self.display = display;
        self
    }

    /// The plan family to upsell when not entitled.
    #[must_use]
    pub fn upsell(mut self, plan_family: impl Into<String>) -> Self {
        self.upsell_plan = Some(plan_family.into());
        self
    }

    /// Entitled in every state, even expired (the renew screen).
    #[must_use]
    pub fn always_available(mut self) -> Self {
        self.always_available = true;
        self
    }

    /// Granted by every entitled subscription, whatever the plan.
    #[must_use]
    pub fn every_plan(mut self) -> Self {
        self.every_plan = true;
        self
    }

    /// A feature trial of `days` days.
    #[must_use]
    pub fn trial_days(mut self, days: u32) -> Self {
        self.trial_days = Some(days);
        self
    }

    /// A feature trial of `uses` uses.
    #[must_use]
    pub fn trial_uses(mut self, uses: i64) -> Self {
        self.trial_uses = Some(uses);
        self
    }

    /// The listing order.
    #[must_use]
    pub fn sort_order(mut self, order: i32) -> Self {
        self.sort_order = order;
        self
    }

    /// Free-form data.
    #[must_use]
    pub fn metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }
}

impl Plan {
    /// A new plan family at version 1. It is offered to nobody until given subscriber types and
    /// audiences (invariant I4).
    #[must_use]
    pub fn new(family: impl Into<String>) -> Self {
        let family = family.into();
        Self {
            id: 0,
            key: family.clone(),
            family,
            version: 1,
            is_latest: true,
            kind: PlanKind::Plan,
            category_id: None,
            name: Translations::new(),
            description: Translations::new(),
            is_active: true,
            is_public: true,
            is_featured: false,
            sort_order: 0,
            subscriber_types: Vec::new(),
            all_audiences: false,
            audiences: Vec::new(),
            owner: None,
            trial_days: None,
            trial_scope: None,
            trial_end_behavior: TrialEndBehavior::Grace,
            grace_days: None,
            actions: Vec::new(),
            metadata: serde_json::Value::Null,
        }
    }

    /// An add-on instead of a base plan.
    #[must_use]
    pub fn addon(mut self) -> Self {
        self.kind = PlanKind::Addon;
        self
    }

    /// The name in `locale`.
    #[must_use]
    pub fn name(mut self, locale: &str, text: &str) -> Self {
        set_text(&mut self.name, locale, text);
        self
    }

    /// The description in `locale`.
    #[must_use]
    pub fn description(mut self, locale: &str, text: &str) -> Self {
        set_text(&mut self.description, locale, text);
        self
    }

    /// The subscriber types it is offered to.
    #[must_use]
    pub fn for_types<S: Into<String>>(mut self, types: impl IntoIterator<Item = S>) -> Self {
        self.subscriber_types = types.into_iter().map(Into::into).collect();
        self
    }

    /// Offered to every audience of its subscriber types.
    #[must_use]
    pub fn all_audiences(mut self) -> Self {
        self.all_audiences = true;
        self
    }

    /// The audiences it is offered to.
    #[must_use]
    pub fn audiences<S: Into<String>>(mut self, audiences: impl IntoIterator<Item = S>) -> Self {
        self.audiences = audiences.into_iter().map(Into::into).collect();
        self.all_audiences = false;
        self
    }

    /// Private to one subscriber (a custom plan).
    #[must_use]
    pub fn private_to(mut self, subscriber: Subscriber) -> Self {
        self.owner = Some(subscriber);
        self
    }

    /// Not listed; it can still be assigned.
    #[must_use]
    pub fn unlisted(mut self) -> Self {
        self.is_public = false;
        self
    }

    /// Whether it can be subscribed to.
    #[must_use]
    pub fn active(mut self, active: bool) -> Self {
        self.is_active = active;
        self
    }

    /// Highlighted in listings.
    #[must_use]
    pub fn featured(mut self) -> Self {
        self.is_featured = true;
        self
    }

    /// The category.
    #[must_use]
    pub fn category(mut self, id: i64) -> Self {
        self.category_id = Some(id);
        self
    }

    /// The listing order.
    #[must_use]
    pub fn sort_order(mut self, order: i32) -> Self {
        self.sort_order = order;
        self
    }

    /// The trial length (`0` offers none).
    #[must_use]
    pub fn trial_days(mut self, days: u32) -> Self {
        self.trial_days = Some(days);
        self
    }

    /// The one-trial-per-subscriber scope shared by several plans (default: the family).
    #[must_use]
    pub fn shared_trial(mut self, scope: impl Into<String>) -> Self {
        self.trial_scope = Some(scope.into());
        self
    }

    /// What happens when a trial ends unpaid.
    #[must_use]
    pub fn trial_end(mut self, behavior: TrialEndBehavior) -> Self {
        self.trial_end_behavior = behavior;
        self
    }

    /// Grace days after an unpaid period end.
    #[must_use]
    pub fn grace_days(mut self, days: u32) -> Self {
        self.grace_days = Some(days);
        self
    }

    /// An action that runs when a subscription becomes active.
    #[must_use]
    pub fn action(mut self, action: PlanAction) -> Self {
        self.actions.push(action);
        self
    }

    /// Free-form data.
    #[must_use]
    pub fn metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }
}

impl Price {
    fn base(amount: i64, currency: &str, unit: IntervalUnit, count: u32, recurring: bool) -> Self {
        Self {
            id: 0,
            plan_id: 0,
            interval_unit: unit,
            interval_count: count.max(1),
            recurring,
            currency: currency.to_ascii_uppercase(),
            amount,
            compare_at: None,
            label: Translations::new(),
            is_default: false,
            active: true,
            sort_order: 0,
        }
    }

    /// A price that renews every `count` `unit`s.
    #[must_use]
    pub fn recurring(amount: i64, currency: &str, unit: IntervalUnit, count: u32) -> Self {
        Self::base(
            amount,
            currency,
            unit,
            count,
            unit != IntervalUnit::Lifetime,
        )
    }

    /// A one-time price giving `count` `unit`s of access.
    #[must_use]
    pub fn one_time(amount: i64, currency: &str, unit: IntervalUnit, count: u32) -> Self {
        Self::base(amount, currency, unit, count, false)
    }

    /// A one-time price for access that never ends.
    #[must_use]
    pub fn lifetime(amount: i64, currency: &str) -> Self {
        Self::base(amount, currency, IntervalUnit::Lifetime, 1, false)
    }

    /// The price used when none is chosen.
    #[must_use]
    pub fn default_price(mut self) -> Self {
        self.is_default = true;
        self
    }

    /// A "was" amount for sale display.
    #[must_use]
    pub fn compare_at(mut self, amount: i64) -> Self {
        self.compare_at = Some(amount);
        self
    }

    /// The option label in `locale`.
    #[must_use]
    pub fn label(mut self, locale: &str, text: &str) -> Self {
        set_text(&mut self.label, locale, text);
        self
    }

    /// The listing order.
    #[must_use]
    pub fn sort_order(mut self, order: i32) -> Self {
        self.sort_order = order;
        self
    }
}

impl PlanFeature {
    fn base(enabled: bool, limit: Option<i64>) -> Self {
        Self {
            plan_id: 0,
            feature_id: 0,
            enabled,
            limit,
            reset_period: None,
            overage: None,
            display: None,
            unit_price: None,
        }
    }

    /// Included, unlimited (also the setting of a boolean feature).
    #[must_use]
    pub fn enabled() -> Self {
        Self::base(true, None)
    }

    /// Included up to `limit` (`0` means none, not unlimited).
    #[must_use]
    pub fn limit(limit: i64) -> Self {
        Self::base(true, Some(limit.max(0)))
    }

    /// Explicitly not included (with its own display, for comparison tables).
    #[must_use]
    pub fn disabled() -> Self {
        Self::base(false, None)
    }

    /// The reset period on this plan.
    #[must_use]
    pub fn reset(mut self, period: ResetPeriod) -> Self {
        self.reset_period = Some(period);
        self
    }

    /// The overage rule on this plan.
    #[must_use]
    pub fn overage(mut self, overage: Overage) -> Self {
        self.overage = Some(overage);
        self
    }

    /// The display on this plan when not entitled.
    #[must_use]
    pub fn display(mut self, display: Display) -> Self {
        self.display = Some(display);
        self
    }

    /// The price per unit over the limit (`allow_and_bill`, `metered`), in minor units.
    #[must_use]
    pub fn unit_price(mut self, amount: i64) -> Self {
        self.unit_price = Some(amount);
        self
    }
}

impl GatedItem {
    /// A gated item.
    #[must_use]
    pub fn new(
        item_type: impl Into<String>,
        item_id: impl ToString,
        requirement: Requirement,
    ) -> Self {
        Self {
            id: 0,
            item_type: item_type.into(),
            item_id: item_id.to_string(),
            requirement,
            drip_days: None,
            unlock_at: None,
            access_days: None,
            free_preview: false,
            conditions: Vec::new(),
        }
    }

    /// Unlock `days` after the subscription started.
    #[must_use]
    pub fn drip_days(mut self, days: u32) -> Self {
        self.drip_days = Some(days);
        self
    }

    /// Unlock at an instant.
    #[must_use]
    pub fn unlock_at(mut self, at: Timestamp) -> Self {
        self.unlock_at = Some(at);
        self
    }

    /// Access ends `days` after the subscription started (or at the period end, if earlier).
    #[must_use]
    pub fn access_days(mut self, days: u32) -> Self {
        self.access_days = Some(days);
        self
    }

    /// A preview is open to everyone.
    #[must_use]
    pub fn free_preview(mut self) -> Self {
        self.free_preview = true;
        self
    }

    /// A registered condition that must pass.
    #[must_use]
    pub fn condition(mut self, name: impl Into<String>) -> Self {
        self.conditions.push(name.into());
        self
    }
}

impl Requirement {
    /// Any entitled subscription.
    #[must_use]
    pub fn any() -> Self {
        Self::AnySubscription { slot: None }
    }

    /// Any entitled subscription in `slot`.
    #[must_use]
    pub fn slot(slot: impl Into<String>) -> Self {
        Self::AnySubscription {
            slot: Some(slot.into()),
        }
    }

    /// An entitled subscription to one of these plan families.
    #[must_use]
    pub fn plans<S: Into<String>>(families: impl IntoIterator<Item = S>) -> Self {
        Self::Plans {
            plans: families.into_iter().map(Into::into).collect(),
        }
    }

    /// The feature is entitled.
    #[must_use]
    pub fn feature(key: impl Into<String>) -> Self {
        Self::Feature {
            feature: key.into(),
        }
    }
}

/// A feature as a plan listing shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OfferFeature {
    /// The feature key.
    pub key: String,
    /// The name per language.
    pub name: Translations,
    /// The kind.
    pub kind: FeatureKind,
    /// The unit.
    pub unit: Option<String>,
    /// Whether the plan includes it.
    pub included: bool,
    /// The limit, `None` when unlimited or not included.
    pub limit: Option<i64>,
    /// Included without a limit.
    pub unlimited: bool,
}

/// A plan as offered to a subscriber: for pricing pages and renew modals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlanOffer {
    /// The plan version.
    pub plan: Plan,
    /// Its active prices.
    pub prices: Vec<Price>,
    /// Every feature with whether this plan includes it.
    pub features: Vec<OfferFeature>,
    /// The subscriber holds this plan now.
    pub current: bool,
    /// The trial the subscriber would get, `None` when none.
    pub trial_days: Option<u32>,
}

impl Subscriptions {
    /// Create or update a category (by slug).
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn save_category(&self, category: Category) -> Result<Category> {
        self.enter(async move {
            check_key(&category.slug)?;
            self.write(async |connection, outbox| {
                let store = self.store();
                let now = Self::now();
                let mut category = category;
                match store.category_by_slug(connection, &category.slug).await? {
                    Some(existing) => {
                        category.id = existing.id;
                        store.update_category(connection, &category, now).await?;
                    }
                    None => category.id = store.insert_category(connection, &category, now).await?,
                }
                outbox.catalog = true;
                Ok(category)
            })
            .await
        })
        .await
    }

    /// Create a feature, or update the one with the same key.
    ///
    /// # Errors
    ///
    /// Fails on an invalid key or a database error.
    pub async fn define_feature(&self, feature: Feature) -> Result<Feature> {
        self.enter(async move {
            check_key(&feature.key)?;
            if feature.thresholds.iter().any(|t| *t == 0 || *t > 200) {
                return Err(SubscriptionError::Invalid(
                    "thresholds are percentages from 1 to 200".into(),
                )
                .into());
            }
            self.write(async |connection, outbox| {
                let store = self.store();
                let now = Self::now();
                let mut feature = feature;
                let existing = store
                    .features(connection)
                    .await?
                    .into_iter()
                    .find(|f| f.key == feature.key);
                match existing {
                    Some(existing) => {
                        feature.id = existing.id;
                        store.update_feature(connection, &feature, now).await?;
                    }
                    None => feature.id = store.insert_feature(connection, &feature, now).await?,
                }
                outbox.catalog = true;
                Ok(feature)
            })
            .await
        })
        .await
    }

    /// Create a plan family at version 1.
    ///
    /// # Errors
    ///
    /// Fails when the key or family exists, or on a database error.
    pub async fn create_plan(&self, plan: Plan) -> Result<Plan> {
        self.enter(async move {
            check_key(&plan.key)?;
            check_key(&plan.family)?;
            self.write(async |connection, outbox| {
                let store = self.store();
                if store.plan_by_key(connection, &plan.key).await?.is_some()
                    || store.latest_plan(connection, &plan.family).await?.is_some()
                {
                    return Err(SubscriptionError::AlreadyExists(plan.key.clone()).into());
                }
                let mut plan = plan;
                plan.is_latest = true;
                plan.id = store.insert_plan(connection, &plan, Self::now()).await?;
                outbox.catalog = true;
                Ok(plan)
            })
            .await
        })
        .await
    }

    /// Update a plan version's descriptive settings (names, visibility, trial, grace, actions,
    /// metadata). The key, family, version and kind stay as stored. Features and prices of a plan
    /// with subscribers change through [`publish_version`](Self::publish_version).
    ///
    /// # Errors
    ///
    /// Fails when the plan doesn't exist.
    pub async fn update_plan(&self, plan: Plan) -> Result<Plan> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                let store = self.store();
                let stored = store
                    .plan_by_id(connection, plan.id)
                    .await?
                    .ok_or_else(|| SubscriptionError::PlanNotFound(plan.id.to_string()))?;
                let mut plan = plan;
                plan.key = stored.key;
                plan.family = stored.family;
                plan.version = stored.version;
                plan.kind = stored.kind;
                plan.is_latest = stored.is_latest;
                store.update_plan(connection, &plan, Self::now()).await?;
                outbox.catalog = true;
                Ok(plan)
            })
            .await
        })
        .await
    }

    /// Publish a new version of a plan family (requirement R8): a copy of the newest version, with
    /// its active prices and plan features, keyed `family@N`. Only the new version is offered;
    /// subscribers keep the version they hold (grandfathering) until moved with
    /// [`change_plan`](Self::change_plan). Edit the copy before or after publishing.
    ///
    /// # Errors
    ///
    /// Fails when the family doesn't exist.
    pub async fn publish_version(&self, family: &str) -> Result<Plan> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                let store = self.store();
                let now = Self::now();
                let latest = store
                    .latest_plan(connection, family)
                    .await?
                    .ok_or_else(|| SubscriptionError::PlanNotFound(family.to_owned()))?;
                let mut plan = latest.clone();
                plan.version = latest.version + 1;
                plan.key = format!("{}@{}", latest.family, plan.version);
                plan.is_latest = true;
                plan.id = store.insert_plan(connection, &plan, now).await?;
                for mut price in store.prices(connection, &[latest.id]).await? {
                    if price.active {
                        price.plan_id = plan.id;
                        store.insert_price(connection, &price, now).await?;
                    }
                }
                for mut settings in store.plan_features(connection, &[latest.id]).await? {
                    settings.plan_id = plan.id;
                    store.set_plan_feature(connection, &settings, now).await?;
                }
                store
                    .mark_superseded(connection, &latest.family, plan.id, now)
                    .await?;
                outbox.catalog = true;
                Ok(plan)
            })
            .await
        })
        .await
    }

    /// Add a price to a plan version (by key).
    ///
    /// # Errors
    ///
    /// Fails when the plan doesn't exist or the amount is negative.
    pub async fn add_price(&self, plan_key: &str, price: Price) -> Result<Price> {
        self.enter(async move {
            if price.amount < 0 {
                return Err(
                    SubscriptionError::Invalid("a price amount can't be negative".into()).into(),
                );
            }
            if price.currency.len() != 3 || !price.currency.chars().all(|c| c.is_ascii_alphabetic())
            {
                return Err(SubscriptionError::Invalid(format!(
                    "`{}` is not a currency code",
                    price.currency
                ))
                .into());
            }
            #[cfg(feature = "money")]
            crate::integrations::money::validate_currency(&price.currency)?;
            self.write(async |connection, outbox| {
                let store = self.store();
                let plan = store
                    .plan_by_key(connection, plan_key)
                    .await?
                    .ok_or_else(|| SubscriptionError::PlanNotFound(plan_key.to_owned()))?;
                let mut price = price;
                price.plan_id = plan.id;
                price.id = store.insert_price(connection, &price, Self::now()).await?;
                outbox.catalog = true;
                Ok(price)
            })
            .await
        })
        .await
    }

    /// Activate or retire a price. Subscriptions on a retired price keep renewing at it.
    ///
    /// # Errors
    ///
    /// Fails when the price doesn't exist.
    pub async fn set_price_active(&self, price_id: i64, active: bool) -> Result<()> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                if self
                    .store()
                    .set_price_active(connection, price_id, active, Self::now())
                    .await?
                    == 0
                {
                    return Err(SubscriptionError::PriceNotFound(price_id.to_string()).into());
                }
                outbox.catalog = true;
                Ok(())
            })
            .await
        })
        .await
    }

    /// Include a feature in a plan version, with its limit and per-plan settings.
    ///
    /// # Errors
    ///
    /// Fails when the plan or feature doesn't exist.
    pub async fn set_plan_feature(
        &self,
        plan_key: &str,
        feature_key: &str,
        settings: PlanFeature,
    ) -> Result<()> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                let store = self.store();
                let plan = store
                    .plan_by_key(connection, plan_key)
                    .await?
                    .ok_or_else(|| SubscriptionError::PlanNotFound(plan_key.to_owned()))?;
                let feature = store
                    .features(connection)
                    .await?
                    .into_iter()
                    .find(|f| f.key == feature_key)
                    .ok_or_else(|| SubscriptionError::FeatureNotFound(feature_key.to_owned()))?;
                let mut settings = settings;
                settings.plan_id = plan.id;
                settings.feature_id = feature.id;
                store
                    .set_plan_feature(connection, &settings, Self::now())
                    .await?;
                outbox.catalog = true;
                Ok(())
            })
            .await
        })
        .await
    }

    /// Remove a feature from a plan version.
    ///
    /// # Errors
    ///
    /// Fails when the plan or feature doesn't exist.
    pub async fn remove_plan_feature(&self, plan_key: &str, feature_key: &str) -> Result<()> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            let plan = catalog
                .plan(plan_key)
                .ok_or_else(|| SubscriptionError::PlanNotFound(plan_key.to_owned()))?
                .id;
            let feature = catalog
                .feature(feature_key)
                .ok_or_else(|| SubscriptionError::FeatureNotFound(feature_key.to_owned()))?
                .id;
            self.write(async |connection, outbox| {
                self.store()
                    .remove_plan_feature(connection, plan, feature)
                    .await?;
                outbox.catalog = true;
                Ok(())
            })
            .await
        })
        .await
    }

    /// The plan version with this key, or the newest version of this family.
    ///
    /// # Errors
    ///
    /// Fails when there is none.
    pub async fn plan(&self, key_or_family: &str) -> Result<Plan> {
        self.enter(async move {
            let catalog = self.catalog().await?;
            catalog
                .plan(key_or_family)
                .or_else(|| catalog.latest(key_or_family))
                .cloned()
                .ok_or_else(|| SubscriptionError::PlanNotFound(key_or_family.to_owned()).into())
        })
        .await
    }

    /// The plans (base plans, or add-ons with `addons`) offered to a subscriber, with prices,
    /// features and its trial — one eligibility rule for listing, subscribing, renewing and
    /// previewing (invariant I4). Plans it holds are always included.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn offers(&self, subscriber: &Subscriber, addons: bool) -> Result<Vec<PlanOffer>> {
        self.enter(async move {
            let catalog = self.catalog().await?;
            let rows = self.rows(subscriber).await?;
            let audiences = self.audiences_of(subscriber).await;
            let held: Vec<i64> = rows
                .subscriptions
                .iter()
                .map(|s| s.plan_id)
                .chain(rows.addons.iter().map(|a| a.plan_id))
                .collect();
            let kind = if addons {
                PlanKind::Addon
            } else {
                PlanKind::Plan
            };
            let mut plans: Vec<&Plan> = catalog
                .plans
                .iter()
                .filter(|plan| {
                    plan.kind == kind
                        && Self::offered(plan, subscriber, &audiences, &held, kind, true)
                })
                .collect();
            plans.sort_by_key(|plan| (plan.sort_order, plan.id));
            Ok(plans
                .into_iter()
                .map(|plan| self.offer(&catalog, plan, &held, &rows.trial_scopes))
                .collect())
        })
        .await
    }

    pub(crate) fn offer(
        &self,
        catalog: &Catalog,
        plan: &Plan,
        held: &[i64],
        used_scopes: &[String],
    ) -> PlanOffer {
        let facts = catalog.plan_facts(plan);
        let mut features: Vec<OfferFeature> = catalog
            .features
            .iter()
            .map(|feature| {
                let settings = facts.feature(feature.id);
                let included = feature.always_available
                    || feature.every_plan
                    || settings.is_some_and(|s| s.enabled);
                let limit = settings.filter(|s| s.enabled).and_then(|s| s.limit);
                OfferFeature {
                    key: feature.key.clone(),
                    name: feature.name.clone(),
                    kind: feature.kind,
                    unit: feature.unit.clone(),
                    included,
                    limit: if included && feature.kind != FeatureKind::Boolean {
                        limit
                    } else {
                        None
                    },
                    unlimited: included
                        && (feature.kind == FeatureKind::Boolean || limit.is_none()),
                }
            })
            .collect();
        features.sort_by_key(|f| {
            catalog
                .feature(&f.key)
                .map_or((0, 0), |feature| (feature.sort_order, feature.id))
        });
        PlanOffer {
            plan: plan.clone(),
            prices: catalog
                .prices_of(plan.id)
                .into_iter()
                .filter(|price| price.active)
                .cloned()
                .collect(),
            features,
            current: held.contains(&plan.id),
            trial_days: self
                .trial_days_for(plan)
                .filter(|_| !used_scopes.iter().any(|scope| scope == plan.trial_scope())),
        }
    }

    /// The trial length a plan gives, `None` when it gives none.
    pub(crate) fn trial_days_for(&self, plan: &Plan) -> Option<u32> {
        if !self.effective_config().trials_enabled {
            return None;
        }
        let days = plan
            .trial_days
            .unwrap_or(self.effective_config().default_trial_days);
        (days > 0).then_some(days)
    }
}
