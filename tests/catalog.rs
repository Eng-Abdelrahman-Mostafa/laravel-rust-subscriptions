//! The catalog: plans, categories, prices, versions, visibility, add-ons and the feature registry
//! (R4–R13, invariant I4).

mod common;

use subscriptions::catalog::PlanOffer;
use subscriptions::model::{
    Category, Feature, FeatureKind, IntervalUnit, Plan, PlanFeature, Price, Status,
};
use subscriptions::subscribing::SubscribeOptions;
use subscriptions::{Subscriber, SubscriptionError};

fn keys(offers: &[PlanOffer]) -> Vec<String> {
    offers.iter().map(|o| o.plan.key.clone()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn plans_prices_categories_and_features_round_trip() {
    common::run(
        "catalog_round_trip",
        common::config(),
        |b| b,
        async |_app, subs| {
            let category = subs
                .save_category(
                    Category::new("schools")
                        .name("en", "Schools")
                        .name("ar", "مدارس")
                        .icon("school"),
                )
                .await
                .unwrap();
            assert!(category.id > 0);
            // Saving by slug again updates, it doesn't duplicate.
            let again = subs
                .save_category(Category::new("schools").sort_order(3))
                .await
                .unwrap();
            assert_eq!(again.id, category.id);

            subs.define_feature(Feature::new("exams", FeatureKind::Limit).name("ar", "الامتحانات"))
                .await
                .unwrap();
            // Defining a feature twice updates it (the registry lives in the database, R10).
            let exams = subs
                .define_feature(Feature::new("exams", FeatureKind::Limit).unit("exam"))
                .await
                .unwrap();
            assert_eq!(exams.unit.as_deref(), Some("exam"));

            subs.create_plan(
                Plan::new("school")
                    .name("en", "School")
                    .name("ar", "مدرسة")
                    .category(category.id)
                    .for_types(["tenant"])
                    .all_audiences()
                    .featured(),
            )
            .await
            .unwrap();
            let monthly = subs
                .add_price(
                    "school",
                    Price::recurring(1000, "EGP", IntervalUnit::Month, 1).default_price(),
                )
                .await
                .unwrap();
            let yearly = subs
                .add_price(
                    "school",
                    Price::recurring(10_000, "EGP", IntervalUnit::Year, 1).compare_at(12_000),
                )
                .await
                .unwrap();
            subs.add_price("school", Price::lifetime(50_000, "EGP"))
                .await
                .unwrap();
            subs.set_plan_feature("school", "exams", PlanFeature::limit(20))
                .await
                .unwrap();

            let plan = subs.plan("school").await.unwrap();
            assert_eq!(plan.display_name("ar"), "مدرسة");
            assert!(plan.is_featured);
            let catalog = subs.catalog().await.unwrap();
            assert_eq!(catalog.prices_of(plan.id).len(), 3);
            assert_eq!(catalog.default_price(plan.id, None).unwrap().id, monthly.id);
            assert_eq!(catalog.price(yearly.id).unwrap().compare_at, Some(12_000));
            assert_eq!(
                catalog.plan_facts(&plan).feature(exams.id).unwrap().limit,
                Some(20)
            );

            // A plan feature can be removed again.
            subs.remove_plan_feature("school", "exams").await.unwrap();
            let catalog = subs.catalog().await.unwrap();
            assert!(catalog.plan_facts(&plan).feature(exams.id).is_none());

            // Invalid input is refused.
            assert!(
                subs.add_price(
                    "school",
                    Price::recurring(-1, "EGP", IntervalUnit::Month, 1)
                )
                .await
                .is_err()
            );
            assert!(
                subs.add_price("school", Price::recurring(1, "EG", IntervalUnit::Month, 1))
                    .await
                    .is_err()
            );
            assert!(
                subs.add_price("nope", Price::recurring(1, "EGP", IntervalUnit::Month, 1))
                    .await
                    .is_err()
            );
            assert!(subs.create_plan(Plan::new("school")).await.is_err());
            assert!(subs.create_plan(Plan::new("Bad Key!")).await.is_err());
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn visibility_follows_types_audiences_and_owner() {
    // I4: an empty audience list offers to no one; "everyone" is an explicit flag.
    let mut config = common::config();
    config.cache.enabled = false;
    common::run(
        "catalog_visibility",
        config,
        |b| {
            b.audiences(|subscriber: Subscriber| async move {
                Ok(if subscriber.id == "1" {
                    vec!["school".to_owned()]
                } else {
                    vec!["center".to_owned()]
                })
            })
        },
        async |_app, subs| {
            subs.create_plan(Plan::new("everyone").for_types(["tenant"]).all_audiences())
                .await
                .unwrap();
            subs.create_plan(
                Plan::new("schools")
                    .for_types(["tenant"])
                    .audiences(["school"]),
            )
            .await
            .unwrap();
            subs.create_plan(Plan::new("nobody").for_types(["tenant"]))
                .await
                .unwrap();
            subs.create_plan(Plan::new("students").for_types(["student"]).all_audiences())
                .await
                .unwrap();
            subs.create_plan(
                Plan::new("hidden")
                    .for_types(["tenant"])
                    .all_audiences()
                    .unlisted(),
            )
            .await
            .unwrap();
            subs.create_plan(
                Plan::new("retired")
                    .for_types(["tenant"])
                    .all_audiences()
                    .active(false),
            )
            .await
            .unwrap();
            subs.create_plan(
                Plan::new("custom")
                    .for_types(["tenant"])
                    .private_to(common::tenant(2)),
            )
            .await
            .unwrap();

            let school = common::tenant(1);
            let center = common::tenant(2);
            let mut school_offers = keys(&subs.offers(&school, false).await.unwrap());
            school_offers.sort();
            assert_eq!(school_offers, ["everyone", "schools"]);
            let mut center_offers = keys(&subs.offers(&center, false).await.unwrap());
            center_offers.sort();
            assert_eq!(center_offers, ["custom", "everyone"]);
            assert_eq!(
                keys(
                    &subs
                        .offers(&Subscriber::new("student", 9), false)
                        .await
                        .unwrap()
                ),
                ["students"]
            );

            // Subscribing uses the same rule (I4).
            for plan in ["nobody", "retired", "custom", "students"] {
                let error = subs
                    .subscribe(&school, plan, SubscribeOptions::new())
                    .await
                    .unwrap_err();
                assert_eq!(
                    subscriptions::error::as_subscription_error(&error)
                        .map(SubscriptionError::code),
                    Some("plan_not_available"),
                    "{plan}"
                );
            }
            // Unlisted plans can be subscribed to with a direct link, and an operator can assign
            // a plan nobody is offered.
            subs.subscribe(&school, "hidden", SubscribeOptions::new())
                .await
                .unwrap();
            subs.subscribe(
                &school,
                "nobody",
                SubscribeOptions::new().slot("extra").assign(),
            )
            .await
            .unwrap();
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn versions_grandfather_existing_subscribers() {
    common::run(
        "catalog_versions",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let early = common::tenant(1);
            let first = subs
                .subscribe(&early, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            assert_eq!(first.subscription.plan.key, "basic");

            // A new version with a higher limit and price: new subscribers get it, the existing one
            // keeps version 1 (R8).
            let v2 = subs.publish_version("basic").await.unwrap();
            assert_eq!(v2.key, "basic@2");
            assert_eq!(v2.version, 2);
            subs.set_plan_feature("basic@2", "students", PlanFeature::limit(15))
                .await
                .unwrap();

            let late = common::tenant(2);
            let second = subs
                .subscribe(&late, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            assert_eq!(second.subscription.plan.key, "basic@2");
            assert_eq!(subs.remaining(&early, "students").await.unwrap(), Some(10));
            assert_eq!(subs.remaining(&late, "students").await.unwrap(), Some(15));

            // Only the latest version is listed; the old one is still renewable by its holders.
            let catalog = subs.catalog().await.unwrap();
            let old = catalog.plan("basic").unwrap();
            assert!(!old.is_latest);
            assert_eq!(catalog.latest("basic").unwrap().key, "basic@2");
            let offers = keys(&subs.offers(&common::tenant(3), false).await.unwrap());
            assert!(
                offers.contains(&"basic@2".to_owned()) && !offers.contains(&"basic".to_owned())
            );
            // The copied prices came along.
            assert_eq!(
                catalog.prices_of(catalog.latest("basic").unwrap().id).len(),
                2
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn offers_describe_prices_features_and_trials() {
    common::run(
        "catalog_offers",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let subscriber = common::tenant(1);
            let offers = subs.offers(&subscriber, false).await.unwrap();
            let pro = offers.iter().find(|o| o.plan.key == "pro").unwrap();
            assert_eq!(pro.trial_days, Some(14));
            assert!(!pro.current);
            let students = pro.features.iter().find(|f| f.key == "students").unwrap();
            assert!(students.included);
            assert_eq!(students.limit, Some(100));
            let beta = pro.features.iter().find(|f| f.key == "beta").unwrap();
            assert!(!beta.included);
            // Add-ons are listed separately.
            assert!(!keys(&offers).contains(&"seats".to_owned()));
            assert_eq!(
                keys(&subs.offers(&subscriber, true).await.unwrap()),
                ["seats"]
            );

            // After a trial the offer shows no trial for the same plan (R19), and marks the current
            // plan.
            subs.subscribe(&subscriber, "pro", SubscribeOptions::new())
                .await
                .unwrap();
            let offers = subs.offers(&subscriber, false).await.unwrap();
            let pro = offers.iter().find(|o| o.plan.key == "pro").unwrap();
            assert!(pro.current);
            assert_eq!(pro.trial_days, None);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn add_ons_add_their_limits() {
    common::run(
        "catalog_addons",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let subscriber = common::tenant(1);
            let subscribed = subs
                .subscribe(&subscriber, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            let id = subscribed.subscription.id();
            assert_eq!(
                subs.remaining(&subscriber, "students").await.unwrap(),
                Some(10)
            );

            let view = subs.add_addon(id, "seats", 2).await.unwrap();
            assert_eq!(view.addons.len(), 1);
            assert_eq!(
                subs.remaining(&subscriber, "students").await.unwrap(),
                Some(50)
            );
            // Changing the quantity replaces it.
            subs.add_addon(id, "seats", 1).await.unwrap();
            assert_eq!(
                subs.remaining(&subscriber, "students").await.unwrap(),
                Some(30)
            );
            // A base plan isn't an add-on.
            assert!(subs.add_addon(id, "pro", 1).await.is_err());
            subs.remove_addon(id, "seats").await.unwrap();
            assert_eq!(
                subs.remaining(&subscriber, "students").await.unwrap(),
                Some(10)
            );
            assert_eq!(
                subs.subscription(id).await.unwrap().status(),
                Status::Active
            );
        },
    )
    .await;
}
