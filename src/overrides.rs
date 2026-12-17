//! Settings per owner: values from code, the environment or a database table that override the
//! configuration for the central application and for each tenant.
//!
//! A [`SettingsProvider`] answers one question: *which values of settings group `group` are
//! stored for this [`Owner`]?* The crate merges the answers in layers:
//!
//! 1. the configuration section (code defaults, then `SUBSCRIPTIONS_*` variables);
//! 2. every provider's **central** values, in the order the providers were added;
//! 3. inside a tenant scope, every provider's values **for that tenant**, except keys a central
//!    value marked `locked` (the platform enforces them).
//!
//! The group of this crate is `subscriptions`; a provider can serve several crates' groups.
//!
//! | Provider | Where values come from |
//! |---|---|
//! | [`StaticSettings`] | code |
//! | [`EnvSettings`] | `SUBSCRIPTIONS__CURRENCY` (central), `SUBSCRIPTIONS__TENANT_7__CURRENCY` (tenant `7`) |
//! | [`TenantDataSettings`] | the tenant's `data.subscriptions` object (`tenancy` feature) |
//! | [`DatabaseSettings`] | a `spatie/laravel-settings` table: `id, group, name, locked, payload, timestamps`  |
//! | [`CachedSettings`] | wraps any provider with a time-limited cache |
//!
//! Implement the trait for anything else (a remote config service, a JSON file).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Map, Value};

use crate::error::Result;
use crate::scope::Owner;

/// The settings group of this crate: providers are asked for `subscriptions`.
pub const GROUP: &str = "subscriptions";

/// One stored value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SettingValue {
    /// The value (JSON).
    pub value: Value,
    /// For a central value: tenants can't override it.
    pub locked: bool,
}

impl SettingValue {
    /// An unlocked value.
    #[must_use]
    pub fn new(value: Value) -> SettingValue {
        SettingValue {
            value,
            locked: false,
        }
    }

    /// A locked value.
    #[must_use]
    pub fn locked(value: Value) -> SettingValue {
        SettingValue {
            value,
            locked: true,
        }
    }
}

/// The values one provider has for one owner and group, by setting name.
pub type SettingsMap = BTreeMap<String, SettingValue>;

/// A source of per-owner setting values. See the [module docs](self).
#[async_trait]
pub trait SettingsProvider: Send + Sync + 'static {
    /// The values of `group` stored for `owner`; settings it has nothing for are left out.
    ///
    /// # Errors
    ///
    /// The source's errors (a failed query). The layered lookup fails with it: a value that can't
    /// be read is never silently replaced by a default.
    async fn load(&self, owner: &Owner, group: &str) -> Result<SettingsMap>;

    /// A short name for logs.
    fn name(&self) -> &'static str {
        "custom"
    }
}

/// The providers of an application, in order. The service provider registers one in the
/// container; build your own for code outside an application.
#[derive(Clone, Default)]
pub struct SettingsProviders {
    providers: Vec<Arc<dyn SettingsProvider>>,
}

impl std::fmt::Debug for SettingsProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.providers.iter().map(|provider| provider.name()))
            .finish()
    }
}

impl SettingsProviders {
    /// No providers.
    #[must_use]
    pub fn new() -> SettingsProviders {
        SettingsProviders::default()
    }

    /// Add a provider after the ones already added (it wins over them).
    #[must_use]
    pub fn with(mut self, provider: impl SettingsProvider) -> SettingsProviders {
        self.providers.push(Arc::new(provider));
        self
    }

    /// Add a shared provider.
    #[must_use]
    pub fn with_arc(mut self, provider: Arc<dyn SettingsProvider>) -> SettingsProviders {
        self.providers.push(provider);
        self
    }

    /// The providers an application gets when it registers none: [`TenantDataSettings`] with
    /// the `tenancy` feature (a tenant's `data.<group>`), nothing otherwise.
    #[must_use]
    pub fn defaults() -> SettingsProviders {
        #[cfg(feature = "tenancy")]
        return SettingsProviders::new().with(TenantDataSettings::new());
        #[cfg(not(feature = "tenancy"))]
        return SettingsProviders::new();
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// The merged overrides of `group` for `owner`, as a JSON object: central values first, then
    /// (for a tenant) the tenant's values except centrally locked keys.
    ///
    /// # Errors
    ///
    /// The first provider error.
    pub async fn resolve(&self, owner: &Owner, group: &str) -> Result<Map<String, Value>> {
        let mut merged = Map::new();
        let mut locked = Vec::new();
        for provider in &self.providers {
            for (name, value) in provider.load(&Owner::Central, group).await? {
                if value.locked {
                    locked.push(name.clone());
                }
                merged.insert(name, value.value);
            }
        }
        if !owner.is_central() {
            for provider in &self.providers {
                for (name, value) in provider.load(owner, group).await? {
                    if locked.contains(&name) {
                        tracing::debug!(%owner, group, setting = %name, "ignoring a tenant value of a locked setting");
                        continue;
                    }
                    merged.insert(name, value.value);
                }
            }
        }
        Ok(merged)
    }
}

/// Values set in code.
///
/// ```
/// use subscriptions::overrides::StaticSettings;
/// use subscriptions::scope::Owner;
/// use serde_json::json;
///
/// let settings = StaticSettings::new()
///     .set(Owner::Central, "subscriptions", "timezone", json!("UTC"))
///     .lock(Owner::Central, "subscriptions", "trials_enabled", json!(true))
///     .set(Owner::Tenant("7".into()), "subscriptions", "timezone", json!("Africa/Cairo"));
/// ```
#[derive(Debug, Clone, Default)]
pub struct StaticSettings {
    values: BTreeMap<(Owner, String), SettingsMap>,
}

impl StaticSettings {
    /// No values.
    #[must_use]
    pub fn new() -> StaticSettings {
        StaticSettings::default()
    }

    /// Set `group.name` for `owner`.
    #[must_use]
    pub fn set(mut self, owner: Owner, group: &str, name: &str, value: Value) -> StaticSettings {
        self.insert(owner, group, name, SettingValue::new(value));
        self
    }

    /// Set `group.name` for `owner`, locked (meaningful for central values).
    #[must_use]
    pub fn lock(mut self, owner: Owner, group: &str, name: &str, value: Value) -> StaticSettings {
        self.insert(owner, group, name, SettingValue::locked(value));
        self
    }

    fn insert(&mut self, owner: Owner, group: &str, name: &str, value: SettingValue) {
        self.values
            .entry((owner, group.to_owned()))
            .or_default()
            .insert(name.to_owned(), value);
    }
}

#[async_trait]
impl SettingsProvider for StaticSettings {
    async fn load(&self, owner: &Owner, group: &str) -> Result<SettingsMap> {
        Ok(self
            .values
            .get(&(owner.clone(), group.to_owned()))
            .cloned()
            .unwrap_or_default())
    }

    fn name(&self) -> &'static str {
        "static"
    }
}

/// Values from environment variables: `SUBSCRIPTIONS__GRACE_DAYS=10` for the central application,
/// `SUBSCRIPTIONS__TENANT_7__GRACE_DAYS=10` for tenant `7` (group uppercased, double underscores, the
/// setting name lowercased). A value that parses as JSON is used as JSON (`true`, `15`,
/// `["a"]`), anything else as a string. `SUBSCRIPTIONS__LOCKED__TRIALS_ENABLED` sets a locked central value.
///
/// The single-underscore `SUBSCRIPTIONS_*` variables stay the configuration layer.
#[derive(Debug, Clone, Default)]
pub struct EnvSettings {
    vars: Option<BTreeMap<String, String>>,
}

impl EnvSettings {
    /// Read the process environment on every lookup.
    #[must_use]
    pub fn new() -> EnvSettings {
        EnvSettings::default()
    }

    /// Read these variables instead of the process environment (tests, dotenv maps).
    #[must_use]
    pub fn from_vars<K: Into<String>, V: Into<String>>(
        vars: impl IntoIterator<Item = (K, V)>,
    ) -> EnvSettings {
        EnvSettings {
            vars: Some(
                vars.into_iter()
                    .map(|(key, value)| (key.into(), value.into()))
                    .collect(),
            ),
        }
    }

    fn vars(&self) -> Vec<(String, String)> {
        match &self.vars {
            Some(vars) => vars.clone().into_iter().collect(),
            None => std::env::vars().collect(),
        }
    }
}

fn env_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
}

#[async_trait]
impl SettingsProvider for EnvSettings {
    async fn load(&self, owner: &Owner, group: &str) -> Result<SettingsMap> {
        let group = group.to_ascii_uppercase();
        let mut map = SettingsMap::new();
        for (key, raw) in self.vars() {
            let Some(rest) = key.strip_prefix(&format!("{group}__")) else {
                continue;
            };
            match owner {
                Owner::Central => {
                    if let Some(name) = rest.strip_prefix("LOCKED__") {
                        map.insert(
                            name.to_ascii_lowercase(),
                            SettingValue::locked(env_value(&raw)),
                        );
                    } else if !rest.starts_with("TENANT_") {
                        map.entry(rest.to_ascii_lowercase())
                            .or_insert_with(|| SettingValue::new(env_value(&raw)));
                    }
                }
                Owner::Tenant(id) => {
                    let prefix = format!("TENANT_{}__", id.to_ascii_uppercase());
                    if let Some(name) = rest.strip_prefix(&prefix) {
                        map.insert(
                            name.to_ascii_lowercase(),
                            SettingValue::new(env_value(&raw)),
                        );
                    }
                }
            }
        }
        Ok(map)
    }

    fn name(&self) -> &'static str {
        "env"
    }
}

/// Values from the tenant's own record: the object under `data.<group>` (`data.subscriptions`). Central
/// lookups get nothing. `tenancy` feature.
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone, Copy, Default)]
pub struct TenantDataSettings;

#[cfg(feature = "tenancy")]
impl TenantDataSettings {
    /// The provider.
    #[must_use]
    pub fn new() -> TenantDataSettings {
        TenantDataSettings
    }
}

#[cfg(feature = "tenancy")]
#[async_trait]
impl SettingsProvider for TenantDataSettings {
    async fn load(&self, owner: &Owner, group: &str) -> Result<SettingsMap> {
        let Owner::Tenant(id) = owner else {
            return Ok(SettingsMap::new());
        };
        let tenant = match tenancy::current() {
            Some(current) if current.id.to_string() == *id => Some((*current).clone()),
            _ => match tenancy::Tenancy::current_instance().await {
                Ok(tenancy) => match tenancy::TenantId::parse(tenancy.config().id_kind, id) {
                    Ok(tenant_id) => tenancy.store().find(&tenant_id).await?,
                    Err(_) => None,
                },
                Err(_) => None,
            },
        };
        let mut map = SettingsMap::new();
        if let Some(Value::Object(values)) =
            tenant.and_then(|tenant| tenant.data.get(group).cloned())
        {
            for (name, value) in values {
                map.insert(name, SettingValue::new(value));
            }
        }
        Ok(map)
    }

    fn name(&self) -> &'static str {
        "tenant_data"
    }
}

/// Wraps a provider with a per-owner, per-group cache that lives `ttl`.
pub struct CachedSettings<P> {
    inner: P,
    ttl: Duration,
    entries: Mutex<HashMap<(Owner, String), (Instant, SettingsMap)>>,
}

impl<P> std::fmt::Debug for CachedSettings<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedSettings")
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl<P: SettingsProvider> CachedSettings<P> {
    /// Cache `inner`'s answers for 60 seconds.
    #[must_use]
    pub fn new(inner: P) -> CachedSettings<P> {
        CachedSettings {
            inner,
            ttl: Duration::from_secs(60),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// How long an answer is reused.
    #[must_use]
    pub fn ttl(mut self, ttl: Duration) -> CachedSettings<P> {
        self.ttl = ttl;
        self
    }

    /// Drop every cached answer (call after changing stored values).
    pub fn forget_all(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Drop the cached answers of `owner`.
    pub fn forget(&self, owner: &Owner) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(cached, _), _| cached != owner);
    }
}

#[async_trait]
impl<P: SettingsProvider> SettingsProvider for CachedSettings<P> {
    async fn load(&self, owner: &Owner, group: &str) -> Result<SettingsMap> {
        let key = (owner.clone(), group.to_owned());
        if let Some((at, map)) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            && at.elapsed() < self.ttl
        {
            return Ok(map.clone());
        }
        let map = self.inner.load(owner, group).await?;
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, (Instant::now(), map.clone()));
        Ok(map)
    }

    fn name(&self) -> &'static str {
        self.inner.name()
    }
}

pub use database::{DatabaseSettings, TenantRows};

mod database {
    use async_trait::async_trait;
    use laravel::db::{AssertSqlSafe, Connection, Driver};
    use serde_json::Value;

    use super::{SettingValue, SettingsMap, SettingsProvider};
    use crate::error::{Result, SubscriptionError};
    use crate::scope::{Owner, Scope};

    /// Where [`DatabaseSettings`] keeps a tenant's rows.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum TenantRows {
        /// [`TenantRows::TenantDatabase`] when laravel-rust-tenants gives each tenant a database
        /// or schema of its own, [`TenantRows::CentralTable`] otherwise (one database, row-level
        /// security, hybrid, or no tenancy).
        #[default]
        Auto,
        /// In the `settings` table of the tenant's own database, under the plain group name, as
        /// stancl/tenancy + spatie/laravel-settings apps keep them.
        TenantDatabase,
        /// In the central table, under the group name made from the tenant template
        /// (`tenant:{tenant}:{group}` by default), since the table has no tenant column.
        CentralTable,
    }

    /// Values in a `spatie/laravel-settings` table:
    ///
    /// ```sql
    /// CREATE TABLE settings (
    ///   id BIGINT PRIMARY KEY, "group" VARCHAR(255), name VARCHAR(255),
    ///   locked BOOLEAN DEFAULT FALSE, payload JSON, created_at TIMESTAMP NULL,
    ///   updated_at TIMESTAMP NULL, UNIQUE ("group", name)
    /// );
    /// ```
    ///
    /// `payload` holds the JSON-encoded value (`"UTC"`, `true`, `15`), as spatie writes it.
    /// Central values are the rows of group `subscriptions` in the central database. A tenant's values
    /// are, per [`TenantRows`], the rows of group `subscriptions` in its own database, or the rows of
    /// group `tenant:<id>:subscriptions` in the central table. A row's `locked` makes a central value
    /// final for tenants.
    ///
    /// An application migrated from PHP keeps using its table. A new one can create it with
    /// [`migrations`](crate::overrides::DatabaseSettings::migrations).
    #[derive(Debug, Clone)]
    pub struct DatabaseSettings {
        table: String,
        connection: Option<String>,
        tenant_rows: TenantRows,
        tenant_group: String,
    }

    impl Default for DatabaseSettings {
        fn default() -> Self {
            DatabaseSettings::new()
        }
    }

    impl DatabaseSettings {
        /// The `settings` table, central rows on the central connection.
        #[must_use]
        pub fn new() -> DatabaseSettings {
            DatabaseSettings {
                table: "settings".into(),
                connection: None,
                tenant_rows: TenantRows::Auto,
                tenant_group: "tenant:{tenant}:{group}".into(),
            }
        }

        /// Another table name (letters, digits and `_`).
        ///
        /// # Panics
        ///
        /// Panics on an invalid name.
        #[must_use]
        pub fn table(mut self, table: &str) -> DatabaseSettings {
            assert!(
                !table.is_empty()
                    && table
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.'),
                "invalid settings table name `{table}`"
            );
            self.table = table.to_owned();
            self
        }

        /// Read central rows (and [`TenantRows::CentralTable`] rows) on this named connection
        /// instead of the central one.
        #[must_use]
        pub fn connection(mut self, name: impl Into<String>) -> DatabaseSettings {
            self.connection = Some(name.into());
            self
        }

        /// Where tenants' rows are.
        #[must_use]
        pub fn tenant_rows(mut self, rows: TenantRows) -> DatabaseSettings {
            self.tenant_rows = rows;
            self
        }

        /// The group name of a tenant's rows in the central table; `{tenant}` and `{group}` are
        /// replaced. Default `tenant:{tenant}:{group}`.
        #[must_use]
        pub fn tenant_group(mut self, template: impl Into<String>) -> DatabaseSettings {
            self.tenant_group = template.into();
            self
        }

        /// The migration creating the spatie table, for an application that has none: add it to
        /// the central migrations, and to the tenant migrations with
        /// [`TenantRows::TenantDatabase`].
        #[must_use]
        pub fn migrations() -> laravel::db::Migrations {
            crate::migrations::settings_table()
        }

        /// Store `group.name` for `owner` (insert or replace), as an admin screen would.
        ///
        /// # Errors
        ///
        /// The database's errors; [`SubscriptionError::Invalid`] for an unknown tenant.
        pub async fn put(
            &self,
            owner: &Owner,
            group: &str,
            name: &str,
            value: &Value,
            locked: bool,
        ) -> Result<()> {
            let (scope, connection, group) = self.place(owner, group).await;
            let payload = serde_json::to_string(value)
                .map_err(|error| SubscriptionError::Invalid(error.to_string()))?;
            let table = self.table.clone();
            scope
                .run(async move {
                    let connection = open(connection.as_deref())?;
                    let driver = connection.driver();
                    let updated = connection
                        .query(AssertSqlSafe(format!(
                            "UPDATE {table} SET payload = {}, locked = {}, updated_at = CURRENT_TIMESTAMP WHERE {} = {} AND name = {}",
                            json_param(driver, 1),
                            param(driver, 2),
                            group_column(driver),
                            param(driver, 3),
                            param(driver, 4),
                        )))
                        .bind(payload.clone())
                        .bind(locked)
                        .bind(group.clone())
                        .bind(name.to_owned())
                        .update()
                        .await?;
                    if updated == 0 {
                        connection
                            .query(AssertSqlSafe(format!(
                                "INSERT INTO {table} ({}, name, locked, payload, created_at, updated_at) VALUES ({}, {}, {}, {}, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
                                group_column(driver),
                                param(driver, 1),
                                param(driver, 2),
                                param(driver, 3),
                                json_param(driver, 4),
                            )))
                            .bind(group)
                            .bind(name.to_owned())
                            .bind(locked)
                            .bind(payload)
                            .statement()
                            .await?;
                    }
                    Ok::<_, laravel::Error>(())
                })
                .await?
        }

        /// Delete `group.name` of `owner`.
        ///
        /// # Errors
        ///
        /// The database's errors.
        pub async fn forget(&self, owner: &Owner, group: &str, name: &str) -> Result<()> {
            let (scope, connection, group) = self.place(owner, group).await;
            let table = self.table.clone();
            scope
                .run(async move {
                    let connection = open(connection.as_deref())?;
                    let driver = connection.driver();
                    connection
                        .query(AssertSqlSafe(format!(
                            "DELETE FROM {table} WHERE {} = {} AND name = {}",
                            group_column(driver),
                            param(driver, 1),
                            param(driver, 2),
                        )))
                        .bind(group)
                        .bind(name.to_owned())
                        .delete()
                        .await?;
                    Ok::<_, laravel::Error>(())
                })
                .await?
        }

        /// The scope whose connection holds `owner`'s rows, and their group name.
        /// The scope whose connection holds `owner`'s rows, the named connection to use there (none:
        /// the scope's default), and the rows' group name.
        async fn place(&self, owner: &Owner, group: &str) -> (Scope, Option<String>, String) {
            match owner {
                Owner::Central => (Scope::Central, self.connection.clone(), group.to_owned()),
                Owner::Tenant(id) => {
                    if self.tenant_database().await {
                        (Scope::Tenant(id.clone()), None, group.to_owned())
                    } else {
                        (
                            Scope::Central,
                            self.connection.clone(),
                            self.tenant_group
                                .replace("{tenant}", id)
                                .replace("{group}", group),
                        )
                    }
                }
            }
        }

        async fn tenant_database(&self) -> bool {
            match self.tenant_rows {
                TenantRows::TenantDatabase => true,
                TenantRows::CentralTable => false,
                TenantRows::Auto => auto_tenant_database().await,
            }
        }
    }

    #[cfg(feature = "tenancy")]
    async fn auto_tenant_database() -> bool {
        match tenancy::Tenancy::current_instance().await {
            Ok(tenancy) => matches!(
                tenancy.config().database.isolation,
                tenancy::config::Isolation::Database | tenancy::config::Isolation::Schema
            ),
            Err(_) => false,
        }
    }

    #[cfg(not(feature = "tenancy"))]
    async fn auto_tenant_database() -> bool {
        false
    }

    fn open(name: Option<&str>) -> Result<Connection> {
        Ok(match name {
            Some(name) => laravel::db::connection(name)?,
            None => laravel::db::default_connection()?,
        })
    }

    fn param(driver: Driver, index: usize) -> String {
        match driver {
            Driver::Postgres => format!("${index}"),
            _ => "?".to_owned(),
        }
    }

    fn json_param(driver: Driver, index: usize) -> String {
        match driver {
            Driver::Postgres => format!("CAST(${index} AS JSON)"),
            Driver::MySql | Driver::MariaDb => "CAST(? AS JSON)".to_owned(),
            Driver::Sqlite => "?".to_owned(),
        }
    }

    fn group_column(driver: Driver) -> &'static str {
        match driver {
            Driver::MySql | Driver::MariaDb => "`group`",
            _ => "\"group\"",
        }
    }

    fn payload_text(driver: Driver) -> &'static str {
        match driver {
            Driver::MySql | Driver::MariaDb => "CAST(payload AS CHAR)",
            _ => "CAST(payload AS TEXT)",
        }
    }

    #[async_trait]
    impl SettingsProvider for DatabaseSettings {
        async fn load(&self, owner: &Owner, group: &str) -> Result<SettingsMap> {
            let (scope, connection, group) = self.place(owner, group).await;
            let table = self.table.clone();
            scope
                .run(async move {
                    let connection = open(connection.as_deref())?;
                    let driver = connection.driver();
                    let rows = connection
                        .query(AssertSqlSafe(format!(
                            "SELECT name, {} AS payload, locked FROM {table} WHERE {} = {}",
                            payload_text(driver),
                            group_column(driver),
                            param(driver, 1),
                        )))
                        .bind(group.clone())
                        .select()
                        .await?;
                    let mut map = SettingsMap::new();
                    for row in rows {
                        let name: String = row.try_get("name")?;
                        let payload: Option<String> = row.try_get("payload")?;
                        let locked = match row.try_get::<bool>("locked") {
                            Ok(locked) => locked,
                            Err(_) => row.try_get::<i64>("locked")? != 0,
                        };
                        let value = match payload {
                            Some(text) => serde_json::from_str(&text).map_err(|error| {
                                SubscriptionError::Invalid(format!(
                                    "settings row {group}.{name}: payload isn't JSON: {error}"
                                ))
                            })?,
                            None => Value::Null,
                        };
                        map.insert(name, SettingValue { value, locked });
                    }
                    Ok::<_, laravel::Error>(map)
                })
                .await?
        }

        fn name(&self) -> &'static str {
            "database"
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tenant(id: &str) -> Owner {
        Owner::Tenant(id.into())
    }

    #[tokio::test]
    async fn layers_merge_central_then_tenant_and_respect_locks() {
        let providers = SettingsProviders::new()
            .with(
                StaticSettings::new()
                    .set(Owner::Central, "subscriptions", "timezone", json!("UTC"))
                    .lock(
                        Owner::Central,
                        "subscriptions",
                        "trials_enabled",
                        json!(true),
                    )
                    .set(
                        tenant("7"),
                        "subscriptions",
                        "timezone",
                        json!("Africa/Cairo"),
                    )
                    .set(tenant("7"), "subscriptions", "trials_enabled", json!(false)),
            )
            .with(EnvSettings::from_vars([
                ("SUBSCRIPTIONS__LOCALE", "ar"),
                ("SUBSCRIPTIONS__TENANT_7__LOCALE", "en"),
                ("SUBSCRIPTIONS__TENANT_8__LOCALE", "fr"),
                ("SUBSCRIPTIONS__AUTO_RENEW", "true"),
                ("OTHER__LOCALE", "xx"),
            ]));
        let central = providers
            .resolve(&Owner::Central, "subscriptions")
            .await
            .unwrap();
        assert_eq!(central["timezone"], json!("UTC"));
        assert_eq!(central["locale"], json!("ar"));
        assert_eq!(central["auto_renew"], json!(true));

        let seven = providers
            .resolve(&tenant("7"), "subscriptions")
            .await
            .unwrap();
        assert_eq!(seven["timezone"], json!("Africa/Cairo"));
        assert_eq!(seven["locale"], json!("en"));
        assert_eq!(seven["trials_enabled"], json!(true), "locked centrally");

        let nine = providers
            .resolve(&tenant("9"), "subscriptions")
            .await
            .unwrap();
        assert_eq!(nine["timezone"], json!("UTC"), "falls back to central");
        assert!(
            providers
                .resolve(&Owner::Central, "nothing")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn env_locked_values_and_the_cache() {
        let env = EnvSettings::from_vars([("SUBSCRIPTIONS__LOCKED__TIMEZONE", "UTC")]);
        let central = env.load(&Owner::Central, "subscriptions").await.unwrap();
        assert!(central["timezone"].locked);

        let cached = CachedSettings::new(StaticSettings::new().set(
            Owner::Central,
            "subscriptions",
            "timezone",
            json!("UTC"),
        ))
        .ttl(Duration::from_secs(3600));
        assert_eq!(
            cached.load(&Owner::Central, "subscriptions").await.unwrap()["timezone"].value,
            json!("UTC")
        );
        cached.forget(&Owner::Central);
        cached.forget_all();
        assert_eq!(cached.name(), "static");
    }
}
