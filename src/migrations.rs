//! The package's migrations.
//!
//! Table names come from [`SubscriptionsConfig::table_prefix`]: the migrations read the config
//! section from the running application when they run, so register the provider (or put a
//! `SubscriptionsConfig` in the config) before migrating.
//!
//! Every table has a `tenant_id` column (`''` for the central application). Where the tables must
//! exist depends on the tenancy layout (see the README's *Tenancy and scopes* section):
//!
//! | Layout | `migrate` (central) | `tenants:migrate` |
//! |---|---|---|
//! | no tenancy, or one shared database (`TENANCY_ISOLATION=none`, `rls`) | [`central`] | nothing |
//! | database (or schema) per tenant, tenants only | nothing | [`tenant`] |
//! | database per tenant, central and tenant records | [`central`] | [`tenant`] |

use crate::config::SubscriptionsConfig;
use crate::error::SubscriptionError;

laravel::db::migrations!(fn package_migrations = "database/migrations");
laravel::db::migrations!(fn settings_migrations = "database/settings");

/// Every migration of the package, for `app.migrations().add(..)`.
#[must_use]
pub fn all() -> laravel::db::Migrations {
    package_migrations()
}

/// The migrations for the central database: the same set as [`all`].
#[must_use]
pub fn central() -> laravel::db::Migrations {
    package_migrations()
}

/// The migrations for each tenant's own database, for `TenancyBuilder::tenant_migrations`: the
/// same set as [`all`]. Running them on an existing tenant database marks the rows already there
/// as that tenant's.
#[must_use]
pub fn tenant() -> laravel::db::Migrations {
    package_migrations()
}

/// The `spatie/laravel-settings` table, for
/// [`DatabaseSettings`](crate::overrides::DatabaseSettings).
#[must_use]
pub fn settings_table() -> laravel::db::Migrations {
    settings_migrations()
}

/// Mark the rows of a tenant's own database as that tenant's (`tenant_id = <id>` where it is
/// `''`), when the migration runs inside a tenant scope on a connection of its own (database or
/// schema isolation). Rows in a central or shared database stay central.
#[cfg(feature = "tenancy")]
pub(crate) async fn adopt_rows(
    tx: &mut laravel::db::Transaction<'_>,
    config: &SubscriptionsConfig,
) -> laravel::Result<()> {
    let Some(tenant) = tenancy::current_id() else {
        return Ok(());
    };
    let Ok(tenancy) = tenancy::Tenancy::current_instance().await else {
        return Ok(());
    };
    if !matches!(
        tenancy.config().database.isolation,
        tenancy::config::Isolation::Database | tenancy::config::Isolation::Schema
    ) {
        return Ok(());
    }
    if laravel::db::default_connection()?.name() == tenancy.central_connection() {
        return Ok(());
    }
    let driver = tx.driver();
    let placeholder = match driver {
        laravel::db::Driver::Postgres => "$1",
        _ => "?",
    };
    for name in TABLES {
        let table = crate::sql::quote(driver, &config.table(name)?)?;
        tx.query(laravel::db::AssertSqlSafe(format!(
            "UPDATE {table} SET tenant_id = {placeholder} WHERE tenant_id = ''"
        )))
        .bind(tenant.to_string())
        .update()
        .await?;
    }
    Ok(())
}

#[cfg(not(feature = "tenancy"))]
pub(crate) async fn adopt_rows(
    _tx: &mut laravel::db::Transaction<'_>,
    _config: &SubscriptionsConfig,
) -> laravel::Result<()> {
    Ok(())
}

/// The configuration the migrations build table names from.
pub(crate) fn config() -> laravel::Result<SubscriptionsConfig> {
    let config = laravel::config()
        .get::<SubscriptionsConfig>()
        .cloned()
        .unwrap_or_default();
    validate(&config)?;
    Ok(config)
}

/// Check that every table name the configuration produces is a valid identifier.
pub(crate) fn validate(config: &SubscriptionsConfig) -> laravel::Result<()> {
    for table in TABLES {
        config.table(table)?;
    }
    if config.table_prefix.len() > 40 {
        return Err(SubscriptionError::Config(
            "the table prefix is longer than 40 characters".into(),
        )
        .into());
    }
    Ok(())
}

/// Every table the package creates, without the prefix.
pub const TABLES: [&str; 18] = [
    "plan_categories",
    "plans",
    "prices",
    "features",
    "plan_features",
    "subscriptions",
    "subscription_addons",
    "overrides",
    "trials",
    "feature_trials",
    "usage",
    "usage_records",
    "invoices",
    "invoice_lines",
    "payments",
    "events",
    "gated_items",
    "item_overrides",
];

/// Run the package's pending migrations on `connection` (recorded in its `migrations` table), for
/// a connection the application manages itself. Returns how many ran.
///
/// # Errors
///
/// Fails when a migration fails.
pub async fn run(connection: laravel::db::Connection) -> laravel::Result<usize> {
    let migrations = all();
    let migrator = laravel_database::db::migrations::Migrator {
        connection,
        migrations: &migrations,
    };
    migrator.migrate(|_| {}).await
}
