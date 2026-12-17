//! The SQL repository behind the service.
//!
//! Every method runs on the connection of the configured [`Realm`](crate::Realm). Statements are
//! built from validated table names and bound values, with driver-native placeholders, so the same
//! code runs on PostgreSQL, MySQL and SQLite. Writes that must be atomic use single conditional
//! statements (`UPDATE … WHERE used + n <= limit`) or insert-or-ignore on a unique key, never
//! check-then-act.

use std::sync::Arc;

use laravel::db::{Connection, Driver, Row, Value};
use laravel::time::Timestamp;
use serde_json::Value as Json;

use crate::config::{Realm, SubscriptionsConfig};
use crate::error::{Result, SubscriptionError};
use crate::model::{
    AuditEntry, Category, Display, Feature, FeatureKind, FeatureOverride, FeatureTrial, GatedItem,
    IntervalUnit, Invoice, InvoiceLine, InvoiceStatus, ItemEffect, ItemOverride, LineKind, Overage,
    OverrideMode, Payment, Plan, PlanFeature, PlanKind, Price, ResetPeriod, Status, Subscription,
    SubscriptionAddon, TrialEndBehavior,
};
use crate::scope::{Owner, Scope};
use crate::sql::{
    Statement, boolean, get_bool, get_json, get_json_as, get_ts, get_ts_req, int, json_value,
    quote, text, ts,
};
use crate::subscriber::Subscriber;

/// A condition in a `WHERE` clause.
pub(crate) enum Cond {
    Eq(&'static str, Value<'static>),
    IsNull(&'static str),
    NotNull(&'static str),
    In(&'static str, Vec<Value<'static>>),
    Le(&'static str, Value<'static>),
}

/// The repository. Every statement it runs is limited to its scope's owner: rows are written with
/// `tenant_id = owner` and read with `WHERE tenant_id = owner` (see [`Scope`]).
#[derive(Debug, Clone)]
pub struct Store {
    config: Arc<SubscriptionsConfig>,
    scope: Scope,
}

impl Store {
    /// A store for `config`, in the scope its realm implies: [`Scope::Central`] for
    /// `Realm::Central`, [`Scope::Current`] otherwise.
    #[must_use]
    pub fn new(config: Arc<SubscriptionsConfig>) -> Self {
        let scope = config.realm.default_scope();
        Self { config, scope }
    }

    /// The same store in another scope.
    #[must_use]
    pub fn scoped(&self, scope: Scope) -> Self {
        Self {
            config: Arc::clone(&self.config),
            scope,
        }
    }

    /// The scope.
    #[must_use]
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// The owner whose rows the store reads and writes now.
    #[must_use]
    pub fn owner(&self) -> Owner {
        self.scope.owner()
    }

    fn owner_value(&self) -> Value<'static> {
        text(Some(self.owner().key()))
    }

    /// The configuration.
    #[must_use]
    pub fn config(&self) -> &SubscriptionsConfig {
        &self.config
    }

    /// The connection of the store's scope. The service calls it inside the scope, where the
    /// default connection is the scope's (the tenant's database with database isolation).
    /// `Realm::Named` always uses its connection; the central owner of a `Realm::Central` store
    /// uses tenancy's central connection, so it works from inside a tenant scope too.
    ///
    /// # Errors
    ///
    /// Fails when the connection isn't configured, or for `Realm::Tenant` in
    /// [`Scope::Current`] outside a tenant scope.
    pub async fn connection(&self) -> Result<Connection> {
        match &self.config.realm {
            Realm::Default => laravel::db::default_connection(),
            Realm::Named(name) => laravel::db::connection(name),
            #[cfg(feature = "tenancy")]
            Realm::Central => {
                if self.owner().is_central()
                    && let Ok(tenancy) = tenancy::Tenancy::current_instance().await
                {
                    return tenancy.central_db();
                }
                laravel::db::default_connection()
            }
            #[cfg(feature = "tenancy")]
            Realm::Tenant => {
                if matches!(self.scope, Scope::Current) && !tenancy::is_tenant() {
                    return Err(SubscriptionError::Config(
                        "the tenant realm needs a current tenant".into(),
                    )
                    .into());
                }
                laravel::db::default_connection()
            }
        }
    }

    /// A key that tells realms and owners apart in caches: the connection name and the owner.
    ///
    /// # Errors
    ///
    /// Fails like [`connection`](Self::connection).
    pub async fn realm_key(&self) -> Result<String> {
        let connection = self.connection().await?;
        Ok(format!("{}@{}", connection.name(), self.owner()))
    }

    fn table(&self, driver: Driver, name: &str) -> Result<String> {
        Ok(quote(driver, &self.config.table(name)?)?)
    }

    async fn run_select(&self, connection: &Connection, statement: Statement) -> Result<Vec<Row>> {
        let (sql, bindings) = statement.into_parts();
        let mut query = connection.query(sql);
        for value in bindings {
            query = query.bind(value);
        }
        query.select().await
    }

    async fn run_update(&self, connection: &Connection, statement: Statement) -> Result<u64> {
        let (sql, bindings) = statement.into_parts();
        let mut query = connection.query(sql);
        for value in bindings {
            query = query.bind(value);
        }
        query.update().await
    }

    /// `WHERE tenant_id = owner AND …`.
    fn push_where(&self, statement: &mut Statement, conditions: Vec<Cond>) -> Result<()> {
        let driver = statement.driver();
        let conditions =
            std::iter::once(Cond::Eq("tenant_id", self.owner_value())).chain(conditions);
        for (index, condition) in conditions.enumerate() {
            statement.push(if index == 0 { " WHERE " } else { " AND " });
            match condition {
                Cond::Eq(column, value) => {
                    statement
                        .push(&format!("{} = ", quote(driver, column)?))
                        .bind(value);
                }
                Cond::Le(column, value) => {
                    statement
                        .push(&format!("{} <= ", quote(driver, column)?))
                        .bind(value);
                }
                Cond::IsNull(column) => {
                    statement.push(&format!("{} IS NULL", quote(driver, column)?));
                }
                Cond::NotNull(column) => {
                    statement.push(&format!("{} IS NOT NULL", quote(driver, column)?));
                }
                Cond::In(column, values) => {
                    if values.is_empty() {
                        statement.push("1 = 0");
                    } else {
                        statement
                            .push(&format!("{} IN ", quote(driver, column)?))
                            .bind_list(values);
                    }
                }
            }
        }
        Ok(())
    }

    /// `SELECT * FROM table WHERE … ORDER BY …`.
    pub(crate) async fn select(
        &self,
        connection: &Connection,
        table: &str,
        conditions: Vec<Cond>,
        order_by: &str,
    ) -> Result<Vec<Row>> {
        let driver = connection.driver();
        let mut statement = Statement::new(driver);
        statement.push(&format!("SELECT * FROM {}", self.table(driver, table)?));
        self.push_where(&mut statement, conditions)?;
        if !order_by.is_empty() {
            let mut parts = Vec::new();
            for part in order_by.split(',') {
                let mut words = part.split_whitespace();
                let column = words.next().unwrap_or("id");
                let direction = match words.next() {
                    Some(word) if word.eq_ignore_ascii_case("desc") => " DESC",
                    _ => " ASC",
                };
                parts.push(format!("{}{direction}", quote(driver, column)?));
            }
            statement.push(&format!(" ORDER BY {}", parts.join(", ")));
        }
        self.run_select(connection, statement).await
    }

    async fn select_one(
        &self,
        connection: &Connection,
        table: &str,
        conditions: Vec<Cond>,
    ) -> Result<Option<Row>> {
        Ok(self
            .select(connection, table, conditions, "id")
            .await?
            .into_iter()
            .next())
    }

    /// `INSERT INTO table (…) VALUES (…)`, returning the new id.
    pub(crate) async fn insert(
        &self,
        connection: &Connection,
        table: &str,
        mut columns: Vec<(&'static str, Value<'static>)>,
    ) -> Result<i64> {
        columns.push(("tenant_id", self.owner_value()));
        let driver = connection.driver();
        let mut statement = Statement::new(driver);
        let names = columns
            .iter()
            .map(|(name, _)| quote(driver, name))
            .collect::<Result<Vec<_>, _>>()?;
        statement.push(&format!(
            "INSERT INTO {} ({}) VALUES ",
            self.table(driver, table)?,
            names.join(", ")
        ));
        statement.bind_list(columns.into_iter().map(|(_, value)| value));
        if !matches!(driver, Driver::MySql | Driver::MariaDb) {
            statement.push(" RETURNING id");
        }
        let (sql, bindings) = statement.into_parts();
        let mut query = connection.query(sql);
        for value in bindings {
            query = query.bind(value);
        }
        query
            .insert_returning_id()
            .await?
            .ok_or_else(|| SubscriptionError::Invalid("the insert returned no id".into()).into())
    }

    /// Insert unless a unique key already holds the row. Returns whether it was inserted.
    pub(crate) async fn insert_ignore(
        &self,
        connection: &Connection,
        table: &str,
        mut columns: Vec<(&'static str, Value<'static>)>,
    ) -> Result<bool> {
        columns.push(("tenant_id", self.owner_value()));
        let driver = connection.driver();
        let mut statement = Statement::new(driver);
        let names = columns
            .iter()
            .map(|(name, _)| quote(driver, name))
            .collect::<Result<Vec<_>, _>>()?;
        let verb = if matches!(driver, Driver::MySql | Driver::MariaDb) {
            "INSERT IGNORE INTO"
        } else {
            "INSERT INTO"
        };
        statement.push(&format!(
            "{verb} {} ({}) VALUES ",
            self.table(driver, table)?,
            names.join(", ")
        ));
        statement.bind_list(columns.into_iter().map(|(_, value)| value));
        if !matches!(driver, Driver::MySql | Driver::MariaDb) {
            statement.push(" ON CONFLICT DO NOTHING");
        }
        Ok(self.run_update(connection, statement).await? > 0)
    }

    /// `UPDATE table SET … WHERE …`, returning the affected rows.
    pub(crate) async fn update(
        &self,
        connection: &Connection,
        table: &str,
        sets: Vec<(&'static str, Value<'static>)>,
        conditions: Vec<Cond>,
    ) -> Result<u64> {
        let driver = connection.driver();
        let mut statement = Statement::new(driver);
        statement.push(&format!("UPDATE {} SET ", self.table(driver, table)?));
        for (index, (column, value)) in sets.into_iter().enumerate() {
            if index > 0 {
                statement.push(", ");
            }
            statement
                .push(&format!("{} = ", quote(driver, column)?))
                .bind(value);
        }
        self.push_where(&mut statement, conditions)?;
        self.run_update(connection, statement).await
    }

    /// `DELETE FROM table WHERE …`.
    pub(crate) async fn delete(
        &self,
        connection: &Connection,
        table: &str,
        conditions: Vec<Cond>,
    ) -> Result<u64> {
        let driver = connection.driver();
        let mut statement = Statement::new(driver);
        statement.push(&format!("DELETE FROM {}", self.table(driver, table)?));
        self.push_where(&mut statement, conditions)?;
        self.run_update(connection, statement).await
    }

    fn subscriber_conds(subscriber: &Subscriber) -> Vec<Cond> {
        vec![
            Cond::Eq("subscriber_type", text(Some(&subscriber.kind))),
            Cond::Eq("subscriber_id", text(Some(&subscriber.id))),
        ]
    }

    // ----- catalog -------------------------------------------------------------------------

    pub(crate) async fn insert_category(
        &self,
        connection: &Connection,
        category: &Category,
        now: Timestamp,
    ) -> Result<i64> {
        let driver = connection.driver();
        self.insert(
            connection,
            "plan_categories",
            vec![
                ("slug", text(Some(&category.slug))),
                (
                    "name",
                    json_value(driver, &serde_json::to_value(&category.name)?),
                ),
                ("icon", text(category.icon.as_deref())),
                ("sort_order", Value::Integer(Some(category.sort_order))),
                ("is_active", boolean(category.is_active)),
                ("created_at", ts(Some(now))),
                ("updated_at", ts(Some(now))),
            ],
        )
        .await
    }

    pub(crate) async fn update_category(
        &self,
        connection: &Connection,
        category: &Category,
        now: Timestamp,
    ) -> Result<u64> {
        let driver = connection.driver();
        self.update(
            connection,
            "plan_categories",
            vec![
                (
                    "name",
                    json_value(driver, &serde_json::to_value(&category.name)?),
                ),
                ("icon", text(category.icon.as_deref())),
                ("sort_order", Value::Integer(Some(category.sort_order))),
                ("is_active", boolean(category.is_active)),
                ("updated_at", ts(Some(now))),
            ],
            vec![Cond::Eq("id", int(Some(category.id)))],
        )
        .await
    }

    pub(crate) async fn categories(&self, connection: &Connection) -> Result<Vec<Category>> {
        self.select(connection, "plan_categories", vec![], "sort_order, id")
            .await?
            .iter()
            .map(decode_category)
            .collect()
    }

    pub(crate) async fn category_by_slug(
        &self,
        connection: &Connection,
        slug: &str,
    ) -> Result<Option<Category>> {
        self.select_one(
            connection,
            "plan_categories",
            vec![Cond::Eq("slug", text(Some(slug)))],
        )
        .await?
        .as_ref()
        .map(decode_category)
        .transpose()
    }

    fn plan_columns(
        driver: Driver,
        plan: &Plan,
        now: Timestamp,
    ) -> Result<Vec<(&'static str, Value<'static>)>> {
        Ok(vec![
            ("key", text(Some(&plan.key))),
            ("family", text(Some(&plan.family))),
            ("version", Value::Integer(Some(plan.version))),
            ("is_latest", boolean(plan.is_latest)),
            ("kind", text(Some(plan.kind.as_str()))),
            ("category_id", int(plan.category_id)),
            (
                "name",
                json_value(driver, &serde_json::to_value(&plan.name)?),
            ),
            (
                "description",
                json_value(driver, &serde_json::to_value(&plan.description)?),
            ),
            ("is_active", boolean(plan.is_active)),
            ("is_public", boolean(plan.is_public)),
            ("is_featured", boolean(plan.is_featured)),
            ("sort_order", Value::Integer(Some(plan.sort_order))),
            (
                "subscriber_types",
                json_value(driver, &serde_json::to_value(&plan.subscriber_types)?),
            ),
            ("all_audiences", boolean(plan.all_audiences)),
            (
                "audiences",
                json_value(driver, &serde_json::to_value(&plan.audiences)?),
            ),
            (
                "owner_type",
                text(plan.owner.as_ref().map(|o| o.kind.as_str())),
            ),
            ("owner_id", text(plan.owner.as_ref().map(|o| o.id.as_str()))),
            (
                "trial_days",
                Value::Integer(
                    plan.trial_days
                        .map(|d| i32::try_from(d).unwrap_or(i32::MAX)),
                ),
            ),
            ("trial_scope", text(plan.trial_scope.as_deref())),
            (
                "trial_end_behavior",
                text(Some(plan.trial_end_behavior.as_str())),
            ),
            (
                "grace_days",
                Value::Integer(
                    plan.grace_days
                        .map(|d| i32::try_from(d).unwrap_or(i32::MAX)),
                ),
            ),
            (
                "actions",
                json_value(driver, &serde_json::to_value(&plan.actions)?),
            ),
            ("metadata", json_value(driver, &plan.metadata)),
            ("updated_at", ts(Some(now))),
        ])
    }

    pub(crate) async fn insert_plan(
        &self,
        connection: &Connection,
        plan: &Plan,
        now: Timestamp,
    ) -> Result<i64> {
        let mut columns = Self::plan_columns(connection.driver(), plan, now)?;
        columns.push(("created_at", ts(Some(now))));
        self.insert(connection, "plans", columns).await
    }

    pub(crate) async fn update_plan(
        &self,
        connection: &Connection,
        plan: &Plan,
        now: Timestamp,
    ) -> Result<u64> {
        let columns = Self::plan_columns(connection.driver(), plan, now)?;
        self.update(
            connection,
            "plans",
            columns,
            vec![Cond::Eq("id", int(Some(plan.id)))],
        )
        .await
    }

    pub(crate) async fn plan_by_key(
        &self,
        connection: &Connection,
        key: &str,
    ) -> Result<Option<Plan>> {
        self.select_one(connection, "plans", vec![Cond::Eq("key", text(Some(key)))])
            .await?
            .as_ref()
            .map(decode_plan)
            .transpose()
    }

    pub(crate) async fn plan_by_id(
        &self,
        connection: &Connection,
        id: i64,
    ) -> Result<Option<Plan>> {
        self.select_one(connection, "plans", vec![Cond::Eq("id", int(Some(id)))])
            .await?
            .as_ref()
            .map(decode_plan)
            .transpose()
    }

    pub(crate) async fn latest_plan(
        &self,
        connection: &Connection,
        family: &str,
    ) -> Result<Option<Plan>> {
        self.select(
            connection,
            "plans",
            vec![Cond::Eq("family", text(Some(family)))],
            "version desc",
        )
        .await?
        .first()
        .map(decode_plan)
        .transpose()
    }

    pub(crate) async fn plans(
        &self,
        connection: &Connection,
        latest_only: bool,
    ) -> Result<Vec<Plan>> {
        let conditions = if latest_only {
            vec![Cond::Eq("is_latest", boolean(true))]
        } else {
            vec![]
        };
        self.select(connection, "plans", conditions, "sort_order, id")
            .await?
            .iter()
            .map(decode_plan)
            .collect()
    }

    pub(crate) async fn mark_superseded(
        &self,
        connection: &Connection,
        family: &str,
        latest_id: i64,
        now: Timestamp,
    ) -> Result<()> {
        let driver = connection.driver();
        let mut statement = Statement::new(driver);
        statement
            .push(&format!(
                "UPDATE {} SET {} = ",
                self.table(driver, "plans")?,
                quote(driver, "is_latest")?
            ))
            .bind(boolean(false))
            .push(&format!(", {} = ", quote(driver, "updated_at")?))
            .bind(ts(Some(now)))
            .push(&format!(" WHERE {} = ", quote(driver, "family")?))
            .bind(text(Some(family)))
            .push(&format!(" AND {} <> ", quote(driver, "id")?))
            .bind(int(Some(latest_id)))
            .push(&format!(" AND {} = ", quote(driver, "tenant_id")?))
            .bind(self.owner_value());
        self.run_update(connection, statement).await?;
        Ok(())
    }

    pub(crate) async fn insert_price(
        &self,
        connection: &Connection,
        price: &Price,
        now: Timestamp,
    ) -> Result<i64> {
        let driver = connection.driver();
        self.insert(
            connection,
            "prices",
            vec![
                ("plan_id", int(Some(price.plan_id))),
                ("interval_unit", text(Some(price.interval_unit.as_str()))),
                (
                    "interval_count",
                    Value::Integer(Some(
                        i32::try_from(price.interval_count).unwrap_or(i32::MAX),
                    )),
                ),
                ("recurring", boolean(price.recurring)),
                ("currency", text(Some(&price.currency))),
                ("amount", int(Some(price.amount))),
                ("compare_at", int(price.compare_at)),
                (
                    "label",
                    json_value(driver, &serde_json::to_value(&price.label)?),
                ),
                ("is_default", boolean(price.is_default)),
                ("active", boolean(price.active)),
                ("sort_order", Value::Integer(Some(price.sort_order))),
                ("created_at", ts(Some(now))),
                ("updated_at", ts(Some(now))),
            ],
        )
        .await
    }

    pub(crate) async fn set_price_active(
        &self,
        connection: &Connection,
        id: i64,
        active: bool,
        now: Timestamp,
    ) -> Result<u64> {
        self.update(
            connection,
            "prices",
            vec![("active", boolean(active)), ("updated_at", ts(Some(now)))],
            vec![Cond::Eq("id", int(Some(id)))],
        )
        .await
    }

    pub(crate) async fn prices(
        &self,
        connection: &Connection,
        plan_ids: &[i64],
    ) -> Result<Vec<Price>> {
        self.select(
            connection,
            "prices",
            vec![Cond::In(
                "plan_id",
                plan_ids.iter().map(|id| int(Some(*id))).collect(),
            )],
            "sort_order, id",
        )
        .await?
        .iter()
        .map(decode_price)
        .collect()
    }

    fn feature_columns(
        driver: Driver,
        feature: &Feature,
        now: Timestamp,
    ) -> Result<Vec<(&'static str, Value<'static>)>> {
        Ok(vec![
            ("key", text(Some(&feature.key))),
            (
                "name",
                json_value(driver, &serde_json::to_value(&feature.name)?),
            ),
            (
                "description",
                json_value(driver, &serde_json::to_value(&feature.description)?),
            ),
            ("kind", text(Some(feature.kind.as_str()))),
            ("unit", text(feature.unit.as_deref())),
            ("reset_period", text(Some(feature.reset_period.as_str()))),
            ("overage", text(Some(feature.overage.as_str()))),
            (
                "thresholds",
                json_value(driver, &serde_json::to_value(&feature.thresholds)?),
            ),
            ("display", text(Some(feature.display.as_str()))),
            ("upsell_plan", text(feature.upsell_plan.as_deref())),
            ("always_available", boolean(feature.always_available)),
            ("every_plan", boolean(feature.every_plan)),
            (
                "trial_days",
                Value::Integer(
                    feature
                        .trial_days
                        .map(|d| i32::try_from(d).unwrap_or(i32::MAX)),
                ),
            ),
            ("trial_uses", int(feature.trial_uses)),
            ("sort_order", Value::Integer(Some(feature.sort_order))),
            ("metadata", json_value(driver, &feature.metadata)),
            ("updated_at", ts(Some(now))),
        ])
    }

    pub(crate) async fn insert_feature(
        &self,
        connection: &Connection,
        feature: &Feature,
        now: Timestamp,
    ) -> Result<i64> {
        let mut columns = Self::feature_columns(connection.driver(), feature, now)?;
        columns.push(("created_at", ts(Some(now))));
        self.insert(connection, "features", columns).await
    }

    pub(crate) async fn update_feature(
        &self,
        connection: &Connection,
        feature: &Feature,
        now: Timestamp,
    ) -> Result<u64> {
        let columns = Self::feature_columns(connection.driver(), feature, now)?;
        self.update(
            connection,
            "features",
            columns,
            vec![Cond::Eq("id", int(Some(feature.id)))],
        )
        .await
    }

    pub(crate) async fn features(&self, connection: &Connection) -> Result<Vec<Feature>> {
        self.select(connection, "features", vec![], "sort_order, id")
            .await?
            .iter()
            .map(decode_feature)
            .collect()
    }

    pub(crate) async fn set_plan_feature(
        &self,
        connection: &Connection,
        settings: &PlanFeature,
        now: Timestamp,
    ) -> Result<()> {
        let sets = vec![
            ("enabled", boolean(settings.enabled)),
            ("limit_value", int(settings.limit)),
            (
                "reset_period",
                text(settings.reset_period.map(ResetPeriod::as_str)),
            ),
            ("overage", text(settings.overage.map(Overage::as_str))),
            ("display", text(settings.display.map(Display::as_str))),
            ("unit_price", int(settings.unit_price)),
            ("updated_at", ts(Some(now))),
        ];
        let conditions = || {
            vec![
                Cond::Eq("plan_id", int(Some(settings.plan_id))),
                Cond::Eq("feature_id", int(Some(settings.feature_id))),
            ]
        };
        if self
            .update(connection, "plan_features", sets.clone(), conditions())
            .await?
            == 0
        {
            let mut columns = vec![
                ("plan_id", int(Some(settings.plan_id))),
                ("feature_id", int(Some(settings.feature_id))),
                ("created_at", ts(Some(now))),
            ];
            columns.extend(sets);
            if !self
                .insert_ignore(connection, "plan_features", columns)
                .await?
            {
                // A concurrent writer inserted it first: apply ours on top.
                let sets = vec![
                    ("enabled", boolean(settings.enabled)),
                    ("limit_value", int(settings.limit)),
                    (
                        "reset_period",
                        text(settings.reset_period.map(ResetPeriod::as_str)),
                    ),
                    ("overage", text(settings.overage.map(Overage::as_str))),
                    ("display", text(settings.display.map(Display::as_str))),
                    ("unit_price", int(settings.unit_price)),
                    ("updated_at", ts(Some(now))),
                ];
                self.update(connection, "plan_features", sets, conditions())
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn remove_plan_feature(
        &self,
        connection: &Connection,
        plan_id: i64,
        feature_id: i64,
    ) -> Result<u64> {
        self.delete(
            connection,
            "plan_features",
            vec![
                Cond::Eq("plan_id", int(Some(plan_id))),
                Cond::Eq("feature_id", int(Some(feature_id))),
            ],
        )
        .await
    }

    pub(crate) async fn plan_features(
        &self,
        connection: &Connection,
        plan_ids: &[i64],
    ) -> Result<Vec<PlanFeature>> {
        self.select(
            connection,
            "plan_features",
            vec![Cond::In(
                "plan_id",
                plan_ids.iter().map(|id| int(Some(*id))).collect(),
            )],
            "id",
        )
        .await?
        .iter()
        .map(decode_plan_feature)
        .collect()
    }

    // ----- subscriptions -------------------------------------------------------------------

    fn subscription_columns(
        driver: Driver,
        s: &Subscription,
    ) -> Vec<(&'static str, Value<'static>)> {
        let current = if s.ended_at.is_some() {
            None
        } else {
            Some(s.slot.as_str())
        };
        vec![
            ("subscriber_type", text(Some(&s.subscriber.kind))),
            ("subscriber_id", text(Some(&s.subscriber.id))),
            ("slot", text(Some(&s.slot))),
            ("current_slot", text(current)),
            ("plan_id", int(Some(s.plan_id))),
            ("price_id", int(s.price_id)),
            ("quantity", int(Some(s.quantity))),
            ("status", text(Some(s.status.as_str()))),
            ("trial_ends_at", ts(s.trial_ends_at)),
            (
                "trial_end_behavior",
                text(Some(s.trial_end_behavior.as_str())),
            ),
            ("started_at", ts(Some(s.started_at))),
            ("period_start", ts(Some(s.period_start))),
            ("period_end", ts(s.period_end)),
            (
                "grace_days",
                Value::Integer(Some(i32::try_from(s.grace_days).unwrap_or(i32::MAX))),
            ),
            (
                "suspend_days",
                Value::Integer(Some(i32::try_from(s.suspend_days).unwrap_or(i32::MAX))),
            ),
            ("recurring", boolean(s.recurring)),
            ("cancel_at_period_end", boolean(s.cancel_at_period_end)),
            ("canceled_at", ts(s.canceled_at)),
            ("ended_at", ts(s.ended_at)),
            ("paused_at", ts(s.paused_at)),
            ("resumes_at", ts(s.resumes_at)),
            ("suspended_at", ts(s.suspended_at)),
            ("scheduled_plan_id", int(s.scheduled_plan_id)),
            ("scheduled_price_id", int(s.scheduled_price_id)),
            ("dunning_stage", Value::Integer(Some(s.dunning_stage))),
            ("reminder_stage", Value::Integer(Some(s.reminder_stage))),
            ("ever_paid", boolean(s.ever_paid)),
            ("comped", boolean(s.comped)),
            ("auto_renew", boolean(s.auto_renew)),
            ("metadata", json_value(driver, &s.metadata)),
        ]
    }

    /// Insert a subscription. A current subscription already in the slot makes the insert fail
    /// with [`SubscriptionError::AlreadySubscribed`] (the unique key, invariant I2).
    pub(crate) async fn insert_subscription(
        &self,
        connection: &Connection,
        s: &Subscription,
        now: Timestamp,
    ) -> Result<i64> {
        let mut columns = Self::subscription_columns(connection.driver(), s);
        columns.push(("lock_version", int(Some(0))));
        columns.push(("created_at", ts(Some(now))));
        columns.push(("updated_at", ts(Some(now))));
        if !self
            .insert_ignore(connection, "subscriptions", columns)
            .await?
        {
            let existing = self
                .subscription_in_slot(connection, &s.subscriber, &s.slot)
                .await?
                .map_or(0, |existing| existing.id);
            return Err(SubscriptionError::AlreadySubscribed {
                slot: s.slot.clone(),
                existing,
            }
            .into());
        }
        let row = self
            .select(
                connection,
                "subscriptions",
                {
                    let mut conds = Self::subscriber_conds(&s.subscriber);
                    conds.push(Cond::Eq("current_slot", text(Some(&s.slot))));
                    conds
                },
                "id desc",
            )
            .await?;
        row.first()
            .map(|row| row.try_get::<i64>("id"))
            .transpose()?
            .ok_or_else(|| {
                SubscriptionError::Invalid("the subscription insert returned no row".into()).into()
            })
    }

    /// Save a subscription if nobody changed it since it was read (optimistic lock). Bumps
    /// `lock_version` in `s`.
    pub(crate) async fn save_subscription(
        &self,
        connection: &Connection,
        s: &mut Subscription,
        now: Timestamp,
    ) -> Result<()> {
        let mut sets = Self::subscription_columns(connection.driver(), s);
        sets.push(("lock_version", int(Some(s.lock_version + 1))));
        sets.push(("updated_at", ts(Some(now))));
        let affected = self
            .update(
                connection,
                "subscriptions",
                sets,
                vec![
                    Cond::Eq("id", int(Some(s.id))),
                    Cond::Eq("lock_version", int(Some(s.lock_version))),
                ],
            )
            .await;
        match affected {
            Ok(0) => Err(SubscriptionError::Conflict(s.id).into()),
            Ok(_) => {
                s.lock_version += 1;
                Ok(())
            }
            Err(error) if laravel::db::is_unique_violation(&error) => {
                Err(SubscriptionError::AlreadySubscribed {
                    slot: s.slot.clone(),
                    existing: 0,
                }
                .into())
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn subscription(
        &self,
        connection: &Connection,
        id: i64,
    ) -> Result<Option<Subscription>> {
        self.select_one(
            connection,
            "subscriptions",
            vec![Cond::Eq("id", int(Some(id)))],
        )
        .await?
        .as_ref()
        .map(decode_subscription)
        .transpose()
    }

    pub(crate) async fn subscription_in_slot(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        slot: &str,
    ) -> Result<Option<Subscription>> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("current_slot", text(Some(slot))));
        self.select_one(connection, "subscriptions", conditions)
            .await?
            .as_ref()
            .map(decode_subscription)
            .transpose()
    }

    /// The subscriber's subscriptions that haven't ended.
    pub(crate) async fn current_subscriptions(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<Subscription>> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::NotNull("current_slot"));
        self.select(connection, "subscriptions", conditions, "id")
            .await?
            .iter()
            .map(decode_subscription)
            .collect()
    }

    /// Every subscription of the subscriber, newest first.
    pub(crate) async fn subscriptions_of(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<Subscription>> {
        self.select(
            connection,
            "subscriptions",
            Self::subscriber_conds(subscriber),
            "id desc",
        )
        .await?
        .iter()
        .map(decode_subscription)
        .collect()
    }

    /// Up to `limit` current subscriptions with an id above `after`, by id.
    pub(crate) async fn current_page(
        &self,
        connection: &Connection,
        after: i64,
        limit: usize,
    ) -> Result<Vec<Subscription>> {
        let driver = connection.driver();
        let mut statement = Statement::new(driver);
        statement
            .push(&format!(
                "SELECT * FROM {} WHERE {} = ",
                self.table(driver, "subscriptions")?,
                quote(driver, "tenant_id")?
            ))
            .bind(self.owner_value())
            .push(&format!(
                " AND {} IS NOT NULL AND {} > ",
                quote(driver, "current_slot")?,
                quote(driver, "id")?
            ))
            .bind(int(Some(after)))
            .push(&format!(
                " ORDER BY {} ASC LIMIT {}",
                quote(driver, "id")?,
                limit.max(1)
            ));
        self.run_select(connection, statement)
            .await?
            .iter()
            .map(decode_subscription)
            .collect()
    }

    pub(crate) async fn upsert_addon(
        &self,
        connection: &Connection,
        addon: &SubscriptionAddon,
        now: Timestamp,
    ) -> Result<()> {
        let updated = self
            .update(
                connection,
                "subscription_addons",
                vec![
                    ("quantity", int(Some(addon.quantity))),
                    ("price_id", int(addon.price_id)),
                    ("updated_at", ts(Some(now))),
                ],
                vec![
                    Cond::Eq("subscription_id", int(Some(addon.subscription_id))),
                    Cond::Eq("plan_id", int(Some(addon.plan_id))),
                ],
            )
            .await?;
        if updated == 0 {
            self.insert(
                connection,
                "subscription_addons",
                vec![
                    ("subscription_id", int(Some(addon.subscription_id))),
                    ("plan_id", int(Some(addon.plan_id))),
                    ("price_id", int(addon.price_id)),
                    ("quantity", int(Some(addon.quantity))),
                    ("created_at", ts(Some(now))),
                    ("updated_at", ts(Some(now))),
                ],
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn remove_addon(
        &self,
        connection: &Connection,
        subscription_id: i64,
        plan_id: i64,
    ) -> Result<u64> {
        self.delete(
            connection,
            "subscription_addons",
            vec![
                Cond::Eq("subscription_id", int(Some(subscription_id))),
                Cond::Eq("plan_id", int(Some(plan_id))),
            ],
        )
        .await
    }

    pub(crate) async fn addons(
        &self,
        connection: &Connection,
        subscription_ids: &[i64],
    ) -> Result<Vec<SubscriptionAddon>> {
        self.select(
            connection,
            "subscription_addons",
            vec![Cond::In(
                "subscription_id",
                subscription_ids.iter().map(|id| int(Some(*id))).collect(),
            )],
            "id",
        )
        .await?
        .iter()
        .map(|row| {
            Ok(SubscriptionAddon {
                id: row.try_get("id")?,
                subscription_id: row.try_get("subscription_id")?,
                plan_id: row.try_get("plan_id")?,
                price_id: row.try_get("price_id")?,
                quantity: row.try_get("quantity")?,
            })
        })
        .collect()
    }

    // ----- overrides and trials ------------------------------------------------------------

    pub(crate) async fn insert_override(
        &self,
        connection: &Connection,
        o: &FeatureOverride,
        now: Timestamp,
    ) -> Result<i64> {
        self.insert(
            connection,
            "overrides",
            vec![
                ("subscriber_type", text(Some(&o.subscriber.kind))),
                ("subscriber_id", text(Some(&o.subscriber.id))),
                ("feature_id", int(Some(o.feature_id))),
                ("mode", text(Some(o.mode.as_str()))),
                ("value", int(o.value)),
                ("display", text(o.display.map(Display::as_str))),
                ("starts_at", ts(o.starts_at)),
                ("ends_at", ts(o.ends_at)),
                ("reason", text(o.reason.as_deref())),
                ("source", text(Some(&o.source))),
                ("created_at", ts(Some(now))),
                ("updated_at", ts(Some(now))),
            ],
        )
        .await
    }

    pub(crate) async fn delete_override(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        id: i64,
    ) -> Result<u64> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("id", int(Some(id))));
        self.delete(connection, "overrides", conditions).await
    }

    pub(crate) async fn overrides(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<FeatureOverride>> {
        self.select(
            connection,
            "overrides",
            Self::subscriber_conds(subscriber),
            "id",
        )
        .await?
        .iter()
        .map(|row| {
            Ok(FeatureOverride {
                id: row.try_get("id")?,
                subscriber: subscriber.clone(),
                feature_id: row.try_get("feature_id")?,
                mode: OverrideMode::parse(&row.try_get::<String>("mode")?)?,
                value: row.try_get("value")?,
                display: opt_parse(row.try_get::<Option<String>>("display")?, Display::parse)?,
                starts_at: get_ts(row, "starts_at")?,
                ends_at: get_ts(row, "ends_at")?,
                reason: row.try_get("reason")?,
                source: row.try_get("source")?,
            })
        })
        .collect()
    }

    /// Record a plan trial; `false` when the subscriber already used this scope.
    pub(crate) async fn insert_trial(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        scope: &str,
        plan_id: i64,
        started_at: Timestamp,
        ends_at: Option<Timestamp>,
    ) -> Result<bool> {
        self.insert_ignore(
            connection,
            "trials",
            vec![
                ("subscriber_type", text(Some(&subscriber.kind))),
                ("subscriber_id", text(Some(&subscriber.id))),
                ("scope", text(Some(scope))),
                ("plan_id", int(Some(plan_id))),
                ("started_at", ts(Some(started_at))),
                ("ends_at", ts(ends_at)),
            ],
        )
        .await
    }

    pub(crate) async fn attach_trial(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        scope: &str,
        subscription_id: i64,
    ) -> Result<()> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("scope", text(Some(scope))));
        self.update(
            connection,
            "trials",
            vec![("subscription_id", int(Some(subscription_id)))],
            conditions,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn convert_trials(
        &self,
        connection: &Connection,
        subscription_id: i64,
        now: Timestamp,
    ) -> Result<()> {
        self.update(
            connection,
            "trials",
            vec![("converted_at", ts(Some(now)))],
            vec![
                Cond::Eq("subscription_id", int(Some(subscription_id))),
                Cond::IsNull("converted_at"),
            ],
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn trial_scopes(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<String>> {
        self.select(
            connection,
            "trials",
            Self::subscriber_conds(subscriber),
            "id",
        )
        .await?
        .iter()
        .map(|row| row.try_get::<String>("scope"))
        .collect()
    }

    pub(crate) async fn insert_feature_trial(
        &self,
        connection: &Connection,
        trial: &FeatureTrial,
    ) -> Result<bool> {
        self.insert_ignore(
            connection,
            "feature_trials",
            vec![
                ("subscriber_type", text(Some(&trial.subscriber.kind))),
                ("subscriber_id", text(Some(&trial.subscriber.id))),
                ("feature_id", int(Some(trial.feature_id))),
                ("started_at", ts(Some(trial.started_at))),
                ("ends_at", ts(trial.ends_at)),
                ("uses_limit", int(trial.uses_limit)),
                ("uses", int(Some(0))),
            ],
        )
        .await
    }

    pub(crate) async fn feature_trials(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<FeatureTrial>> {
        self.select(
            connection,
            "feature_trials",
            Self::subscriber_conds(subscriber),
            "id",
        )
        .await?
        .iter()
        .map(|row| {
            Ok(FeatureTrial {
                id: row.try_get("id")?,
                subscriber: subscriber.clone(),
                feature_id: row.try_get("feature_id")?,
                started_at: get_ts_req(row, "started_at")?,
                ends_at: get_ts(row, "ends_at")?,
                uses_limit: row.try_get("uses_limit")?,
                uses: row.try_get("uses")?,
            })
        })
        .collect()
    }

    /// Use `amount` of a feature trial, atomically within its limit. `false` when it doesn't fit.
    pub(crate) async fn use_feature_trial(
        &self,
        connection: &Connection,
        id: i64,
        amount: i64,
    ) -> Result<bool> {
        let driver = connection.driver();
        let uses = quote(driver, "uses")?;
        let limit = quote(driver, "uses_limit")?;
        let mut statement = Statement::new(driver);
        statement
            .push(&format!(
                "UPDATE {} SET {uses} = {uses} + ",
                self.table(driver, "feature_trials")?
            ))
            .bind(int(Some(amount)))
            .push(&format!(" WHERE {} = ", quote(driver, "id")?))
            .bind(int(Some(id)))
            .push(&format!(" AND {} = ", quote(driver, "tenant_id")?))
            .bind(self.owner_value())
            .push(&format!(" AND ({limit} IS NULL OR {uses} + "))
            .bind(int(Some(amount)))
            .push(&format!(" <= {limit})"));
        Ok(self.run_update(connection, statement).await? > 0)
    }

    // ----- usage ---------------------------------------------------------------------------

    /// Create the usage row of a window if it doesn't exist.
    pub(crate) async fn ensure_usage(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        window: &crate::period::Window,
        now: Timestamp,
    ) -> Result<()> {
        self.insert_ignore(
            connection,
            "usage",
            vec![
                ("subscriber_type", text(Some(&subscriber.kind))),
                ("subscriber_id", text(Some(&subscriber.id))),
                ("feature_id", int(Some(feature_id))),
                ("period_key", text(Some(&window.key))),
                ("period_start", ts(window.start)),
                ("period_end", ts(window.end)),
                ("used", int(Some(0))),
                ("notified", int(Some(0))),
                ("updated_at", ts(Some(now))),
            ],
        )
        .await?;
        Ok(())
    }

    fn usage_conds(subscriber: &Subscriber, feature_id: i64, key: &str) -> Vec<Cond> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("feature_id", int(Some(feature_id))));
        conditions.push(Cond::Eq("period_key", text(Some(key))));
        conditions
    }

    /// Add `amount` to the window's usage in one statement. With `limit`, only when the result
    /// stays within it (`used + amount <= limit`); `false` when it doesn't fit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn add_usage(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        key: &str,
        amount: i64,
        limit: Option<i64>,
        now: Timestamp,
    ) -> Result<bool> {
        let driver = connection.driver();
        let used = quote(driver, "used")?;
        let mut statement = Statement::new(driver);
        statement
            .push(&format!(
                "UPDATE {} SET {used} = {used} + ",
                self.table(driver, "usage")?
            ))
            .bind(int(Some(amount)))
            .push(&format!(", {} = ", quote(driver, "updated_at")?))
            .bind(ts(Some(now)));
        self.push_where(
            &mut statement,
            Self::usage_conds(subscriber, feature_id, key),
        )?;
        if let Some(limit) = limit {
            statement
                .push(&format!(" AND {used} + "))
                .bind(int(Some(amount)))
                .push(" <= ")
                .bind(int(Some(limit)));
        }
        if amount < 0 {
            // Releasing never goes below zero.
            statement
                .push(&format!(" AND {used} + "))
                .bind(int(Some(amount)))
                .push(" >= 0");
        }
        Ok(self.run_update(connection, statement).await? > 0)
    }

    /// Set the window's usage to `value`.
    pub(crate) async fn set_usage(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        key: &str,
        value: i64,
        now: Timestamp,
    ) -> Result<()> {
        self.update(
            connection,
            "usage",
            vec![("used", int(Some(value))), ("updated_at", ts(Some(now)))],
            Self::usage_conds(subscriber, feature_id, key),
        )
        .await?;
        Ok(())
    }

    /// `(used, notified)` of a window, zeros when there is no row.
    pub(crate) async fn usage(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        key: &str,
    ) -> Result<(i64, i64)> {
        match self
            .select_one(
                connection,
                "usage",
                Self::usage_conds(subscriber, feature_id, key),
            )
            .await?
        {
            Some(row) => Ok((row.try_get("used")?, row.try_get("notified")?)),
            None => Ok((0, 0)),
        }
    }

    /// Every usage value of the subscriber for windows in `keys` per feature id.
    pub(crate) async fn usage_rows(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<(i64, String, i64)>> {
        self.select(
            connection,
            "usage",
            Self::subscriber_conds(subscriber),
            "id",
        )
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get("feature_id")?,
                row.try_get("period_key")?,
                row.try_get("used")?,
            ))
        })
        .collect()
    }

    pub(crate) async fn set_notified(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        key: &str,
        before: i64,
        mask: i64,
    ) -> Result<bool> {
        let mut conditions = Self::usage_conds(subscriber, feature_id, key);
        conditions.push(Cond::Eq("notified", int(Some(before))));
        Ok(self
            .update(
                connection,
                "usage",
                vec![("notified", int(Some(mask)))],
                conditions,
            )
            .await?
            > 0)
    }

    /// Record a usage event; `false` when its idempotency key was already recorded.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn insert_usage_record(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        idempotency_key: Option<&str>,
        amount: i64,
        key: &str,
        subscription_id: Option<i64>,
        now: Timestamp,
    ) -> Result<bool> {
        self.insert_ignore(
            connection,
            "usage_records",
            vec![
                ("subscriber_type", text(Some(&subscriber.kind))),
                ("subscriber_id", text(Some(&subscriber.id))),
                ("feature_id", int(Some(feature_id))),
                ("idempotency_key", text(idempotency_key)),
                ("amount", int(Some(amount))),
                ("period_key", text(Some(key))),
                ("subscription_id", int(subscription_id)),
                ("created_at", ts(Some(now))),
            ],
        )
        .await
    }

    /// Whether a usage record with this idempotency key exists (a retried request).
    pub(crate) async fn usage_record_exists(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        idempotency_key: &str,
    ) -> Result<bool> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("feature_id", int(Some(feature_id))));
        conditions.push(Cond::Eq("idempotency_key", text(Some(idempotency_key))));
        Ok(self
            .select_one(connection, "usage_records", conditions)
            .await?
            .is_some())
    }

    pub(crate) async fn delete_usage_record(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        feature_id: i64,
        idempotency_key: &str,
    ) -> Result<()> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("feature_id", int(Some(feature_id))));
        conditions.push(Cond::Eq("idempotency_key", text(Some(idempotency_key))));
        self.delete(connection, "usage_records", conditions).await?;
        Ok(())
    }

    // ----- invoices ------------------------------------------------------------------------

    /// Insert an invoice with its lines, or return the existing one with the same idempotency key.
    /// The `bool` is whether it was created now.
    pub(crate) async fn insert_invoice(
        &self,
        connection: &Connection,
        invoice: &Invoice,
        now: Timestamp,
    ) -> Result<(Invoice, bool)> {
        if let Some(key) = &invoice.idempotency_key
            && let Some(existing) = self.invoice_by_key(connection, key).await?
        {
            return Ok((existing, false));
        }
        let driver = connection.driver();
        let columns = vec![
            ("subscriber_type", text(Some(&invoice.subscriber.kind))),
            ("subscriber_id", text(Some(&invoice.subscriber.id))),
            ("subscription_id", int(invoice.subscription_id)),
            ("status", text(Some(invoice.status.as_str()))),
            ("currency", text(Some(&invoice.currency))),
            ("subtotal", int(Some(invoice.subtotal))),
            ("discount", int(Some(invoice.discount))),
            ("total", int(Some(invoice.total))),
            ("period_start", ts(invoice.period_start)),
            ("period_end", ts(invoice.period_end)),
            ("reason", text(Some(&invoice.reason))),
            (
                "periods",
                Value::Integer(Some(i32::try_from(invoice.periods).unwrap_or(1))),
            ),
            ("idempotency_key", text(invoice.idempotency_key.as_deref())),
            ("due_at", ts(invoice.due_at)),
            ("paid_at", ts(invoice.paid_at)),
            (
                "payment_reference",
                text(invoice.payment_reference.as_deref()),
            ),
            ("payment_url", text(invoice.payment_url.as_deref())),
            ("metadata", json_value(driver, &invoice.metadata)),
            ("created_at", ts(Some(now))),
            ("updated_at", ts(Some(now))),
        ];
        let inserted = if invoice.idempotency_key.is_some() {
            if !self.insert_ignore(connection, "invoices", columns).await? {
                let key = invoice.idempotency_key.as_deref().unwrap_or_default();
                let existing = self
                    .invoice_by_key(connection, key)
                    .await?
                    .ok_or_else(|| SubscriptionError::Invalid("invoice vanished".into()))?;
                return Ok((existing, false));
            }
            self.invoice_by_key(
                connection,
                invoice.idempotency_key.as_deref().unwrap_or_default(),
            )
            .await?
            .ok_or_else(|| SubscriptionError::Invalid("invoice vanished".into()))?
            .id
        } else {
            self.insert(connection, "invoices", columns).await?
        };
        let number = format!(
            "{}{inserted:06}",
            crate::service::effective(&self.config).invoice_prefix
        );
        self.update(
            connection,
            "invoices",
            vec![("number", text(Some(&number)))],
            vec![Cond::Eq("id", int(Some(inserted)))],
        )
        .await?;
        for (position, line) in invoice.lines.iter().enumerate() {
            self.insert(
                connection,
                "invoice_lines",
                vec![
                    ("invoice_id", int(Some(inserted))),
                    (
                        "position",
                        Value::Integer(Some(i32::try_from(position).unwrap_or(i32::MAX))),
                    ),
                    ("kind", text(Some(line.kind.as_str()))),
                    ("description", text(Some(&line.description))),
                    ("reference", text(line.reference.as_deref())),
                    ("quantity", int(Some(line.quantity))),
                    ("unit_amount", int(Some(line.unit_amount))),
                    ("amount", int(Some(line.amount))),
                ],
            )
            .await?;
        }
        let saved = self
            .invoice(connection, inserted)
            .await?
            .ok_or(SubscriptionError::InvoiceNotFound(inserted))?;
        Ok((saved, true))
    }

    async fn invoice_by_key(&self, connection: &Connection, key: &str) -> Result<Option<Invoice>> {
        match self
            .select_one(
                connection,
                "invoices",
                vec![Cond::Eq("idempotency_key", text(Some(key)))],
            )
            .await?
        {
            Some(row) => Ok(Some(self.hydrate_invoice(connection, &row).await?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn invoice(
        &self,
        connection: &Connection,
        id: i64,
    ) -> Result<Option<Invoice>> {
        match self
            .select_one(connection, "invoices", vec![Cond::Eq("id", int(Some(id)))])
            .await?
        {
            Some(row) => Ok(Some(self.hydrate_invoice(connection, &row).await?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn invoices_of(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<Invoice>> {
        let rows = self
            .select(
                connection,
                "invoices",
                Self::subscriber_conds(subscriber),
                "id desc",
            )
            .await?;
        let mut invoices = Vec::with_capacity(rows.len());
        for row in &rows {
            invoices.push(self.hydrate_invoice(connection, row).await?);
        }
        Ok(invoices)
    }

    pub(crate) async fn open_invoices(
        &self,
        connection: &Connection,
        subscription_id: i64,
    ) -> Result<Vec<Invoice>> {
        let rows = self
            .select(
                connection,
                "invoices",
                vec![
                    Cond::Eq("subscription_id", int(Some(subscription_id))),
                    Cond::Eq("status", text(Some(InvoiceStatus::Open.as_str()))),
                ],
                "id",
            )
            .await?;
        let mut invoices = Vec::with_capacity(rows.len());
        for row in &rows {
            invoices.push(self.hydrate_invoice(connection, row).await?);
        }
        Ok(invoices)
    }

    async fn hydrate_invoice(&self, connection: &Connection, row: &Row) -> Result<Invoice> {
        let id: i64 = row.try_get("id")?;
        let lines = self
            .select(
                connection,
                "invoice_lines",
                vec![Cond::Eq("invoice_id", int(Some(id)))],
                "position, id",
            )
            .await?
            .iter()
            .map(|line| {
                Ok(InvoiceLine {
                    kind: LineKind::parse(&line.try_get::<String>("kind")?)?,
                    description: line.try_get("description")?,
                    reference: line.try_get("reference")?,
                    quantity: line.try_get("quantity")?,
                    unit_amount: line.try_get("unit_amount")?,
                    amount: line.try_get("amount")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Invoice {
            id,
            number: row.try_get::<Option<String>>("number")?.unwrap_or_default(),
            subscriber: Subscriber::new(
                row.try_get::<String>("subscriber_type")?,
                row.try_get::<String>("subscriber_id")?,
            ),
            subscription_id: row.try_get("subscription_id")?,
            status: InvoiceStatus::parse(&row.try_get::<String>("status")?)?,
            currency: row.try_get("currency")?,
            subtotal: row.try_get("subtotal")?,
            discount: row.try_get("discount")?,
            total: row.try_get("total")?,
            period_start: get_ts(row, "period_start")?,
            period_end: get_ts(row, "period_end")?,
            reason: row.try_get("reason")?,
            periods: i64::from(row.try_get::<i32>("periods")?),
            idempotency_key: row.try_get("idempotency_key")?,
            due_at: get_ts(row, "due_at")?,
            paid_at: get_ts(row, "paid_at")?,
            payment_reference: row.try_get("payment_reference")?,
            payment_url: row.try_get("payment_url")?,
            created_at: get_ts_req(row, "created_at")?,
            lines,
            metadata: get_json(row, "metadata"),
        })
    }

    /// Move an invoice from `from` to `to`; `false` when it wasn't in `from` (someone else moved it).
    pub(crate) async fn transition_invoice(
        &self,
        connection: &Connection,
        id: i64,
        from: InvoiceStatus,
        to: InvoiceStatus,
        sets: Vec<(&'static str, Value<'static>)>,
        now: Timestamp,
    ) -> Result<bool> {
        let mut all = vec![
            ("status", text(Some(to.as_str()))),
            ("updated_at", ts(Some(now))),
        ];
        all.extend(sets);
        Ok(self
            .update(
                connection,
                "invoices",
                all,
                vec![
                    Cond::Eq("id", int(Some(id))),
                    Cond::Eq("status", text(Some(from.as_str()))),
                ],
            )
            .await?
            > 0)
    }

    pub(crate) async fn set_payment_url(
        &self,
        connection: &Connection,
        id: i64,
        url: &str,
        now: Timestamp,
    ) -> Result<()> {
        self.update(
            connection,
            "invoices",
            vec![
                ("payment_url", text(Some(url))),
                ("updated_at", ts(Some(now))),
            ],
            vec![Cond::Eq("id", int(Some(id)))],
        )
        .await?;
        Ok(())
    }

    /// Record a payment; `false` when its reference was already recorded.
    pub(crate) async fn insert_payment(
        &self,
        connection: &Connection,
        payment: &Payment,
    ) -> Result<bool> {
        let driver = connection.driver();
        self.insert_ignore(
            connection,
            "payments",
            vec![
                ("invoice_id", int(Some(payment.invoice_id))),
                ("reference", text(Some(&payment.reference))),
                ("amount", int(Some(payment.amount))),
                ("currency", text(Some(&payment.currency))),
                ("method", text(payment.method.as_deref())),
                ("paid_at", ts(Some(payment.paid_at))),
                ("metadata", json_value(driver, &Json::Null)),
            ],
        )
        .await
    }

    pub(crate) async fn payment_by_reference(
        &self,
        connection: &Connection,
        reference: &str,
    ) -> Result<Option<Payment>> {
        self.select_one(
            connection,
            "payments",
            vec![Cond::Eq("reference", text(Some(reference)))],
        )
        .await?
        .map(|row| {
            Ok(Payment {
                id: row.try_get("id")?,
                invoice_id: row.try_get("invoice_id")?,
                reference: row.try_get("reference")?,
                amount: row.try_get("amount")?,
                currency: row.try_get("currency")?,
                method: row.try_get("method")?,
                paid_at: get_ts_req(&row, "paid_at")?,
            })
        })
        .transpose()
    }

    pub(crate) async fn payments_of_invoice(
        &self,
        connection: &Connection,
        invoice_id: i64,
    ) -> Result<Vec<Payment>> {
        self.select(
            connection,
            "payments",
            vec![Cond::Eq("invoice_id", int(Some(invoice_id)))],
            "id",
        )
        .await?
        .iter()
        .map(|row| {
            Ok(Payment {
                id: row.try_get("id")?,
                invoice_id: row.try_get("invoice_id")?,
                reference: row.try_get("reference")?,
                amount: row.try_get("amount")?,
                currency: row.try_get("currency")?,
                method: row.try_get("method")?,
                paid_at: get_ts_req(row, "paid_at")?,
            })
        })
        .collect()
    }

    // ----- audit ---------------------------------------------------------------------------

    pub(crate) async fn insert_audit(
        &self,
        connection: &Connection,
        entry: &AuditEntry,
    ) -> Result<()> {
        let driver = connection.driver();
        self.insert(
            connection,
            "events",
            vec![
                ("subscriber_type", text(Some(&entry.subscriber.kind))),
                ("subscriber_id", text(Some(&entry.subscriber.id))),
                ("subscription_id", int(entry.subscription_id)),
                ("event", text(Some(&entry.event))),
                ("from_status", text(entry.from_status.as_deref())),
                ("to_status", text(entry.to_status.as_deref())),
                ("actor", text(entry.actor.as_deref())),
                ("data", json_value(driver, &entry.data)),
                ("created_at", ts(Some(entry.created_at))),
            ],
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn audit(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
    ) -> Result<Vec<AuditEntry>> {
        self.select(
            connection,
            "events",
            Self::subscriber_conds(subscriber),
            "id",
        )
        .await?
        .iter()
        .map(|row| {
            Ok(AuditEntry {
                id: row.try_get("id")?,
                subscriber: subscriber.clone(),
                subscription_id: row.try_get("subscription_id")?,
                event: row.try_get("event")?,
                from_status: row.try_get("from_status")?,
                to_status: row.try_get("to_status")?,
                actor: row.try_get("actor")?,
                data: get_json(row, "data"),
                created_at: get_ts_req(row, "created_at")?,
            })
        })
        .collect()
    }

    // ----- gates ---------------------------------------------------------------------------

    pub(crate) async fn upsert_gated_item(
        &self,
        connection: &Connection,
        item: &GatedItem,
        now: Timestamp,
    ) -> Result<()> {
        let driver = connection.driver();
        let sets = |driver| -> Result<Vec<(&'static str, Value<'static>)>> {
            Ok(vec![
                (
                    "requirement",
                    json_value(driver, &serde_json::to_value(&item.requirement)?),
                ),
                (
                    "drip_days",
                    Value::Integer(item.drip_days.map(|d| i32::try_from(d).unwrap_or(i32::MAX))),
                ),
                ("unlock_at", ts(item.unlock_at)),
                (
                    "access_days",
                    Value::Integer(
                        item.access_days
                            .map(|d| i32::try_from(d).unwrap_or(i32::MAX)),
                    ),
                ),
                ("free_preview", boolean(item.free_preview)),
                (
                    "conditions",
                    json_value(driver, &serde_json::to_value(&item.conditions)?),
                ),
                ("updated_at", ts(Some(now))),
            ])
        };
        let conditions = || {
            vec![
                Cond::Eq("item_type", text(Some(&item.item_type))),
                Cond::Eq("item_id", text(Some(&item.item_id))),
            ]
        };
        if self
            .update(connection, "gated_items", sets(driver)?, conditions())
            .await?
            == 0
        {
            let mut columns = vec![
                ("item_type", text(Some(&item.item_type))),
                ("item_id", text(Some(&item.item_id))),
                ("created_at", ts(Some(now))),
            ];
            columns.extend(sets(driver)?);
            if !self
                .insert_ignore(connection, "gated_items", columns)
                .await?
            {
                self.update(connection, "gated_items", sets(driver)?, conditions())
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn gated_item(
        &self,
        connection: &Connection,
        item_type: &str,
        item_id: &str,
    ) -> Result<Option<GatedItem>> {
        self.select_one(
            connection,
            "gated_items",
            vec![
                Cond::Eq("item_type", text(Some(item_type))),
                Cond::Eq("item_id", text(Some(item_id))),
            ],
        )
        .await?
        .map(|row| {
            Ok(GatedItem {
                id: row.try_get("id")?,
                item_type: row.try_get("item_type")?,
                item_id: row.try_get("item_id")?,
                requirement: serde_json::from_value(get_json(&row, "requirement"))?,
                drip_days: row
                    .try_get::<Option<i32>>("drip_days")?
                    .map(|d| u32::try_from(d).unwrap_or(0)),
                unlock_at: get_ts(&row, "unlock_at")?,
                access_days: row
                    .try_get::<Option<i32>>("access_days")?
                    .map(|d| u32::try_from(d).unwrap_or(0)),
                free_preview: get_bool(&row, "free_preview")?,
                conditions: get_json_as(&row, "conditions"),
            })
        })
        .transpose()
    }

    pub(crate) async fn remove_gated_item(
        &self,
        connection: &Connection,
        item_type: &str,
        item_id: &str,
    ) -> Result<u64> {
        self.delete(
            connection,
            "gated_items",
            vec![
                Cond::Eq("item_type", text(Some(item_type))),
                Cond::Eq("item_id", text(Some(item_id))),
            ],
        )
        .await
    }

    pub(crate) async fn insert_item_override(
        &self,
        connection: &Connection,
        o: &ItemOverride,
        now: Timestamp,
    ) -> Result<i64> {
        self.insert(
            connection,
            "item_overrides",
            vec![
                ("subscriber_type", text(Some(&o.subscriber.kind))),
                ("subscriber_id", text(Some(&o.subscriber.id))),
                ("item_type", text(Some(&o.item_type))),
                ("item_id", text(Some(&o.item_id))),
                ("effect", text(Some(o.effect.as_str()))),
                ("ends_at", ts(o.ends_at)),
                ("reason", text(o.reason.as_deref())),
                ("created_at", ts(Some(now))),
                ("updated_at", ts(Some(now))),
            ],
        )
        .await
    }

    pub(crate) async fn delete_item_overrides(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        item_type: &str,
        item_id: &str,
    ) -> Result<u64> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("item_type", text(Some(item_type))));
        conditions.push(Cond::Eq("item_id", text(Some(item_id))));
        self.delete(connection, "item_overrides", conditions).await
    }

    pub(crate) async fn item_overrides(
        &self,
        connection: &Connection,
        subscriber: &Subscriber,
        item_type: &str,
        item_id: &str,
    ) -> Result<Vec<ItemOverride>> {
        let mut conditions = Self::subscriber_conds(subscriber);
        conditions.push(Cond::Eq("item_type", text(Some(item_type))));
        conditions.push(Cond::Eq("item_id", text(Some(item_id))));
        self.select(connection, "item_overrides", conditions, "id")
            .await?
            .iter()
            .map(|row| {
                Ok(ItemOverride {
                    id: row.try_get("id")?,
                    subscriber: subscriber.clone(),
                    item_type: row.try_get("item_type")?,
                    item_id: row.try_get("item_id")?,
                    effect: ItemEffect::parse(&row.try_get::<String>("effect")?)?,
                    ends_at: get_ts(row, "ends_at")?,
                    reason: row.try_get("reason")?,
                })
            })
            .collect()
    }

    /// Delete the trial records, usage and overrides older than `before` (housekeeping).
    pub(crate) async fn prune_usage(
        &self,
        connection: &Connection,
        before: Timestamp,
    ) -> Result<u64> {
        let mut removed = self
            .delete(
                connection,
                "usage",
                vec![
                    Cond::NotNull("period_end"),
                    Cond::Le("period_end", ts(Some(before))),
                ],
            )
            .await?;
        removed += self
            .delete(
                connection,
                "overrides",
                vec![
                    Cond::NotNull("ends_at"),
                    Cond::Le("ends_at", ts(Some(before))),
                ],
            )
            .await?;
        Ok(removed)
    }
}

fn opt_parse<T>(
    value: Option<String>,
    parse: impl Fn(&str) -> Result<T, SubscriptionError>,
) -> Result<Option<T>, SubscriptionError> {
    value.as_deref().map(parse).transpose()
}

fn to_u32(value: Option<i32>) -> Option<u32> {
    value.map(|v| u32::try_from(v).unwrap_or(0))
}

fn decode_category(row: &Row) -> Result<Category> {
    Ok(Category {
        id: row.try_get("id")?,
        slug: row.try_get("slug")?,
        name: get_json_as(row, "name"),
        icon: row.try_get("icon")?,
        sort_order: row.try_get("sort_order")?,
        is_active: get_bool(row, "is_active")?,
    })
}

pub(crate) fn decode_plan(row: &Row) -> Result<Plan> {
    let owner = match (
        row.try_get::<Option<String>>("owner_type")?,
        row.try_get::<Option<String>>("owner_id")?,
    ) {
        (Some(kind), Some(id)) => Some(Subscriber::new(kind, id)),
        _ => None,
    };
    Ok(Plan {
        id: row.try_get("id")?,
        key: row.try_get("key")?,
        family: row.try_get("family")?,
        version: row.try_get("version")?,
        is_latest: get_bool(row, "is_latest")?,
        kind: PlanKind::parse(&row.try_get::<String>("kind")?)?,
        category_id: row.try_get("category_id")?,
        name: get_json_as(row, "name"),
        description: get_json_as(row, "description"),
        is_active: get_bool(row, "is_active")?,
        is_public: get_bool(row, "is_public")?,
        is_featured: get_bool(row, "is_featured")?,
        sort_order: row.try_get("sort_order")?,
        subscriber_types: get_json_as(row, "subscriber_types"),
        all_audiences: get_bool(row, "all_audiences")?,
        audiences: get_json_as(row, "audiences"),
        owner,
        trial_days: to_u32(row.try_get("trial_days")?),
        trial_scope: row.try_get("trial_scope")?,
        trial_end_behavior: TrialEndBehavior::parse(&row.try_get::<String>("trial_end_behavior")?)?,
        grace_days: to_u32(row.try_get("grace_days")?),
        actions: get_json_as(row, "actions"),
        metadata: get_json(row, "metadata"),
    })
}

fn decode_price(row: &Row) -> Result<Price> {
    Ok(Price {
        id: row.try_get("id")?,
        plan_id: row.try_get("plan_id")?,
        interval_unit: IntervalUnit::parse(&row.try_get::<String>("interval_unit")?)?,
        interval_count: to_u32(Some(row.try_get("interval_count")?)).unwrap_or(1),
        recurring: get_bool(row, "recurring")?,
        currency: row.try_get("currency")?,
        amount: row.try_get("amount")?,
        compare_at: row.try_get("compare_at")?,
        label: get_json_as(row, "label"),
        is_default: get_bool(row, "is_default")?,
        active: get_bool(row, "active")?,
        sort_order: row.try_get("sort_order")?,
    })
}

fn decode_feature(row: &Row) -> Result<Feature> {
    Ok(Feature {
        id: row.try_get("id")?,
        key: row.try_get("key")?,
        name: get_json_as(row, "name"),
        description: get_json_as(row, "description"),
        kind: FeatureKind::parse(&row.try_get::<String>("kind")?)?,
        unit: row.try_get("unit")?,
        reset_period: ResetPeriod::parse(&row.try_get::<String>("reset_period")?)?,
        overage: Overage::parse(&row.try_get::<String>("overage")?)?,
        thresholds: get_json_as(row, "thresholds"),
        display: Display::parse(&row.try_get::<String>("display")?)?,
        upsell_plan: row.try_get("upsell_plan")?,
        always_available: get_bool(row, "always_available")?,
        every_plan: get_bool(row, "every_plan")?,
        trial_days: to_u32(row.try_get("trial_days")?),
        trial_uses: row.try_get("trial_uses")?,
        sort_order: row.try_get("sort_order")?,
        metadata: get_json(row, "metadata"),
    })
}

fn decode_plan_feature(row: &Row) -> Result<PlanFeature> {
    Ok(PlanFeature {
        plan_id: row.try_get("plan_id")?,
        feature_id: row.try_get("feature_id")?,
        enabled: get_bool(row, "enabled")?,
        limit: row.try_get("limit_value")?,
        reset_period: opt_parse(row.try_get("reset_period")?, ResetPeriod::parse)?,
        overage: opt_parse(row.try_get("overage")?, Overage::parse)?,
        display: opt_parse(row.try_get("display")?, Display::parse)?,
        unit_price: row.try_get("unit_price")?,
    })
}

pub(crate) fn decode_subscription(row: &Row) -> Result<Subscription> {
    Ok(Subscription {
        id: row.try_get("id")?,
        subscriber: Subscriber::new(
            row.try_get::<String>("subscriber_type")?,
            row.try_get::<String>("subscriber_id")?,
        ),
        slot: row.try_get("slot")?,
        plan_id: row.try_get("plan_id")?,
        price_id: row.try_get("price_id")?,
        quantity: row.try_get("quantity")?,
        status: Status::parse(&row.try_get::<String>("status")?)?,
        trial_ends_at: get_ts(row, "trial_ends_at")?,
        trial_end_behavior: TrialEndBehavior::parse(&row.try_get::<String>("trial_end_behavior")?)?,
        started_at: get_ts_req(row, "started_at")?,
        period_start: get_ts_req(row, "period_start")?,
        period_end: get_ts(row, "period_end")?,
        grace_days: to_u32(Some(row.try_get("grace_days")?)).unwrap_or(0),
        suspend_days: to_u32(Some(row.try_get("suspend_days")?)).unwrap_or(0),
        recurring: get_bool(row, "recurring")?,
        cancel_at_period_end: get_bool(row, "cancel_at_period_end")?,
        canceled_at: get_ts(row, "canceled_at")?,
        ended_at: get_ts(row, "ended_at")?,
        paused_at: get_ts(row, "paused_at")?,
        resumes_at: get_ts(row, "resumes_at")?,
        suspended_at: get_ts(row, "suspended_at")?,
        scheduled_plan_id: row.try_get("scheduled_plan_id")?,
        scheduled_price_id: row.try_get("scheduled_price_id")?,
        dunning_stage: row.try_get("dunning_stage")?,
        reminder_stage: row.try_get("reminder_stage")?,
        ever_paid: get_bool(row, "ever_paid")?,
        comped: get_bool(row, "comped")?,
        auto_renew: get_bool(row, "auto_renew")?,
        lock_version: row.try_get("lock_version")?,
        metadata: get_json(row, "metadata"),
    })
}
