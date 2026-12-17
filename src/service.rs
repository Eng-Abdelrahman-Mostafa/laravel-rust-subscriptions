//! The [`Subscriptions`] service: one entry point for the catalog, the lifecycle, entitlements,
//! usage, trials, billing and content gates.
//!
//! The service loads *facts* (rows) from the configured realm, derives every time-dependent state
//! with the pure core using `laravel::now()`, and writes through the [`Store`]. Every write runs in
//! a transaction; its events and cache invalidation run after the commit and never fail the write
//! (invariant I8).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use laravel::db::Connection;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::config::SubscriptionsConfig;
use crate::entitlement::{AddonFacts, Facts, PlanFacts, Registry, SubscriptionFacts};
use crate::error::{Result, SubscriptionError};
use crate::events::{EventKind, Record};
use crate::model::{
    AuditEntry, Category, Feature, FeatureOverride, FeatureTrial, GatedItem, Invoice, Plan,
    PlanFeature, PlanKind, Price, Subscription, SubscriptionAddon,
};
use crate::overrides::{SettingsProvider, SettingsProviders};
use crate::period::Window;
use crate::scope::{Owner, Scope};
use crate::store::Store;
use crate::subscriber::Subscriber;

static GLOBAL: OnceLock<Subscriptions> = OnceLock::new();

/// What charging an invoice did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ChargeOutcome {
    /// The money was taken; the invoice is marked paid with this reference.
    Paid {
        /// The provider's payment reference (idempotency key, invariant I7).
        reference: String,
        /// The payment method, for the ledger.
        method: Option<String>,
    },
    /// The payer must finish the payment (a payment page, a wallet prompt). The invoice stays open
    /// until [`Subscriptions::pay_invoice`] is called, typically from the provider's webhook.
    Pending {
        /// Where to send the payer.
        url: Option<String>,
    },
    /// The charge failed; the invoice stays open.
    Failed {
        /// Why, safe to show.
        message: String,
    },
}

/// The payment hook (requirement R44): implement it for your provider (egypay, Stripe, a wallet).
#[async_trait]
pub trait PaymentGateway: Send + Sync {
    /// Charge an open invoice.
    ///
    /// # Errors
    ///
    /// An error is treated like [`ChargeOutcome::Failed`].
    async fn charge(&self, invoice: &Invoice) -> Result<ChargeOutcome>;
}

#[async_trait]
impl<F, Fut> PaymentGateway for F
where
    F: Fn(Invoice) -> Fut + Send + Sync,
    Fut: Future<Output = Result<ChargeOutcome>> + Send,
{
    async fn charge(&self, invoice: &Invoice) -> Result<ChargeOutcome> {
        self(invoice.clone()).await
    }
}

/// Measures a feature's current value for a subscriber (requirement R50): active students this
/// period, storage bytes. Registered per feature key; used instead of the usage table for `limit`
/// checks and for metered billing.
#[async_trait]
pub trait Meter: Send + Sync {
    /// The value in `window`.
    ///
    /// # Errors
    ///
    /// A failing meter denies the check (fail closed).
    async fn measure(&self, subscriber: &Subscriber, window: &Window) -> Result<i64>;
}

#[async_trait]
impl<F, Fut> Meter for F
where
    F: Fn(Subscriber, Window) -> Fut + Send + Sync,
    Fut: Future<Output = Result<i64>> + Send,
{
    async fn measure(&self, subscriber: &Subscriber, window: &Window) -> Result<i64> {
        self(subscriber.clone(), window.clone()).await
    }
}

/// A named content-gate condition the application defines (requirement R40): prerequisite
/// exams, sequential units.
#[async_trait]
pub trait Condition: Send + Sync {
    /// `None` passes; `Some(reason)` locks the item with that reason.
    ///
    /// # Errors
    ///
    /// A failing condition locks the item (fail closed).
    async fn check(&self, subscriber: &Subscriber, item: &GatedItem) -> Result<Option<String>>;
}

#[async_trait]
impl<F, Fut> Condition for F
where
    F: Fn(Subscriber, GatedItem) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Option<String>>> + Send,
{
    async fn check(&self, subscriber: &Subscriber, item: &GatedItem) -> Result<Option<String>> {
        self(subscriber.clone(), item.clone()).await
    }
}

/// The audiences a subscriber belongs to (tenant type, country, level), for plan visibility
/// (requirement R7, invariant I4).
#[async_trait]
pub trait AudienceResolver: Send + Sync {
    /// The subscriber's audiences.
    ///
    /// # Errors
    ///
    /// A failing resolver makes audience-scoped plans unavailable (fail closed).
    async fn audiences(&self, subscriber: &Subscriber) -> Result<Vec<String>>;
}

#[async_trait]
impl<F, Fut> AudienceResolver for F
where
    F: Fn(Subscriber) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Vec<String>>> + Send,
{
    async fn audiences(&self, subscriber: &Subscriber) -> Result<Vec<String>> {
        self(subscriber.clone()).await
    }
}

/// The whole catalog of a realm: every plan version, price, feature and plan feature. Cached as a
/// unit and invalidated by any catalog write.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Catalog {
    /// The categories.
    pub categories: Vec<Category>,
    /// Every plan version.
    pub plans: Vec<Plan>,
    /// Every price.
    pub prices: Vec<Price>,
    /// Every feature.
    pub features: Vec<Feature>,
    /// Every plan feature.
    pub plan_features: Vec<PlanFeature>,
}

impl Catalog {
    /// The feature registry.
    #[must_use]
    pub fn registry(&self) -> Registry {
        Registry::new(self.features.iter().cloned())
    }

    /// The plan version with this key.
    #[must_use]
    pub fn plan(&self, key: &str) -> Option<&Plan> {
        self.plans.iter().find(|plan| plan.key == key)
    }

    /// The plan version with this id.
    #[must_use]
    pub fn plan_by_id(&self, id: i64) -> Option<&Plan> {
        self.plans.iter().find(|plan| plan.id == id)
    }

    /// The newest version of a family, or the plan with that exact key.
    #[must_use]
    pub fn latest(&self, family_or_key: &str) -> Option<&Plan> {
        self.plans
            .iter()
            .filter(|plan| plan.family == family_or_key && plan.is_latest)
            .max_by_key(|plan| plan.version)
            .or_else(|| self.plan(family_or_key))
    }

    /// A plan with its features.
    #[must_use]
    pub fn plan_facts(&self, plan: &Plan) -> PlanFacts {
        PlanFacts {
            plan: plan.clone(),
            features: self
                .plan_features
                .iter()
                .filter(|pf| pf.plan_id == plan.id)
                .cloned()
                .collect(),
        }
    }

    /// The prices of a plan, in listing order.
    #[must_use]
    pub fn prices_of(&self, plan_id: i64) -> Vec<&Price> {
        let mut prices: Vec<&Price> = self
            .prices
            .iter()
            .filter(|p| p.plan_id == plan_id)
            .collect();
        prices.sort_by_key(|price| (price.sort_order, price.id));
        prices
    }

    /// The price a plan is bought at when none is chosen: the active default, else the first
    /// active price; `None` for a free plan with no prices.
    #[must_use]
    pub fn default_price(&self, plan_id: i64, currency: Option<&str>) -> Option<&Price> {
        let active: Vec<&Price> = self
            .prices_of(plan_id)
            .into_iter()
            .filter(|price| price.active && currency.is_none_or(|c| price.currency == c))
            .collect();
        active
            .iter()
            .find(|price| price.is_default)
            .or_else(|| active.first())
            .copied()
    }

    /// The price with this id.
    #[must_use]
    pub fn price(&self, id: i64) -> Option<&Price> {
        self.prices.iter().find(|price| price.id == id)
    }

    /// The feature with this key.
    #[must_use]
    pub fn feature(&self, key: &str) -> Option<&Feature> {
        self.features.iter().find(|feature| feature.key == key)
    }
}

/// A subscriber's own rows: what the entitlement facts are built from, cached per subscriber.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SubscriberRows {
    pub(crate) subscriptions: Vec<Subscription>,
    pub(crate) addons: Vec<SubscriptionAddon>,
    pub(crate) overrides: Vec<FeatureOverride>,
    pub(crate) feature_trials: Vec<FeatureTrial>,
    pub(crate) trial_scopes: Vec<String>,
}

/// Work to do once the transaction commits.
#[derive(Debug, Default)]
pub(crate) struct Outbox {
    pub(crate) records: Vec<Record>,
    pub(crate) subscribers: Vec<Subscriber>,
    pub(crate) catalog: bool,
}

impl Outbox {
    pub(crate) fn touch(&mut self, subscriber: &Subscriber) {
        if !self.subscribers.contains(subscriber) {
            self.subscribers.push(subscriber.clone());
        }
    }
}

type Gateway = Arc<dyn PaymentGateway>;

struct Inner {
    config: Arc<SubscriptionsConfig>,
    gateway: Option<Gateway>,
    meters: BTreeMap<String, Arc<dyn Meter>>,
    conditions: BTreeMap<String, Arc<dyn Condition>>,
    audiences: Option<Arc<dyn AudienceResolver>>,
    settings: SettingsProviders,
}

/// The subscriptions service. Cheap to clone.
///
/// A service works in one [`Scope`]: the realm's default ([`Scope::Current`], or
/// [`Scope::Central`] for `Realm::Central`), or the one [`scoped`](Self::scoped) chose. Every
/// method runs entirely in that scope — on its connection, on its owner's rows, with its owner's
/// [settings](crate::overrides) — so one process can serve the platform's plans (sold to
/// tenants) and each tenant's plans (sold to its users) side by side.
#[derive(Clone)]
pub struct Subscriptions {
    inner: Arc<Inner>,
    store: Store,
}

tokio::task_local! {
    /// The effective configuration of the owner a call works for, set by `enter`.
    static EFFECTIVE: (Owner, Arc<SubscriptionsConfig>);
}

/// The effective configuration inside a service call (the owner's settings applied), else `base`.
pub(crate) fn effective(base: &Arc<SubscriptionsConfig>) -> Arc<SubscriptionsConfig> {
    EFFECTIVE
        .try_with(|(_, config)| Arc::clone(config))
        .unwrap_or_else(|_| Arc::clone(base))
}

impl std::fmt::Debug for Subscriptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscriptions")
            .field("realm", &self.inner.config.realm)
            .field("scope", self.store.scope())
            .field("meters", &self.inner.meters.keys().collect::<Vec<_>>())
            .field(
                "conditions",
                &self.inner.conditions.keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

/// Builds a [`Subscriptions`] service.
pub struct SubscriptionsBuilder {
    config: SubscriptionsConfig,
    gateway: Option<Gateway>,
    meters: BTreeMap<String, Arc<dyn Meter>>,
    conditions: BTreeMap<String, Arc<dyn Condition>>,
    audiences: Option<Arc<dyn AudienceResolver>>,
    settings: SettingsProviders,
}

impl std::fmt::Debug for SubscriptionsBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionsBuilder")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl SubscriptionsBuilder {
    /// Charge invoices through this gateway.
    #[must_use]
    pub fn gateway(mut self, gateway: impl PaymentGateway + 'static) -> Self {
        self.gateway = Some(Arc::new(gateway));
        self
    }

    /// Measure feature `key` with `meter` instead of the usage table.
    #[must_use]
    pub fn meter(mut self, key: impl Into<String>, meter: impl Meter + 'static) -> Self {
        self.meters.insert(key.into(), Arc::new(meter));
        self
    }

    /// Register a named content-gate condition.
    #[must_use]
    pub fn condition(
        mut self,
        name: impl Into<String>,
        condition: impl Condition + 'static,
    ) -> Self {
        self.conditions.insert(name.into(), Arc::new(condition));
        self
    }

    /// Resolve subscribers' audiences for plan visibility.
    #[must_use]
    pub fn audiences(mut self, resolver: impl AudienceResolver + 'static) -> Self {
        self.audiences = Some(Arc::new(resolver));
        self
    }

    /// Read per-owner settings from `provider` too (after the ones already added, so it wins
    /// over them). See [`overrides`](crate::overrides). The builder starts with
    /// [`SettingsProviders::defaults`] (a tenant's `data.subscriptions` with `tenancy`).
    #[must_use]
    pub fn settings(mut self, provider: impl SettingsProvider) -> Self {
        self.settings = self.settings.with(provider);
        self
    }

    /// Read per-owner settings from these providers (replacing any added before).
    #[must_use]
    pub fn settings_providers(mut self, providers: SettingsProviders) -> Self {
        self.settings = providers;
        self
    }

    /// The service.
    #[must_use]
    pub fn build(self) -> Subscriptions {
        let config = Arc::new(self.config);
        let store = Store::new(Arc::clone(&config));
        Subscriptions {
            inner: Arc::new(Inner {
                config,
                gateway: self.gateway,
                meters: self.meters,
                conditions: self.conditions,
                audiences: self.audiences,
                settings: self.settings,
            }),
            store,
        }
    }
}

impl Subscriptions {
    /// A builder for a service with `config`.
    #[must_use]
    pub fn builder(config: SubscriptionsConfig) -> SubscriptionsBuilder {
        SubscriptionsBuilder {
            config,
            gateway: None,
            meters: BTreeMap::new(),
            conditions: BTreeMap::new(),
            audiences: None,
            settings: SettingsProviders::defaults(),
        }
    }

    /// A service with `config` and no hooks.
    #[must_use]
    pub fn new(config: SubscriptionsConfig) -> Self {
        Self::builder(config).build()
    }

    /// The service registered by the provider (resolved from the container), else the one set
    /// with [`set_global`](Self::set_global).
    ///
    /// # Errors
    ///
    /// Fails when neither exists.
    pub async fn current() -> Result<Self> {
        if laravel::context::Context::current().is_some()
            && let Ok(service) = laravel::resolve::<Subscriptions>().await
        {
            return Ok((*service).clone());
        }
        GLOBAL.get().cloned().ok_or_else(|| {
            SubscriptionError::Config(
                "no Subscriptions service: register SubscriptionsServiceProvider or call Subscriptions::set_global"
                    .into(),
            )
            .into()
        })
    }

    /// Make this the service [`current`](Self::current) returns outside an application container.
    /// Only the first call wins.
    pub fn set_global(self) {
        let _ = GLOBAL.set(self);
    }

    /// The configuration.
    #[must_use]
    pub fn config(&self) -> &SubscriptionsConfig {
        &self.inner.config
    }

    /// The SQL repository, in this service's scope.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// This service in another scope: `subs.scoped(Scope::Central)` works on the central
    /// application's plans and subscriptions (a platform selling plans to its tenants), even
    /// inside a tenant request; `subs.scoped(Scope::tenant(7))` on tenant 7's, from anywhere.
    #[must_use]
    pub fn scoped(&self, scope: Scope) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            store: self.store.scoped(scope),
        }
    }

    /// `self.scoped(Scope::Central)`.
    #[must_use]
    pub fn central(&self) -> Self {
        self.scoped(Scope::Central)
    }

    /// `self.scoped(Scope::tenant(id))`.
    #[must_use]
    pub fn for_tenant(&self, id: impl std::fmt::Display) -> Self {
        self.scoped(Scope::tenant(id))
    }

    /// The scope this service works in.
    #[must_use]
    pub fn scope(&self) -> &Scope {
        self.store.scope()
    }

    /// The effective configuration inside a call (see [`settings`](Self::settings)), the base
    /// configuration outside one.
    pub(crate) fn effective_config(&self) -> Arc<SubscriptionsConfig> {
        effective(&self.inner.config)
    }

    /// The settings providers.
    #[must_use]
    pub fn settings_providers(&self) -> &SettingsProviders {
        &self.inner.settings
    }

    /// The effective configuration of this service's owner now: the configuration with the
    /// owner's settings (central values, then the tenant's unless centrally locked) applied.
    ///
    /// # Errors
    ///
    /// A provider's error, or an override that doesn't parse (naming the key).
    pub async fn settings(&self) -> Result<Arc<SubscriptionsConfig>> {
        self.enter(async move {
            let owner = self.store.owner();
            if let Ok(Some(config)) = EFFECTIVE
                .try_with(|(current, config)| (current == &owner).then(|| Arc::clone(config)))
            {
                return Ok(config);
            }
            self.resolve_settings(&owner).await
        })
        .await
    }

    async fn resolve_settings(&self, owner: &Owner) -> Result<Arc<SubscriptionsConfig>> {
        if self.inner.settings.is_empty() {
            return Ok(Arc::clone(&self.inner.config));
        }
        let config =
            SubscriptionsConfig::resolve_with(&self.inner.config, &self.inner.settings, owner)
                .await?;
        Ok(Arc::new(config))
    }

    /// Run `body` in this service's scope with its owner's effective configuration.
    pub(crate) fn enter<'a, T: 'a>(
        &'a self,
        body: impl Future<Output = Result<T>> + 'a,
    ) -> impl Future<Output = Result<T>> + 'a {
        // Boxed before the state machine is built: every public method runs through here, and
        // nested calls would otherwise nest their whole state machines on the stack.
        let body = Box::pin(body);
        async move {
            let scope = self.store.scope().clone();
            let owner = scope.owner();
            let already = EFFECTIVE
                .try_with(|(current, _)| current == &owner)
                .unwrap_or(false);
            let inside = match &scope {
                Scope::Current => true,
                #[cfg(feature = "tenancy")]
                Scope::Central => !tenancy::is_tenant(),
                #[cfg(not(feature = "tenancy"))]
                Scope::Central => true,
                Scope::Tenant(id) => Owner::current().tenant_id() == Some(id.as_str()),
            };
            if already && inside {
                return body.await;
            }
            let settings = self.resolve_settings(&owner).await?;
            let body = EFFECTIVE.scope((owner, settings), body);
            if inside {
                body.await
            } else {
                Box::pin(scope.run(body)).await?
            }
        }
    }

    pub(crate) fn gateway(&self) -> Option<&Gateway> {
        self.inner.gateway.as_ref()
    }

    pub(crate) fn meter(&self, key: &str) -> Option<&Arc<dyn Meter>> {
        self.inner.meters.get(key)
    }

    pub(crate) fn condition(&self, name: &str) -> Option<&Arc<dyn Condition>> {
        self.inner.conditions.get(name)
    }

    /// The realm's connection.
    pub(crate) async fn connection(&self) -> Result<Connection> {
        self.store.connection().await
    }

    /// The current instant (travelable in tests).
    pub(crate) fn now() -> Timestamp {
        laravel::now().timestamp()
    }

    /// The subscriber's audiences, or none when no resolver is registered.
    pub(crate) async fn audiences_of(&self, subscriber: &Subscriber) -> Vec<String> {
        let Some(resolver) = &self.inner.audiences else {
            #[cfg(feature = "tenancy")]
            return crate::integrations::tenancy::default_audiences(subscriber).await;
            #[cfg(not(feature = "tenancy"))]
            return Vec::new();
        };
        match resolver.audiences(subscriber).await {
            Ok(audiences) => audiences,
            Err(error) => {
                tracing::warn!(%error, %subscriber, "resolving the subscriber's audiences failed");
                Vec::new()
            }
        }
    }

    // ----- caching -------------------------------------------------------------------------

    async fn cache_store(&self) -> Option<laravel::cache::Repository> {
        let cache = &self.inner.config.cache;
        if !cache.enabled || laravel::context::Context::current().is_none() {
            return None;
        }
        let store = match &cache.store {
            Some(name) => laravel::cache::store(name),
            None => laravel::cache::manager().default_store(),
        };
        match store {
            Ok(store) => Some(store),
            Err(error) => {
                tracing::warn!(%error, "the subscriptions cache store is unavailable");
                None
            }
        }
    }

    fn ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.inner.config.cache.ttl_seconds.max(1))
    }

    async fn cache_prefix(&self) -> Result<String> {
        Ok(format!(
            "{}:{}",
            self.inner.config.cache.prefix,
            self.store.realm_key().await?
        ))
    }

    /// The catalog generation: part of every cache key, replaced by any catalog write.
    async fn generation(&self, cache: &laravel::cache::Repository, prefix: &str) -> String {
        let key = format!("{prefix}:generation");
        match cache.get::<String>(&key).await {
            Ok(Some(generation)) => generation,
            _ => {
                let generation = fresh_generation();
                if let Err(error) = cache
                    .put(
                        &key,
                        &generation,
                        std::time::Duration::from_secs(86_400 * 30),
                    )
                    .await
                {
                    tracing::warn!(%error, "writing the subscriptions catalog generation failed");
                }
                generation
            }
        }
    }

    /// The realm's catalog (cached).
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn catalog(&self) -> Result<Catalog> {
        self.enter(async move {
            if let Some(cache) = self.cache_store().await {
                let prefix = self.cache_prefix().await?;
                let generation = self.generation(&cache, &prefix).await;
                let key = format!("{prefix}:{generation}:catalog");
                if let Ok(Some(catalog)) = cache.get::<Catalog>(&key).await {
                    return Ok(catalog);
                }
                let catalog = self.load_catalog().await?;
                if let Err(error) = cache.put(&key, &catalog, self.ttl()).await {
                    tracing::warn!(%error, "caching the subscriptions catalog failed");
                }
                return Ok(catalog);
            }
            self.load_catalog().await
        })
        .await
    }

    pub(crate) async fn load_catalog(&self) -> Result<Catalog> {
        let connection = self.connection().await?;
        let store = &self.store;
        let plans = store.plans(&connection, false).await?;
        let ids: Vec<i64> = plans.iter().map(|plan| plan.id).collect();
        Ok(Catalog {
            categories: store.categories(&connection).await?,
            prices: store.prices(&connection, &ids).await?,
            plan_features: store.plan_features(&connection, &ids).await?,
            features: store.features(&connection).await?,
            plans,
        })
    }

    pub(crate) async fn rows(&self, subscriber: &Subscriber) -> Result<SubscriberRows> {
        if let Some(cache) = self.cache_store().await {
            let prefix = self.cache_prefix().await?;
            let generation = self.generation(&cache, &prefix).await;
            let key = format!("{prefix}:{generation}:facts:{}", subscriber.cache_key());
            if let Ok(Some(rows)) = cache.get::<SubscriberRows>(&key).await {
                return Ok(rows);
            }
            let rows = self.load_rows(subscriber).await?;
            if let Err(error) = cache.put(&key, &rows, self.ttl()).await {
                tracing::warn!(%error, "caching subscription facts failed");
            }
            return Ok(rows);
        }
        self.load_rows(subscriber).await
    }

    pub(crate) async fn load_rows(&self, subscriber: &Subscriber) -> Result<SubscriberRows> {
        let connection = self.connection().await?;
        let store = &self.store;
        let subscriptions = store.current_subscriptions(&connection, subscriber).await?;
        let ids: Vec<i64> = subscriptions.iter().map(|s| s.id).collect();
        Ok(SubscriberRows {
            addons: store.addons(&connection, &ids).await?,
            overrides: store.overrides(&connection, subscriber).await?,
            feature_trials: store.feature_trials(&connection, subscriber).await?,
            trial_scopes: store.trial_scopes(&connection, subscriber).await?,
            subscriptions,
        })
    }

    /// Forget the cached facts of a subscriber. Never fails (invariant I8).
    pub async fn forget_facts(&self, subscriber: &Subscriber) {
        let _ = self
            .enter(async move {
                self.forget_facts_here(subscriber).await;
                Ok(())
            })
            .await;
    }

    async fn forget_facts_here(&self, subscriber: &Subscriber) {
        let Some(cache) = self.cache_store().await else {
            return;
        };
        let Ok(prefix) = self.cache_prefix().await else {
            return;
        };
        let generation = self.generation(&cache, &prefix).await;
        let key = format!("{prefix}:{generation}:facts:{}", subscriber.cache_key());
        if let Err(error) = cache.forget(&key).await {
            tracing::warn!(%error, %subscriber, "forgetting subscription facts failed");
        }
    }

    /// Start a new catalog generation, which invalidates every cached catalog and fact of the
    /// realm. Never fails (invariant I8).
    pub async fn flush_cache(&self) {
        let _ = self
            .enter(async move {
                self.flush_cache_here().await;
                Ok(())
            })
            .await;
    }

    async fn flush_cache_here(&self) {
        let Some(cache) = self.cache_store().await else {
            return;
        };
        let Ok(prefix) = self.cache_prefix().await else {
            return;
        };
        let key = format!("{prefix}:generation");
        let generation = fresh_generation();
        if let Err(error) = cache
            .put(
                &key,
                &generation,
                std::time::Duration::from_secs(86_400 * 30),
            )
            .await
        {
            tracing::warn!(%error, "replacing the subscriptions catalog generation failed");
        }
    }

    // ----- facts ---------------------------------------------------------------------------

    /// The entitlement facts of a subscriber.
    pub(crate) fn facts(
        &self,
        catalog: &Catalog,
        subscriber: &Subscriber,
        rows: &SubscriberRows,
    ) -> Facts {
        let mut facts = Facts::empty(subscriber.clone());
        for subscription in &rows.subscriptions {
            let Some(plan) = catalog.plan_by_id(subscription.plan_id) else {
                continue;
            };
            let addons = rows
                .addons
                .iter()
                .filter(|addon| addon.subscription_id == subscription.id)
                .filter_map(|addon| {
                    catalog.plan_by_id(addon.plan_id).map(|plan| AddonFacts {
                        addon: addon.clone(),
                        plan: catalog.plan_facts(plan),
                    })
                })
                .collect();
            facts.subscriptions.push(SubscriptionFacts {
                subscription: subscription.clone(),
                plan: catalog.plan_facts(plan),
                addons,
            });
        }
        facts.overrides.clone_from(&rows.overrides);
        facts.feature_trials.clone_from(&rows.feature_trials);
        facts.used_trial_scopes.clone_from(&rows.trial_scopes);
        facts.fallback = self
            .inner
            .config
            .fallback_plans
            .get(&subscriber.kind)
            .and_then(|family| catalog.latest(family))
            .map(|plan| catalog.plan_facts(plan));
        facts
    }

    /// Whether `plan` is offered to `subscriber` (invariant I4): active, the newest version, a base
    /// plan, offered to the subscriber's type, and to one of its audiences (or to every audience);
    /// a private plan only to its owner. `listing` also requires the plan to be public. A plan the
    /// subscriber currently holds is always offered (renewals never dead-end).
    pub(crate) fn offered(
        plan: &Plan,
        subscriber: &Subscriber,
        audiences: &[String],
        held_plan_ids: &[i64],
        kind: PlanKind,
        listing: bool,
    ) -> bool {
        if held_plan_ids.contains(&plan.id) {
            return plan.is_active;
        }
        if !plan.is_active || !plan.is_latest || plan.kind != kind {
            return false;
        }
        if let Some(owner) = &plan.owner {
            return owner == subscriber;
        }
        if listing && !plan.is_public {
            return false;
        }
        if !plan.subscriber_types.contains(&subscriber.kind) {
            return false;
        }
        plan.all_audiences
            || plan
                .audiences
                .iter()
                .any(|audience| audiences.contains(audience))
    }

    // ----- writes --------------------------------------------------------------------------

    /// Write an audit row now (inside the transaction) and queue the event for after the commit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn emit(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        kind: EventKind,
        subscriber: &Subscriber,
        subscription_id: Option<i64>,
        from: Option<crate::model::Status>,
        to: Option<crate::model::Status>,
        data: Json,
        actor: Option<&str>,
    ) -> Result<()> {
        let now = Self::now();
        self.store
            .insert_audit(
                connection,
                &AuditEntry {
                    id: 0,
                    subscriber: subscriber.clone(),
                    subscription_id,
                    event: kind.as_str().to_owned(),
                    from_status: from.map(|s| s.as_str().to_owned()),
                    to_status: to.map(|s| s.as_str().to_owned()),
                    actor: actor.map(str::to_owned),
                    data: data.clone(),
                    created_at: now,
                },
            )
            .await?;
        outbox.touch(subscriber);
        outbox.records.push(Record {
            kind,
            subscriber: subscriber.clone(),
            subscription_id,
            from,
            to,
            data,
            occurred_at: now,
        });
        Ok(())
    }

    /// Run the outbox once the surrounding transaction (ours, or the caller's) commits:
    /// invalidate caches, then dispatch events. Never fails (invariant I8).
    pub(crate) async fn flush(&self, outbox: Outbox) {
        if outbox.records.is_empty() && outbox.subscribers.is_empty() && !outbox.catalog {
            return;
        }
        let service = self.clone();
        let work = move || async move {
            if outbox.catalog {
                service.flush_cache().await;
            }
            for subscriber in &outbox.subscribers {
                service.forget_facts(subscriber).await;
            }
            for record in &outbox.records {
                record.dispatch().await;
            }
            Ok(())
        };
        if laravel::context::Context::current().is_none() {
            let _ = work().await;
            return;
        }
        if let Err(error) = laravel::db::after_commit(work).await {
            tracing::warn!(%error, "running subscriptions after-commit work failed");
        }
    }

    /// Run `body` in a transaction on the realm's connection, then the outbox after the commit.
    pub(crate) async fn write<T, F>(&self, body: F) -> Result<T>
    where
        F: AsyncFnOnce(&Connection, &mut Outbox) -> Result<T>,
    {
        let connection = self.connection().await?;
        let mut outbox = Outbox::default();
        let value = connection
            .transaction(async |_tx| body(&connection, &mut outbox).await)
            .await?;
        self.flush(outbox).await;
        Ok(value)
    }

    /// Like [`write`](Self::write), for the hot, racing writes (usage counters): when the
    /// database cancels the transaction for a deadlock, a serialization failure or a lock wait
    /// timeout (MySQL does this to racing `INSERT IGNORE` + `UPDATE` pairs on one usage row),
    /// `body` runs again from the start, up to [`WRITE_ATTEMPTS`] times; only the outbox of the
    /// attempt that committed is flushed. Inside an outer transaction it runs once.
    pub(crate) async fn write_retrying<T, F>(&self, body: F) -> Result<T>
    where
        F: AsyncFnOnce(&Connection, &mut Outbox) -> Result<T> + Clone,
    {
        let connection = self.connection().await?;
        let mut attempt = 1;
        loop {
            let mut outbox = Outbox::default();
            let mut root = false;
            let body = body.clone();
            let result = connection
                .transaction(async |tx| {
                    root = tx.level() == 1;
                    body(&connection, &mut outbox).await
                })
                .await;
            match result {
                Ok(value) => {
                    self.flush(outbox).await;
                    return Ok(value);
                }
                Err(error) if root && attempt < WRITE_ATTEMPTS && is_retryable(&error) => {
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// How many times a write transaction runs when the database cancels it for a deadlock, a
/// serialization failure or a lock wait timeout.
pub(crate) const WRITE_ATTEMPTS: u32 = 10;

/// Whether the database cancelled the transaction in a way that running it again can fix.
fn is_retryable(error: &laravel::Error) -> bool {
    use laravel::db::{DatabaseError, ErrorKind};

    error
        .downcast_ref::<DatabaseError>()
        .and_then(DatabaseError::as_server_error)
        .is_some_and(|server| {
            matches!(server.kind, ErrorKind::Deadlock | ErrorKind::SerializationFailure)
                // MySQL's lock wait timeout.
                || server.mysql_errno == Some(1205)
        })
}

/// A generation token that is new on every call: the real clock (not the application's, which
/// tests freeze), the process and a counter.
fn fresh_generation() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{nanos:x}-{:x}-{count:x}", std::process::id())
}
