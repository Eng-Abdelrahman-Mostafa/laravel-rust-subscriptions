//! Per-tenant settings applied by the service: each tenant's trial, grace and invoice policy, from
//! the spatie-compatible settings table, in one shared database and with a database per tenant.

#![cfg(feature = "tenancy")]

mod common;

use laravel::time::ToSpan;
use serde_json::json;
use subscriptions::model::Status;
use subscriptions::overrides::DatabaseSettings;
use subscriptions::subscribing::SubscribeOptions;
use subscriptions::{Owner, Scope, Subscriber, Subscriptions, SubscriptionsSettings};

const GROUP: &str = subscriptions::overrides::GROUP;

async fn exercise(app: &laravel::Application, tenancy: tenancy::Tenancy) {
    let a = common::tenancy_app::provision(&tenancy).await;
    let b = common::tenancy_app::provision(&tenancy).await;
    let (oa, ob) = (
        Owner::Tenant(a.id.to_string()),
        Owner::Tenant(b.id.to_string()),
    );
    let settings = DatabaseSettings::new();
    // The platform's policy; suspension length is locked for everyone.
    settings
        .put(
            &Owner::Central,
            GROUP,
            "invoice_prefix",
            &json!("PLAT-"),
            false,
        )
        .await
        .unwrap();
    settings
        .put(&Owner::Central, GROUP, "suspend_days", &json!(2), true)
        .await
        .unwrap();
    // Tenant A: no trials, long grace. Tenant B: no grace, tries to change the locked value.
    for (key, value) in [
        ("trials_enabled", json!(false)),
        ("grace_days", json!(10)),
        ("invoice_prefix", json!("A-")),
    ] {
        settings.put(&oa, GROUP, key, &value, false).await.unwrap();
    }
    for (key, value) in [("grace_days", json!("0")), ("suspend_days", json!(50))] {
        settings.put(&ob, GROUP, key, &value, false).await.unwrap();
    }

    let subs = Subscriptions::current().await.unwrap();
    let (central, sa, sb) = (
        subs.central(),
        subs.for_tenant(&a.id),
        subs.for_tenant(&b.id),
    );

    // The effective settings of each owner.
    assert_eq!(central.settings().await.unwrap().invoice_prefix, "PLAT-");
    let in_a = sa.settings().await.unwrap();
    assert!(!in_a.trials_enabled);
    assert_eq!((in_a.grace_days, in_a.invoice_prefix.as_str()), (10, "A-"));
    let in_b = SubscriptionsSettings::resolve(&Scope::tenant(&b.id))
        .await
        .unwrap();
    assert_eq!(
        (in_b.grace_days, in_b.suspend_days),
        (0, 2),
        "locked centrally"
    );
    assert_eq!(in_b.invoice_prefix, "PLAT-", "falls back to the platform's");
    let inside = tenancy
        .run(a.clone(), async {
            Subscriptions::current()
                .await
                .unwrap()
                .settings()
                .await
                .unwrap()
                .grace_days
        })
        .await
        .unwrap();
    assert_eq!(inside, 10, "the current tenant's settings inside its scope");

    // The policies take effect: the same plan, subscribed the same way in each owner.
    let customer = Subscriber::new("tenant", "customer");
    for owner in [&central, &sa, &sb] {
        common::seed(owner).await;
    }
    let on_platform = central
        .subscribe(&customer, "basic", SubscribeOptions::new())
        .await
        .unwrap();
    assert_eq!(on_platform.subscription.status(), Status::Trialing);
    let in_a = sa
        .subscribe(&customer, "basic", SubscribeOptions::new())
        .await
        .unwrap();
    assert_eq!(
        in_a.subscription.status(),
        Status::PastDue,
        "tenant A gives no trial: the first invoice is due now"
    );
    assert!(in_a.invoice.unwrap().number.starts_with("A-"));
    let in_b = sb
        .subscribe(&customer, "basic", SubscribeOptions::new())
        .await
        .unwrap();
    assert_eq!(in_b.subscription.status(), Status::Trialing);

    // Eight days later: the trials have ended unpaid.
    app.travel(8.days());
    let state =
        |subs: Subscriptions, id: i64| async move { subs.subscription(id).await.unwrap().state };
    let platform = state(central.clone(), on_platform.subscription.id()).await;
    assert!(platform.in_grace && platform.entitled, "the default grace");
    let a_state = state(sa.clone(), in_a.subscription.id()).await;
    assert!(
        a_state.in_grace && a_state.entitled,
        "tenant A's ten days of grace"
    );
    let b_state = state(sb.clone(), in_b.subscription.id()).await;
    assert_eq!(b_state.status, Status::Suspended, "tenant B gives no grace");
    assert!(!b_state.entitled);
    assert!(sa.can(&customer, "students").await);
    assert!(!sb.can(&customer, "students").await);
    app.travel(3.days());
    let b_state = state(sb.clone(), in_b.subscription.id()).await;
    assert_eq!(
        b_state.status,
        Status::Expired,
        "the locked two-day suspension"
    );

    // The scheduled job over every tenant, each with its own settings.
    let runs = subs.process_tenants(None, true).await.unwrap();
    assert_eq!(runs.len(), 2);
    for run in runs {
        assert_eq!(run.report.unwrap().examined, 1, "tenant {}", run.tenant);
    }

    // A stored value that doesn't parse is an error naming the key, for that owner only.
    settings
        .put(&ob, GROUP, "grace_days", &json!("soon"), false)
        .await
        .unwrap();
    let error = sb.catalog().await.unwrap_err().to_string();
    assert!(error.contains("grace_days"), "{error}");
    assert!(sa.catalog().await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn tenant_policies_in_one_shared_database() {
    for backend in common::backends() {
        common::tenancy_app::run(
            backend,
            "none",
            "sset_shared",
            |p| p.settings(DatabaseSettings::new()),
            None,
            async |app, tenancy| exercise(app, tenancy).await,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tenant_policies_in_their_own_databases() {
    for backend in common::backends() {
        common::tenancy_app::run(
            backend,
            "database",
            "sset_pertenant",
            |p| p.settings(DatabaseSettings::new()),
            None,
            async |app, tenancy| exercise(app, tenancy).await,
        )
        .await;
    }
}
