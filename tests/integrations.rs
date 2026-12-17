//! The tenancy and money integrations (R46–R48).

mod common;

#[cfg(feature = "money")]
mod money_feature {
    use super::common;
    use money::format::Locale;
    use subscriptions::model::{IntervalUnit, Price};
    use subscriptions::subscribing::{PaymentDetails, SubscribeOptions};

    #[tokio::test(flavor = "multi_thread")]
    async fn prices_and_invoices_as_money() {
        common::run(
            "int_money",
            common::config(),
            |b| b,
            async |_app, subs| {
                common::seed(&subs).await;
                // R46: unknown currency codes are refused when the price is written.
                let error = subs
                    .add_price(
                        "basic",
                        Price::recurring(100, "ZZZ", IntervalUnit::Month, 1),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    subscriptions::error::as_subscription_error(&error).map(|e| e.code()),
                    Some("invalid")
                );

                let offers = subs.offers(&common::tenant(9), false).await.unwrap();
                let basic = offers.iter().find(|o| o.plan.key == "basic").unwrap();
                let usd = basic.prices.iter().find(|p| p.currency == "USD").unwrap();
                let money = usd.money().unwrap();
                assert_eq!(money.minor(), 50);
                assert_eq!(money.currency().code(), "USD");
                assert!(usd.format(Locale::En).unwrap().contains("0.50"));

                let tenant = common::tenant(1);
                let paid = subs
                    .subscribe(
                        &tenant,
                        "pro",
                        SubscribeOptions::new()
                            .quantity(3)
                            .paid(PaymentDetails::new("p0")),
                    )
                    .await
                    .unwrap();
                let invoice = paid.invoice.unwrap();
                assert!(invoice.verify_totals().unwrap());
                assert_eq!(invoice.total_money().unwrap().minor(), 3000);
                assert_eq!(invoice.subtotal_money().unwrap().minor(), 3000);
                assert_eq!(invoice.discount_money().unwrap().minor(), 0);
                let lines = invoice.line_money().unwrap();
                assert_eq!(lines.len(), invoice.lines.len());
                assert!(lines.iter().all(|(_, m)| m.currency().code() == "EGP"));

                // A tampered invoice no longer adds up.
                let mut tampered = invoice.clone();
                tampered.total += 1;
                assert!(!tampered.verify_totals().unwrap());
            },
        )
        .await;
    }
}

#[cfg(feature = "tenancy")]
mod tenancy_feature {
    use super::common;
    use laravel::Application;
    use subscriptions::config::Realm;
    use subscriptions::integrations::tenancy::{TENANT, current_tenant};
    use subscriptions::model::{IntervalUnit, Plan, Price};
    use subscriptions::subscribing::SubscribeOptions;
    use subscriptions::{AsSubscriber as _, Subscriber, Subscriptions};
    use tenancy::provision::Provisioner;
    use tenancy::{Tenancy, TenancyConfig, TenancyServiceProvider, Tenant};

    fn application(label: &str) -> (Application, String) {
        let central = tenancy::testing::database_name(label);
        let label = label.to_owned();
        let app = Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_envs([
                ("DB_CONNECTION", "pgsql".to_owned()),
                (
                    "DATABASE_URL",
                    format!("{}/{central}", common::server_url()),
                ),
                ("CACHE_STORE", "memory".to_owned()),
                ("QUEUE_CONNECTION", "sync".to_owned()),
                ("SESSION_DRIVER", "memory".to_owned()),
            ])
            .with_config(move |config, _| {
                tenancy::testing::configure(config.section_mut::<TenancyConfig>(), &label);
                config.set(common::config());
            })
            .with_providers(|providers| {
                // Every tenant database gets the subscription tables (the tenant's own plans).
                providers.add(TenancyServiceProvider::new().bootstrappers(|builder| {
                    builder
                        .default_bootstrappers()
                        .tenant_migrations(subscriptions::migrations::all())
                }));
            })
            .create();
        (app, central)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tenants_as_subscribers_audiences_and_realms() {
        use futures::FutureExt as _;

        if !common::postgres_available() {
            return;
        }
        let (app, central) = application("subs_tenancy");
        app.freeze_second();
        let outcome = app
            .scope(async || {
                let tenancy = Tenancy::current_instance().await.unwrap();
                let admin = tenancy.admin();
                admin.drop_database(&central).await.unwrap();
                admin.create_database(&central).await.unwrap();
                tenancy::testing::fresh_central(&tenancy, &tenancy::migrations::central())
                    .await
                    .unwrap();
                let outcome = std::panic::AssertUnwindSafe(scenario(tenancy.clone()))
                    .catch_unwind()
                    .await;
                tenancy.registry().flush_idle();
                for tenant in tenancy.store().all(None).await.unwrap_or_default() {
                    let _ = tenancy::testing::teardown(&tenancy, &tenant).await;
                }
                laravel::db::manager().disconnect(&tenancy.central_connection());
                admin.drop_database(&central).await.unwrap();
                outcome
            })
            .await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    async fn scenario(tenancy: Tenancy) {
        // The platform's plans for tenants live in the central database.
        let connection = laravel::db::default_connection().unwrap();
        subscriptions::migrations::run(connection).await.unwrap();
        let mut central_config = common::config();
        central_config.realm = Realm::Central;
        let saas = Subscriptions::builder(central_config).build();
        common::seed(&saas).await;
        saas.create_plan(
            Plan::new("school")
                .for_types([TENANT])
                .audiences(["school"]),
        )
        .await
        .unwrap();
        saas.add_price(
            "school",
            Price::recurring(700, "EGP", IntervalUnit::Month, 1),
        )
        .await
        .unwrap();

        let provisioner = Provisioner::new(tenancy.clone());
        let fresh = || tenancy::testing::fresh_id(tenancy.config().id_kind);
        let school = provisioner
            .provision(Tenant::new(fresh()).with_type("school"))
            .await
            .unwrap();
        let center = provisioner
            .provision(Tenant::new(fresh()).with_type("center"))
            .await
            .unwrap();

        // R47: a tenant is the subscriber ("tenant", id).
        let subscriber = school.subscriber();
        assert_eq!(subscriber.kind, TENANT);
        assert_eq!(subscriber.id, school.id.to_string());
        assert!(current_tenant().is_none(), "central context");

        // Its type is its audience: the school plan is offered to schools only.
        let keys = |offers: Vec<subscriptions::catalog::PlanOffer>| {
            offers
                .into_iter()
                .map(|offer| offer.plan.key)
                .collect::<Vec<_>>()
        };
        let offered = keys(saas.offers(&subscriber, false).await.unwrap());
        assert!(offered.contains(&"school".to_owned()), "{offered:?}");
        let other = center.subscriber();
        let offered = keys(saas.offers(&other, false).await.unwrap());
        assert!(!offered.contains(&"school".to_owned()), "{offered:?}");
        assert!(
            saas.subscribe(&other, "school", SubscribeOptions::new().comped())
                .await
                .is_err()
        );
        saas.subscribe(&subscriber, "school", SubscribeOptions::new().comped())
            .await
            .unwrap();

        // Inside the tenant: the current tenant is the subscriber, and the central realm still
        // reads the platform's subscription of the tenant.
        let (inside, central_view) = tenancy
            .run(school.clone(), {
                let saas = saas.clone();
                async move {
                    let me = current_tenant().unwrap();
                    let view = saas.subscription_in(&me, "default").await.unwrap();
                    (Some(me), view.map(|v| v.plan.key))
                }
            })
            .await
            .unwrap();
        assert_eq!(inside, Some(subscriber.clone()));
        assert_eq!(central_view.as_deref(), Some("school"));

        // The tenant's own student plans live in the tenant's database (Realm::Tenant).
        let mut tenant_config = common::config();
        tenant_config.realm = Realm::Tenant;
        let own = Subscriptions::builder(tenant_config).build();
        let student = Subscriber::new("student", 7);
        tenancy
            .run(school.clone(), {
                let own = own.clone();
                let student = student.clone();
                async move {
                    common::seed(&own).await;
                    own.create_plan(Plan::new("course").for_types(["student"]).all_audiences())
                        .await
                        .unwrap();
                    own.add_price(
                        "course",
                        Price::recurring(100, "EGP", IntervalUnit::Month, 1),
                    )
                    .await
                    .unwrap();
                    own.subscribe(&student, "course", SubscribeOptions::new().comped())
                        .await
                        .unwrap();
                }
            })
            .await
            .unwrap();
        // Outside any tenant the tenant realm refuses to guess.
        assert!(own.subscriptions_of(&student).await.is_err());
        // The other tenant's database doesn't have that student's subscription.
        let elsewhere = tenancy
            .run(center.clone(), {
                let own = own.clone();
                let student = student.clone();
                async move { own.subscriptions_of(&student).await.unwrap().len() }
            })
            .await
            .unwrap();
        assert_eq!(elsewhere, 0);

        // The job runs once per tenant (of a type), each in its own database.
        let runs = own.process_tenants(None, true).await.unwrap();
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().all(|run| run.report.is_ok()), "{runs:?}");
        let examined: Vec<usize> = runs
            .iter()
            .map(|run| run.report.as_ref().unwrap().examined)
            .collect();
        assert_eq!(examined.iter().sum::<usize>(), 1, "{examined:?}");
        let schools = own.process_tenants(Some("school"), true).await.unwrap();
        assert_eq!(schools.len(), 1);
        assert_eq!(schools[0].tenant, school.id);
    }
}
