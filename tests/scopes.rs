//! Central and tenant subscriptions side by side, with laravel-rust-tenants: one shared database and
//! a database per tenant, on every backend. The platform sells plans to its tenants (central
//! records) while each tenant sells its own plans to its students (tenant records), in one process.

#![cfg(feature = "tenancy")]

mod common;

use common::tenancy_app::{provision, run};
use subscriptions::config::Realm;
use subscriptions::integrations::tenancy::TENANT;
use subscriptions::model::{IntervalUnit, Plan, PlanFeature, Price};
use subscriptions::subscribing::SubscribeOptions;
use subscriptions::{Scope, Subscriber, Subscriptions};
use tenancy::{Tenancy, Tenant};

laravel::db::migrations!(fn legacy_migrations = "tests/fixtures/legacy_migrations");

fn student() -> Subscriber {
    Subscriber::new("student", 7)
}

fn tenant_subscriber(tenant: &Tenant) -> Subscriber {
    Subscriber::new(TENANT, tenant.id.to_string())
}

/// A tenant's own catalog: the shared seed (the same plan keys in every owner) plus a `course`
/// plan for students with `credits` AI credits a month.
async fn seed_school(subs: &Subscriptions, credits: i64) {
    common::seed(subs).await;
    subs.create_plan(Plan::new("course").for_types(["student"]).all_audiences())
        .await
        .unwrap();
    subs.add_price(
        "course",
        Price::recurring(100, "EGP", IntervalUnit::Month, 1).default_price(),
    )
    .await
    .unwrap();
    subs.set_plan_feature("course", "ai_credits", PlanFeature::limit(credits))
        .await
        .unwrap();
    subs.subscribe(&student(), "course", SubscribeOptions::new().comped())
        .await
        .unwrap();
}

async fn limit(subs: &Subscriptions, subscriber: &Subscriber, feature: &str) -> Option<i64> {
    subs.check(subscriber, feature).await.unwrap().limit
}

async fn used(subs: &Subscriptions, subscriber: &Subscriber, feature: &str) -> Option<i64> {
    subs.check(subscriber, feature).await.unwrap().used
}

/// How many subscription rows in the central database belong to tenants.
async fn tenant_rows_in_central_database() -> i64 {
    Scope::Central
        .run(async {
            let mut total = 0;
            for table in subscriptions::migrations::TABLES {
                total += laravel::db::default_connection()
                    .unwrap()
                    .query(laravel::db::AssertSqlSafe(format!(
                        "SELECT COUNT(*) FROM subs_{table} WHERE tenant_id <> ''"
                    )))
                    .scalar::<i64>()
                    .await
                    .unwrap()
                    .unwrap_or(0);
            }
            total
        })
        .await
        .unwrap()
}

/// How many subscription rows in `tenant`'s scope (its own database with database isolation)
/// belong to someone else.
async fn foreign_rows_in(tenancy: &Tenancy, tenant: &Tenant) -> i64 {
    let id = tenant.id.to_string();
    tenancy
        .run(tenant.clone(), async move {
            let mut total = 0;
            for table in subscriptions::migrations::TABLES {
                total += laravel::db::default_connection()
                    .unwrap()
                    .query(laravel::db::AssertSqlSafe(format!(
                        "SELECT COUNT(*) FROM subs_{table} WHERE tenant_id <> '{id}'"
                    )))
                    .scalar::<i64>()
                    .await
                    .unwrap()
                    .unwrap_or(0);
            }
            total
        })
        .await
        .unwrap()
}

async fn exercise(tenancy: Tenancy, per_tenant: bool) {
    let subs = Subscriptions::current().await.unwrap();
    assert_eq!(subs.scope(), &Scope::Current);
    let a = provision(&tenancy).await;
    let b = provision(&tenancy).await;
    let central = subs.central();
    let sa = subs.for_tenant(&a.id);
    let sb = subs.for_tenant(&b.id);

    // The platform's catalog and its tenants' subscriptions, written from central context.
    common::seed(&central).await;
    central
        .subscribe(
            &tenant_subscriber(&a),
            "pro",
            SubscribeOptions::new().comped(),
        )
        .await
        .unwrap();
    central
        .subscribe(
            &tenant_subscriber(&b),
            "basic",
            SubscribeOptions::new().comped(),
        )
        .await
        .unwrap();
    // Each tenant's catalog, with the same plan keys, and its student's subscription.
    seed_school(&sa, 3).await;
    seed_school(&sb, 30).await;

    // Each owner sees only its own records (and caches only its own facts).
    assert_eq!(
        limit(&central, &tenant_subscriber(&a), "students").await,
        Some(100)
    );
    assert_eq!(
        limit(&central, &tenant_subscriber(&b), "students").await,
        Some(10)
    );
    assert_eq!(limit(&sa, &student(), "ai_credits").await, Some(3));
    assert_eq!(limit(&sb, &student(), "ai_credits").await, Some(30));
    assert_eq!(
        limit(&sa, &student(), "ai_credits").await,
        Some(3),
        "cached per owner"
    );
    assert!(
        central
            .subscriptions_of(&student())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        sa.subscriptions_of(&tenant_subscriber(&a))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !central
            .catalog()
            .await
            .unwrap()
            .plans
            .iter()
            .any(|plan| plan.key == "course")
    );
    assert_eq!(
        subs.catalog().await.unwrap().plans.len(),
        3,
        "central context"
    );

    // Where the rows physically are.
    let in_central = tenant_rows_in_central_database().await;
    if per_tenant {
        assert_eq!(
            in_central, 0,
            "tenant rows leaked into the central database"
        );
    } else {
        assert!(in_central > 0);
    }

    // Inside tenant A: the current scope is A; the platform and tenant B are still reachable.
    let inside = tenancy
        .run(a.clone(), {
            let (subs, sb, a) = (subs.clone(), sb.clone(), a.clone());
            async move {
                (
                    limit(&subs, &student(), "ai_credits").await,
                    limit(&subs.central(), &tenant_subscriber(&a), "students").await,
                    limit(&sb, &student(), "ai_credits").await,
                )
            }
        })
        .await
        .unwrap();
    assert_eq!(inside, (Some(3), Some(100), Some(30)));

    // The realms keep working, and only pick the default scope.
    let mut config = common::config();
    config.realm = Realm::Central;
    let saas = Subscriptions::builder(config).build();
    assert_eq!(saas.scope(), &Scope::Central);
    let from_inside = tenancy
        .run(a.clone(), {
            let (saas, a) = (saas.clone(), a.clone());
            async move { limit(&saas, &tenant_subscriber(&a), "students").await }
        })
        .await
        .unwrap();
    assert_eq!(
        from_inside,
        Some(100),
        "Realm::Central reads the platform's records"
    );
    assert_eq!(
        limit(&saas.for_tenant(&a.id), &student(), "ai_credits").await,
        Some(3),
        "a central-realm service can work for a tenant"
    );
    let mut config = common::config();
    config.realm = Realm::Tenant;
    let own = Subscriptions::builder(config).build();
    assert!(
        own.subscriptions_of(&student()).await.is_err(),
        "no current tenant"
    );
    assert_eq!(
        limit(&own.for_tenant(&b.id), &student(), "ai_credits").await,
        Some(30)
    );
    assert_eq!(
        limit(&own.central(), &tenant_subscriber(&b), "students").await,
        Some(10),
        "a tenant-realm service can work for the platform"
    );
    if per_tenant {
        assert_eq!(tenant_rows_in_central_database().await, 0);
    }

    // An unknown tenant is an error, not the central database.
    assert!(subs.for_tenant(987_654_321).catalog().await.is_err());

    // Concurrent owners on one task, each consuming its own credits.
    let consume = |subs: Subscriptions, subscriber: Subscriber| async move {
        subs.try_consume(&subscriber, "ai_credits", 1, None)
            .await
            .unwrap();
        used(&subs, &subscriber, "ai_credits").await
    };
    let (on_central, in_a, in_b) = tokio::join!(
        consume(central.clone(), tenant_subscriber(&a)),
        tenancy.run(a.clone(), consume(subs.clone(), student())),
        consume(sb.clone(), student()),
    );
    assert_eq!(on_central, Some(1));
    assert_eq!(in_a.unwrap(), Some(1));
    assert_eq!(in_b, Some(1));
    assert_eq!(used(&sa, &student(), "ai_credits").await, Some(1));

    // Central records written from inside a tenant scope land centrally.
    tenancy
        .run(a.clone(), {
            let (subs, a) = (subs.clone(), a.clone());
            async move {
                subs.central()
                    .try_consume(&tenant_subscriber(&a), "ai_credits", 1, None)
                    .await
                    .unwrap();
            }
        })
        .await
        .unwrap();
    assert_eq!(
        used(&central, &tenant_subscriber(&a), "ai_credits").await,
        Some(2)
    );
    if per_tenant {
        assert_eq!(tenant_rows_in_central_database().await, 0);
        assert_eq!(
            foreign_rows_in(&tenancy, &a).await,
            0,
            "only A's rows in A's database"
        );
        assert_eq!(
            foreign_rows_in(&tenancy, &b).await,
            0,
            "only B's rows in B's database"
        );
    }

    // A spawned task keeps its tenant.
    let spawned = tenancy
        .run(a.clone(), async {
            tenancy::spawn(async {
                let subs = Subscriptions::current().await.unwrap();
                limit(&subs, &student(), "ai_credits").await
            })
            .await
            .unwrap()
        })
        .await
        .unwrap();
    assert_eq!(spawned, Some(3));

    // The scheduled job of one owner leaves the others alone.
    let report = sa.process(true).await.unwrap();
    assert_eq!(report.examined, 1, "tenant A has one subscription");
    let report = central.process(true).await.unwrap();
    assert_eq!(report.examined, 2, "the platform has two");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_shared_database_keeps_owners_apart() {
    for backend in common::backends() {
        run(
            backend,
            "none",
            "sshared",
            |p| p,
            None,
            async |_, tenancy| exercise(tenancy, false).await,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_per_tenant_keeps_owners_apart() {
    for backend in common::backends() {
        run(
            backend,
            "database",
            "spertenant",
            |p| p,
            None,
            async |_, tenancy| exercise(tenancy, true).await,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn upgrading_a_tenant_database_marks_its_rows() {
    for backend in common::backends() {
        run(
            backend,
            "database",
            "supgrade",
            |p| p,
            Some(legacy_migrations),
            async |_, tenancy| {
                let tenant = provision(&tenancy).await;
                let id = tenant.id.to_string();
                let backfilled = tenancy
                    .run(tenant.clone(), async {
                        // A row written by 0.1.2, before the owner column.
                        let name = r#"{"en":"Legacy"}"#;
                        laravel::db::query!(
                            "INSERT INTO subs_plan_categories (slug, name) VALUES ('legacy', {name})"
                        )
                        .insert()
                        .await
                        .unwrap();
                        let migrations = subscriptions::migrations::tenant();
                        laravel_database::db::migrations::Migrator {
                            connection: laravel::db::default_connection().unwrap(),
                            migrations: &migrations,
                        }
                        .migrate(|_| {})
                        .await
                        .unwrap();
                        laravel::db::query!("SELECT tenant_id FROM subs_plan_categories")
                            .scalar::<String>()
                            .await
                            .unwrap()
                    })
                    .await
                    .unwrap();
                assert_eq!(backfilled.as_deref(), Some(id.as_str()));
                let subs = Subscriptions::current().await.unwrap();
                let categories = subs.for_tenant(&id).catalog().await.unwrap().categories;
                assert_eq!(categories.len(), 1, "the old row stays the tenant's");
                assert_eq!(categories[0].slug, "legacy");
            },
        )
        .await;
    }
}
