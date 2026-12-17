//! The package's migrations.
//!
//! Table names come from [`SubscriptionsConfig::table_prefix`]: the migrations read the config
//! section from the running application when they run, so register the provider (or put a
//! `SubscriptionsConfig` in the config) before migrating.

use crate::config::SubscriptionsConfig;
use crate::error::SubscriptionError;

laravel::db::migrations!(fn package_migrations = "database/migrations");

/// Every migration of the package, for `app.migrations().add(..)`.
#[must_use]
pub fn all() -> laravel::db::Migrations {
    package_migrations()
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
