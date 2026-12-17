//! The spatie-compatible settings table on every backend, and a service reading it.

mod common;

use serde_json::json;
use subscriptions::overrides::{
    DatabaseSettings, SettingsProvider, SettingsProviders, StaticSettings, TenantRows,
};
use subscriptions::subscribing::{SubscribeOptions, TrialChoice};
use subscriptions::{Owner, Subscriber, Subscriptions};

const GROUP: &str = subscriptions::overrides::GROUP;

#[tokio::test(flavor = "multi_thread")]
async fn the_settings_table_holds_central_and_tenant_values() {
    for backend in common::backends() {
        let (app, database) = common::app(backend, "overrides_db", common::config());
        app.scope(async || {
            let connection = laravel::db::default_connection().unwrap();
            subscriptions::migrations::run(connection.clone())
                .await
                .unwrap();
            let migrations = subscriptions::migrations::settings_table();
            laravel_database::db::migrations::Migrator {
                connection: connection.clone(),
                migrations: &migrations,
            }
            .migrate(|_| {})
            .await
            .unwrap();

            let settings = DatabaseSettings::new().tenant_rows(TenantRows::CentralTable);
            let seven = Owner::Tenant("7".into());
            settings
                .put(&Owner::Central, GROUP, "grace_days", &json!(3), false)
                .await
                .unwrap();
            settings
                .put(&Owner::Central, GROUP, "trials_enabled", &json!(true), true)
                .await
                .unwrap();
            settings
                .put(
                    &Owner::Central,
                    GROUP,
                    "invoice_prefix",
                    &json!("INV-"),
                    false,
                )
                .await
                .unwrap();
            settings
                .put(&seven, GROUP, "grace_days", &json!(9), false)
                .await
                .unwrap();
            settings
                .put(&seven, GROUP, "trials_enabled", &json!(false), false)
                .await
                .unwrap();
            settings
                .put(&seven, GROUP, "grace_days", &json!(12), false)
                .await
                .unwrap();

            let central = settings.load(&Owner::Central, GROUP).await.unwrap();
            assert_eq!(central["grace_days"].value, json!(3));
            assert!(central["trials_enabled"].locked);
            let rows = settings.load(&seven, GROUP).await.unwrap();
            assert_eq!(
                rows["grace_days"].value,
                json!(12),
                "replaced, not duplicated"
            );

            let providers = SettingsProviders::new().with(settings.clone());
            let merged = providers.resolve(&seven, GROUP).await.unwrap();
            assert_eq!(merged["grace_days"], json!(12));
            assert_eq!(merged["trials_enabled"], json!(true), "locked centrally");
            assert_eq!(merged["invoice_prefix"], json!("INV-"));

            settings.forget(&seven, GROUP, "grace_days").await.unwrap();
            assert!(
                !settings
                    .load(&seven, GROUP)
                    .await
                    .unwrap()
                    .contains_key("grace_days")
            );

            // A service reads them (a later provider wins over an earlier one).
            let subs = Subscriptions::builder(common::config())
                .settings(settings.clone())
                .settings(StaticSettings::new().set(Owner::Central, GROUP, "locale", json!("ar")))
                .build();
            let effective = subs.settings().await.unwrap();
            assert_eq!((effective.grace_days, effective.locale.as_str()), (3, "ar"));
            assert_eq!(subs.for_tenant(7).settings().await.unwrap().grace_days, 3);
            common::seed(&subs).await;
            let started = subs
                .subscribe(
                    &Subscriber::new("tenant", 1),
                    "basic",
                    SubscribeOptions::new().trial(TrialChoice::Skip),
                )
                .await
                .unwrap();
            assert!(started.invoice.unwrap().number.starts_with("INV-"));
            assert_eq!(started.subscription.subscription.grace_days, 3);
            connection.close().await;
        })
        .await;
        common::drop_database(backend, &database);
    }
}
