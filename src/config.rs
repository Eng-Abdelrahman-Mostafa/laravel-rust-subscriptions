//! The `SubscriptionsConfig` section.
//!
//! The service provider registers it from the environment in its `config` hook, so an application
//! can change any field afterwards:
//!
//! ```no_run
//! # use laravel::Application;
//! Application::configure().with_config(|config, _| {
//!     let subscriptions = config.section_mut::<subscriptions::SubscriptionsConfig>();
//!     subscriptions.timezone = "Africa/Cairo".into();
//!     subscriptions.fallback_plans.insert("tenant".into(), "free".into());
//! })
//! # ;
//! ```
//!
//! | Variable | Field | Default |
//! | --- | --- | --- |
//! | `SUBSCRIPTIONS_CONNECTION` | `realm = Realm::Named(..)` | the scoped default connection |
//! | `SUBSCRIPTIONS_REALM` | `default`, `central`, `tenant` (`tenancy` feature) | `default` |
//! | `SUBSCRIPTIONS_TABLE_PREFIX` | `table_prefix` | `subs_` |
//! | `SUBSCRIPTIONS_TIMEZONE` | `timezone` | `UTC` |
//! | `SUBSCRIPTIONS_TRIALS` | `trials_enabled` | `true` |
//! | `SUBSCRIPTIONS_TRIAL_DAYS` | `default_trial_days` | `0` |
//! | `SUBSCRIPTIONS_GRACE_DAYS` | `grace_days` | `5` |
//! | `SUBSCRIPTIONS_SUSPEND_DAYS` | `suspend_days` | `30` |
//! | `SUBSCRIPTIONS_CACHE_STORE` | `cache.store` | the default store |
//! | `SUBSCRIPTIONS_CACHE_TTL` | `cache.ttl_seconds` | `300` |
//! | `SUBSCRIPTIONS_CACHE` | `cache.enabled` | `true` |

use std::collections::BTreeMap;

use laravel::config::Env;

use crate::sql::validate_identifier;

/// Which database connection the subscription tables live on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Realm {
    /// The scoped default connection when a call runs. Inside a tenant scope of the tenancy
    /// package this is the tenant's database.
    #[default]
    Default,
    /// A named connection from `config/database`.
    Named(String),
    /// The tenancy package's central connection (SaaS plans of tenants). `tenancy` feature.
    #[cfg(feature = "tenancy")]
    Central,
    /// The current tenant's connection (plans of the tenant's own users). Outside a tenant scope
    /// every call fails. `tenancy` feature.
    #[cfg(feature = "tenancy")]
    Tenant,
}

impl Realm {
    /// The scope a service on this realm works in unless told otherwise:
    /// [`Scope::Central`](crate::Scope::Central) for `Realm::Central` (its rows are the central
    /// application's even when a tenant request reads them), [`Scope::Current`](crate::Scope::Current)
    /// otherwise.
    #[must_use]
    pub fn default_scope(&self) -> crate::Scope {
        match self {
            #[cfg(feature = "tenancy")]
            Realm::Central => crate::Scope::Central,
            _ => crate::Scope::Current,
        }
    }
}

/// Entitlement facts caching.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheConfig {
    /// Whether facts are cached at all.
    pub enabled: bool,
    /// The cache store; `None` is the default store.
    pub store: Option<String>,
    /// How long cached facts live, in seconds.
    pub ttl_seconds: u64,
    /// The key prefix.
    pub prefix: String,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            store: None,
            ttl_seconds: 300,
            prefix: "subscriptions".into(),
        }
    }
}

/// HTTP status codes of the denial responses, per code.
///
/// The defaults avoid `402`: SPAs commonly send any `402` or `410` to a "site unavailable" page, so
/// a locked feature answered with `402` would look like the whole site is down.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpConfig {
    /// `FEATURE_LOCKED`: the plan doesn't include the feature. Default `403`.
    pub feature_locked: u16,
    /// `QUOTA_EXCEEDED`: the limit is used up. Default `429`.
    pub quota_exceeded: u16,
    /// `SUBSCRIPTION_REQUIRED`: the subscriber has no subscription. Default `403`.
    pub subscription_required: u16,
    /// `SUBSCRIPTION_INACTIVE`: the subscription is suspended, paused or expired. Default `423`.
    pub subscription_inactive: u16,
    /// `SUBSCRIBER_UNKNOWN`: the request has no subscriber (not signed in). Default `401`.
    pub subscriber_unknown: u16,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            feature_locked: 403,
            quota_exceeded: 429,
            subscription_required: 403,
            subscription_inactive: 423,
            subscriber_unknown: 401,
        }
    }
}

/// The per-owner settings of the package: the same fields as [`SubscriptionsConfig`], resolved for
/// an owner with [`SubscriptionsConfig::resolve`] (`SubscriptionsSettings::resolve(&scope)`).
pub type SubscriptionsSettings = SubscriptionsConfig;

/// The configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscriptionsConfig {
    /// Where the tables live.
    pub realm: Realm,
    /// The table name prefix (`subs_plans`, `subs_subscriptions`, ...).
    pub table_prefix: String,
    /// The timezone for calendar math (days, months, usage resets).
    pub timezone: String,
    /// The default locale for names in invoices and messages.
    pub locale: String,
    /// Whether plan trials are offered at all.
    pub trials_enabled: bool,
    /// The trial length of plans whose `trial_days` is `None`.
    pub default_trial_days: u32,
    /// Grace days after an unpaid period end, for plans that don't set their own.
    pub grace_days: u32,
    /// Days suspended after grace before a subscription expires.
    pub suspend_days: u32,
    /// Days before a period ends to send `RenewalReminder` (each once), largest first.
    pub renewal_reminder_days: Vec<u32>,
    /// Days before a trial ends to send `TrialEnding` (each once), largest first.
    pub trial_reminder_days: Vec<u32>,
    /// Days after an unpaid period end to send `DunningReminder` (each once), smallest first.
    pub dunning_days: Vec<u32>,
    /// A fallback plan family per subscriber type: used while a subscriber has no entitled
    /// subscription, and what [`ensure_subscription`](crate::Subscriptions::ensure_subscription)
    /// subscribes it to.
    pub fallback_plans: BTreeMap<String, String>,
    /// The most periods one renewal may pay for.
    pub max_periods: u32,
    /// Whether the scheduled job renews subscriptions with `auto_renew` when their period ends.
    pub auto_renew: bool,
    /// Invoice numbers' prefix.
    pub invoice_prefix: String,
    /// Facts caching.
    pub cache: CacheConfig,
    /// HTTP denial statuses.
    pub http: HttpConfig,
}

impl Default for SubscriptionsConfig {
    fn default() -> Self {
        Self {
            realm: Realm::Default,
            table_prefix: "subs_".into(),
            timezone: "UTC".into(),
            locale: "en".into(),
            trials_enabled: true,
            default_trial_days: 0,
            grace_days: 5,
            suspend_days: 30,
            renewal_reminder_days: vec![7, 3, 1],
            trial_reminder_days: vec![3, 1],
            dunning_days: vec![0, 3],
            fallback_plans: BTreeMap::new(),
            max_periods: 36,
            auto_renew: true,
            invoice_prefix: "SUB-".into(),
            cache: CacheConfig::default(),
            http: HttpConfig::default(),
        }
    }
}

impl SubscriptionsConfig {
    /// The configuration from the environment (see the module docs), defaults elsewhere.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let mut config = Self::default();
        if let Some(connection) = env.get::<String>("SUBSCRIPTIONS_CONNECTION")
            && !connection.is_empty()
        {
            config.realm = Realm::Named(connection);
        }
        if let Some(realm) = env.get::<String>("SUBSCRIPTIONS_REALM") {
            match realm.to_ascii_lowercase().as_str() {
                #[cfg(feature = "tenancy")]
                "central" => config.realm = Realm::Central,
                #[cfg(feature = "tenancy")]
                "tenant" => config.realm = Realm::Tenant,
                "default" => config.realm = Realm::Default,
                _ => {}
            }
        }
        if let Some(prefix) = env.get::<String>("SUBSCRIPTIONS_TABLE_PREFIX") {
            config.table_prefix = prefix;
        }
        if let Some(timezone) = env.get::<String>("SUBSCRIPTIONS_TIMEZONE") {
            config.timezone = timezone;
        }
        if let Some(enabled) = env.get::<bool>("SUBSCRIPTIONS_TRIALS") {
            config.trials_enabled = enabled;
        }
        if let Some(days) = env.get::<u32>("SUBSCRIPTIONS_TRIAL_DAYS") {
            config.default_trial_days = days;
        }
        if let Some(days) = env.get::<u32>("SUBSCRIPTIONS_GRACE_DAYS") {
            config.grace_days = days;
        }
        if let Some(days) = env.get::<u32>("SUBSCRIPTIONS_SUSPEND_DAYS") {
            config.suspend_days = days;
        }
        if let Some(store) = env.get::<String>("SUBSCRIPTIONS_CACHE_STORE")
            && !store.is_empty()
        {
            config.cache.store = Some(store);
        }
        if let Some(ttl) = env.get::<u64>("SUBSCRIPTIONS_CACHE_TTL") {
            config.cache.ttl_seconds = ttl;
        }
        if let Some(enabled) = env.get::<bool>("SUBSCRIPTIONS_CACHE") {
            config.cache.enabled = enabled;
        }
        config
    }

    /// The effective settings of `scope`'s owner: the application's configuration section (or the
    /// defaults outside an application), then the central values of the registered
    /// [`SettingsProviders`](crate::overrides::SettingsProviders), then (for a tenant) the
    /// tenant's values except centrally locked keys. A service applies the same settings to
    /// every call it runs in that scope.
    ///
    /// # Errors
    ///
    /// A provider's error, or [`SubscriptionError::Invalid`](crate::SubscriptionError::Invalid)
    /// naming a stored value that doesn't parse.
    pub async fn resolve(scope: &crate::Scope) -> crate::Result<SubscriptionsConfig> {
        use crate::overrides::SettingsProviders;

        let (config, providers) = if laravel::context::Context::current().is_some() {
            let config = laravel::config()
                .get::<SubscriptionsConfig>()
                .cloned()
                .unwrap_or_default();
            let providers = match laravel::container::resolve::<SettingsProviders>().await {
                Ok(providers) => (*providers).clone(),
                Err(_) => SettingsProviders::defaults(),
            };
            (config, providers)
        } else {
            (
                SubscriptionsConfig::default(),
                SettingsProviders::defaults(),
            )
        };
        Self::resolve_with(&config, &providers, &scope.owner()).await
    }

    /// The effective settings of `owner` from an explicit configuration and providers.
    ///
    /// # Errors
    ///
    /// As [`resolve`](Self::resolve).
    pub async fn resolve_with(
        config: &SubscriptionsConfig,
        providers: &crate::overrides::SettingsProviders,
        owner: &crate::Owner,
    ) -> crate::Result<SubscriptionsConfig> {
        let mut config = config.clone();
        let overrides = providers.resolve(owner, crate::overrides::GROUP).await?;
        if !overrides.is_empty() {
            config.apply(&overrides)?;
        }
        Ok(config)
    }

    /// Apply per-owner overrides (a JSON object from the [settings providers](crate::overrides)):
    /// `trials_enabled`, `default_trial_days`, `grace_days`, `suspend_days`,
    /// `renewal_reminder_days`, `trial_reminder_days`, `dunning_days`, `auto_renew`,
    /// `max_periods`, `invoice_prefix`, `timezone`, `locale`, `fallback_plans` (an object of
    /// subscriber type → plan family) and `http` (an object of denial statuses:
    /// `feature_locked`, `quota_exceeded`, `subscription_required`, `subscription_inactive`,
    /// `subscriber_unknown`). Numbers and booleans may also be given as strings. Unknown keys are
    /// ignored; nothing changes when a value is invalid.
    ///
    /// # Errors
    ///
    /// [`SubscriptionError::Invalid`](crate::SubscriptionError::Invalid) naming the key whose value
    /// doesn't parse.
    pub fn apply(
        &mut self,
        overrides: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), crate::SubscriptionError> {
        let mut next = self.clone();
        for (key, value) in overrides {
            match key.as_str() {
                "trials_enabled" => next.trials_enabled = flag(key, value)?,
                "auto_renew" => next.auto_renew = flag(key, value)?,
                "default_trial_days" => next.default_trial_days = number(key, value)?,
                "grace_days" => next.grace_days = number(key, value)?,
                "suspend_days" => next.suspend_days = number(key, value)?,
                "max_periods" => next.max_periods = number(key, value)?,
                "renewal_reminder_days" => next.renewal_reminder_days = days(key, value)?,
                "trial_reminder_days" => next.trial_reminder_days = days(key, value)?,
                "dunning_days" => next.dunning_days = days(key, value)?,
                "invoice_prefix" => next.invoice_prefix = string(key, value)?,
                "timezone" => {
                    let timezone = string(key, value)?;
                    if laravel::time::Timestamp::UNIX_EPOCH
                        .in_tz(&timezone)
                        .is_err()
                    {
                        return Err(invalid(key, "an unknown time zone"));
                    }
                    next.timezone = timezone;
                }
                "locale" => next.locale = string(key, value)?,
                "fallback_plans" => {
                    let serde_json::Value::Object(map) = value else {
                        return Err(invalid(key, "an object of subscriber type to plan family"));
                    };
                    let mut plans = BTreeMap::new();
                    for (kind, family) in map {
                        plans.insert(kind.clone(), string(key, family)?);
                    }
                    next.fallback_plans = plans;
                }
                "http" => {
                    let serde_json::Value::Object(map) = value else {
                        return Err(invalid(key, "an object of denial statuses"));
                    };
                    for (code, status) in map {
                        let status: u16 = number(&format!("http.{code}"), status)?;
                        if !(400..=599).contains(&status) {
                            return Err(invalid(&format!("http.{code}"), "a 4xx or 5xx status"));
                        }
                        match code.as_str() {
                            "feature_locked" => next.http.feature_locked = status,
                            "quota_exceeded" => next.http.quota_exceeded = status,
                            "subscription_required" => next.http.subscription_required = status,
                            "subscription_inactive" => next.http.subscription_inactive = status,
                            "subscriber_unknown" => next.http.subscriber_unknown = status,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        *self = next;
        Ok(())
    }

    /// The full name of table `name` (`plans` → `subs_plans`).
    ///
    /// # Errors
    ///
    /// Fails when the prefix makes an invalid identifier.
    pub fn table(&self, name: &str) -> Result<String, crate::SubscriptionError> {
        let full = format!("{}{name}", self.table_prefix);
        validate_identifier(&full)?;
        Ok(full)
    }

    /// The table name without validation (migrations validate once, up front).
    #[must_use]
    pub(crate) fn table_name(&self, name: &str) -> String {
        format!("{}{name}", self.table_prefix)
    }
}

fn invalid(key: &str, expected: &str) -> crate::SubscriptionError {
    crate::SubscriptionError::Invalid(format!("setting `{key}`: expected {expected}"))
}

fn flag(key: &str, value: &serde_json::Value) -> Result<bool, crate::SubscriptionError> {
    match value {
        serde_json::Value::Bool(flag) => Ok(*flag),
        serde_json::Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(invalid(key, "a boolean")),
        },
        serde_json::Value::Number(number) if number.as_u64() == Some(0) => Ok(false),
        serde_json::Value::Number(number) if number.as_u64() == Some(1) => Ok(true),
        _ => Err(invalid(key, "a boolean")),
    }
}

fn number<T: TryFrom<u64>>(
    key: &str,
    value: &serde_json::Value,
) -> Result<T, crate::SubscriptionError> {
    let raw = match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    };
    raw.and_then(|raw| T::try_from(raw).ok())
        .ok_or_else(|| invalid(key, "a non-negative whole number"))
}

fn days(key: &str, value: &serde_json::Value) -> Result<Vec<u32>, crate::SubscriptionError> {
    match value {
        serde_json::Value::Array(items) => items.iter().map(|item| number(key, item)).collect(),
        serde_json::Value::String(text) => text
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| number(key, &serde_json::Value::String(part.to_owned())))
            .collect(),
        _ => Err(invalid(key, "a list of day counts")),
    }
}

fn string(key: &str, value: &serde_json::Value) -> Result<String, crate::SubscriptionError> {
    match value {
        serde_json::Value::String(text) => Ok(text.clone()),
        _ => Err(invalid(key, "a string")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_prefixed_and_validated() {
        let mut config = SubscriptionsConfig::default();
        assert_eq!(config.table("plans").unwrap(), "subs_plans");
        config.table_prefix = "bad-".into();
        assert!(config.table("plans").is_err());
        assert_eq!(HttpConfig::default().quota_exceeded, 429);
        assert_ne!(HttpConfig::default().feature_locked, 402);
    }

    #[test]
    fn overrides_apply_per_key_and_refuse_bad_values() {
        let mut config = SubscriptionsConfig::default();
        let overrides = serde_json::json!({
            "grace_days": 10, "suspend_days": "15", "trials_enabled": "false", "auto_renew": false,
            "dunning_days": "0, 2, 5", "renewal_reminder_days": [3], "invoice_prefix": "ACME-",
            "timezone": "Africa/Cairo", "locale": "ar", "fallback_plans": {"user": "free"},
            "http": {"quota_exceeded": 403}, "unknown": 1
        });
        config.apply(overrides.as_object().unwrap()).unwrap();
        assert_eq!(config.grace_days, 10);
        assert_eq!(config.suspend_days, 15);
        assert!(!config.trials_enabled && !config.auto_renew);
        assert_eq!(config.dunning_days, vec![0, 2, 5]);
        assert_eq!(config.renewal_reminder_days, vec![3]);
        assert_eq!(config.invoice_prefix, "ACME-");
        assert_eq!(config.fallback_plans["user"], "free");
        assert_eq!(config.http.quota_exceeded, 403);
        let before = config.clone();
        for bad in [
            serde_json::json!({"grace_days": -1}),
            serde_json::json!({"grace_days": 1, "trials_enabled": "maybe"}),
            serde_json::json!({"timezone": "Mars/Base"}),
            serde_json::json!({"http": {"feature_locked": 200}}),
            serde_json::json!({"fallback_plans": "free"}),
        ] {
            assert!(config.apply(bad.as_object().unwrap()).is_err(), "{bad}");
        }
        assert_eq!(config, before, "nothing changes on error");
    }
}
