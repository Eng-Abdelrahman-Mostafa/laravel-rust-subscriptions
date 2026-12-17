mod common;

use laravel::time::ToSpan;
use subscriptions::Subscriber;
use subscriptions::model::{
    Feature, FeatureKind, IntervalUnit, Plan, PlanFeature, Price, ResetPeriod, Status,
};
use subscriptions::subscribing::SubscribeOptions;

#[tokio::test(flavor = "multi_thread")]
async fn a_subscriber_trials_pays_and_consumes() {
    common::run(
        "smoke",
        common::config(),
        |b| b,
        async |app, subs| {
            subs.define_feature(
                Feature::new("ai_credits", FeatureKind::Consumable).reset(ResetPeriod::Monthly),
            )
            .await
            .unwrap();
            subs.create_plan(
                Plan::new("pro")
                    .name("en", "Pro")
                    .for_types(["tenant"])
                    .all_audiences()
                    .trial_days(14),
            )
            .await
            .unwrap();
            subs.add_price(
                "pro",
                Price::recurring(1000, "EGP", IntervalUnit::Month, 1).default_price(),
            )
            .await
            .unwrap();
            subs.set_plan_feature("pro", "ai_credits", PlanFeature::limit(3))
                .await
                .unwrap();

            let tenant = Subscriber::new("tenant", 1);
            let subscribed = subs
                .subscribe(&tenant, "pro", SubscribeOptions::new())
                .await
                .unwrap();
            assert_eq!(subscribed.subscription.status(), Status::Trialing);

            for _ in 0..3 {
                subs.consume(&tenant, "ai_credits", 1, None).await.unwrap();
            }
            assert!(subs.consume(&tenant, "ai_credits", 1, None).await.is_err());
            assert_eq!(
                subs.remaining(&tenant, "ai_credits").await.unwrap(),
                Some(0)
            );

            app.travel(15.days());
            let view = subs
                .subscription(subscribed.subscription.id())
                .await
                .unwrap();
            assert_eq!(view.status(), Status::PastDue);

            let renewal = subs.renew(view.id(), 1, false).await.unwrap();
            assert_eq!(renewal.invoice.total, 1000);
            let paid = subs
                .pay_invoice(
                    renewal.invoice.id,
                    subscriptions::subscribing::PaymentDetails::new("pay_1"),
                )
                .await
                .unwrap();
            assert!(paid.applied);
            assert_eq!(
                subs.subscription(view.id()).await.unwrap().status(),
                Status::Active
            );
            let again = subs
                .pay_invoice(
                    renewal.invoice.id,
                    subscriptions::subscribing::PaymentDetails::new("pay_1"),
                )
                .await
                .unwrap();
            assert!(!again.applied);
            let snapshot = subs.snapshot(&tenant).await.unwrap();
            assert!(snapshot.enabled_features.contains(&"ai_credits".to_owned()));
        },
    )
    .await;
}
