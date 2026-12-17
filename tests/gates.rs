//! Content gating for courses and anything else (R36–R40, R52; invariants I6, I12, I13).

mod common;

use laravel::time::ToSpan;
use subscriptions::Subscriber;
use subscriptions::gates::AccessAction;
use subscriptions::model::GatedItem as Item;
use subscriptions::model::{
    Feature, FeatureKind, GatedItem, IntervalUnit, OverrideMode, Plan, PlanAction, PlanFeature,
    Price, Requirement,
};
use subscriptions::subscribing::{PaymentDetails, SubscribeOptions};

/// A course sold as its own plan: students subscribe per course, in the slot `course:<id>`.
async fn course_catalog(subs: &subscriptions::Subscriptions) {
    subs.define_feature(Feature::new("exams", FeatureKind::Boolean))
        .await
        .unwrap();
    subs.create_plan(
        Plan::new("course-7")
            .name("en", "Rust course")
            .for_types(["student"])
            .all_audiences(),
    )
    .await
    .unwrap();
    subs.add_price(
        "course-7",
        Price::recurring(300, "EGP", IntervalUnit::Month, 1).default_price(),
    )
    .await
    .unwrap();
    subs.set_plan_feature("course-7", "exams", PlanFeature::enabled())
        .await
        .unwrap();
    subs.create_plan(Plan::new("course-8").for_types(["student"]).all_audiences())
        .await
        .unwrap();
    subs.add_price(
        "course-8",
        Price::recurring(200, "EGP", IntervalUnit::Month, 1),
    )
    .await
    .unwrap();

    subs.gate(GatedItem::new(
        "course",
        7,
        Requirement::plans(["course-7"]),
    ))
    .await
    .unwrap();
    subs.gate(GatedItem::new("lesson", 71, Requirement::plans(["course-7"])).free_preview())
        .await
        .unwrap();
    subs.gate(GatedItem::new("lesson", 72, Requirement::plans(["course-7"])).drip_days(7))
        .await
        .unwrap();
    subs.gate(GatedItem::new("exam", 73, Requirement::feature("exams")))
        .await
        .unwrap();
    subs.gate(GatedItem::new("lesson", 74, Requirement::plans(["course-7"])).access_days(10))
        .await
        .unwrap();
    subs.gate(GatedItem::new("lesson", 75, Requirement::any()))
        .await
        .unwrap();
    subs.gate(GatedItem::new("page", 1, Requirement::Free))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_course_subscription_unlocks_its_items() {
    common::run(
        "gate_course",
        common::config(),
        |b| b,
        async |app, subs| {
            course_catalog(&subs).await;
            let student = Subscriber::new("student", 42);

            // Not subscribed: enroll, with the course plan as the upsell; the free preview shows.
            let course = subs.access(&student, "course", "7").await.unwrap();
            assert_eq!(course.action, AccessAction::Enroll);
            assert!(!course.allowed);
            assert_eq!(course.required_plans, ["course-7"]);
            assert_eq!(
                course.upsell.as_ref().map(|u| u.family.as_str()),
                Some("course-7")
            );
            assert_eq!(
                subs.access(&student, "lesson", "71").await.unwrap().action,
                AccessAction::Preview
            );
            // Ungated and free items are open to anyone.
            assert!(
                subs.access(&student, "lesson", "999")
                    .await
                    .unwrap()
                    .allowed
            );
            assert!(subs.access(&student, "page", "1").await.unwrap().allowed);

            let subscribed = subs
                .subscribe(
                    &student,
                    "course-7",
                    SubscribeOptions::new()
                        .slot("course:7")
                        .paid(PaymentDetails::new("p0")),
                )
                .await
                .unwrap();
            let end = subscribed.subscription.subscription.period_end.unwrap();
            let open = subs.access(&student, "course", "7").await.unwrap();
            assert!(open.allowed);
            assert_eq!(
                open.expires_at,
                Some(end),
                "access follows the period (I12)"
            );
            assert_eq!(open.subscription_id, Some(subscribed.subscription.id()));
            // Through the feature resolver (I6).
            assert!(subs.access(&student, "exam", "73").await.unwrap().allowed);
            assert!(subs.access(&student, "lesson", "75").await.unwrap().allowed);

            // R37: drip.
            let drip = subs.access(&student, "lesson", "72").await.unwrap();
            assert_eq!(drip.action, AccessAction::ComingSoon);
            assert_eq!(drip.reason.as_deref(), Some("drip"));
            assert!(drip.unlocks_at.is_some());
            app.travel(8.days());
            assert!(subs.access(&student, "lesson", "72").await.unwrap().allowed);

            // R38: an item open for 10 days of the period.
            let ten = subs.access(&student, "lesson", "74").await.unwrap();
            assert!(ten.allowed);
            app.travel(3.days());
            let over = subs.access(&student, "lesson", "74").await.unwrap();
            assert_eq!(over.action, AccessAction::Renew);
            assert_eq!(over.reason.as_deref(), Some("access_expired"));

            // Another course's items stay locked.
            subs.gate(GatedItem::new(
                "course",
                8,
                Requirement::plans(["course-8"]),
            ))
            .await
            .unwrap();
            assert_eq!(
                subs.access(&student, "course", "8").await.unwrap().action,
                AccessAction::Enroll
            );

            // I12: renewing extends access, and the period-relative item opens again.
            app.travel(21.days());
            let lapsed = subs.access(&student, "course", "7").await.unwrap();
            assert!(lapsed.allowed, "grace keeps access");
            app.travel(10.days());
            let lapsed = subs.access(&student, "course", "7").await.unwrap();
            assert_eq!(lapsed.action, AccessAction::Renew);
            let renewal = subs
                .renew(subscribed.subscription.id(), 1, false)
                .await
                .unwrap();
            subs.pay_invoice(renewal.invoice.id, PaymentDetails::new("p1"))
                .await
                .unwrap();
            let renewed = subs.access(&student, "course", "7").await.unwrap();
            assert!(renewed.allowed);
            assert!(renewed.expires_at.unwrap() > end);
            // The 10-day item counts from the new period's start (a late renewal continues from the
            // old end, so those days have passed already).
            let view = subs
                .subscription(subscribed.subscription.id())
                .await
                .unwrap();
            assert_eq!(view.subscription.period_start, end);
            let ten = subs.access(&student, "lesson", "74").await.unwrap();
            assert_eq!(ten.expires_at, Some(end.checked_add(240.hours()).unwrap()));
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_releases_overrides_and_conditions() {
    common::run(
        "gate_overrides",
        common::config(),
        |b| {
            b.condition(
                "finished_previous",
                |subscriber: Subscriber, _item: Item| async move {
                    Ok(if subscriber.id == "1" {
                        None
                    } else {
                        Some("finish_lesson_1".to_owned())
                    })
                },
            )
        },
        async |app, subs| {
            course_catalog(&subs).await;
            let release = common::now().checked_add(48.hours()).unwrap();
            subs.gate(GatedItem::new("lesson", 80, Requirement::Free).unlock_at(release))
                .await
                .unwrap();
            subs.gate(
                GatedItem::new("lesson", 81, Requirement::Free).condition("finished_previous"),
            )
            .await
            .unwrap();
            subs.gate(GatedItem::new("lesson", 82, Requirement::Free).condition("not_registered"))
                .await
                .unwrap();

            let one = Subscriber::new("student", 1);
            let two = Subscriber::new("student", 2);
            // R37: a scheduled release.
            let soon = subs.access(&one, "lesson", "80").await.unwrap();
            assert_eq!(soon.action, AccessAction::ComingSoon);
            assert_eq!(soon.unlocks_at, Some(release));
            // R40: conditions decide per subscriber; an unknown condition locks (fail closed).
            assert!(subs.access(&one, "lesson", "81").await.unwrap().allowed);
            let locked = subs.access(&two, "lesson", "81").await.unwrap();
            assert_eq!(locked.action, AccessAction::Locked);
            assert_eq!(locked.reason.as_deref(), Some("finish_lesson_1"));
            assert_eq!(
                subs.access(&one, "lesson", "82").await.unwrap().action,
                AccessAction::Locked
            );

            // R39: an operator grant (with an expiry) opens a paid item; a lock closes an open one.
            let until = common::now().checked_add(24.hours()).unwrap();
            subs.grant_item(&one, "course", "7", Some(until), Some("scholarship"))
                .await
                .unwrap();
            let granted = subs.access(&one, "course", "7").await.unwrap();
            assert!(granted.allowed);
            assert_eq!(granted.expires_at, Some(until));
            subs.lock_item(&one, "page", "1", None, Some("abuse"))
                .await
                .unwrap();
            assert_eq!(
                subs.access(&one, "page", "1").await.unwrap().action,
                AccessAction::Locked
            );
            assert_eq!(
                subs.clear_item_overrides(&one, "page", "1").await.unwrap(),
                1
            );
            assert!(subs.access(&one, "page", "1").await.unwrap().allowed);
            app.travel(49.hours());
            assert!(
                !subs.access(&one, "course", "7").await.unwrap().allowed,
                "the grant expired"
            );
            assert!(
                subs.access(&one, "lesson", "80").await.unwrap().allowed,
                "released"
            );

            // Removing a gate opens the item.
            subs.ungate("course", "7").await.unwrap();
            assert!(subs.access(&one, "course", "7").await.unwrap().allowed);
            assert!(subs.gated_item("course", "7").await.unwrap().is_none());
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_actions_run_once_on_activation() {
    // R52 / I13: a closed set of actions, run once per plan.
    common::run(
        "gate_actions",
        common::config(),
        |b| b,
        async |_app, subs| {
            course_catalog(&subs).await;
            subs.define_feature(Feature::new("certificates", FeatureKind::Boolean))
                .await
                .unwrap();
            subs.create_plan(
                Plan::new("bundle")
                    .for_types(["student"])
                    .all_audiences()
                    .action(PlanAction::GrantItem {
                        item_type: "course".into(),
                        item_id: "7".into(),
                        days: None,
                    })
                    .action(PlanAction::GrantFeature {
                        feature: "certificates".into(),
                        mode: OverrideMode::Enable,
                        value: None,
                        days: Some(30),
                    })
                    .action(PlanAction::Dispatch {
                        name: "welcome_pack".into(),
                        payload: serde_json::json!({"books": 2}),
                    }),
            )
            .await
            .unwrap();
            subs.add_price(
                "bundle",
                Price::recurring(900, "EGP", IntervalUnit::Month, 1),
            )
            .await
            .unwrap();

            let student = Subscriber::new("student", 5);
            let paid = subs
                .subscribe(
                    &student,
                    "bundle",
                    SubscribeOptions::new().paid(PaymentDetails::new("b0")),
                )
                .await
                .unwrap();
            assert!(subs.access(&student, "course", "7").await.unwrap().allowed);
            assert!(subs.can(&student, "certificates").await);
            // A renewal doesn't run them again.
            let renewal = subs.renew(paid.subscription.id(), 1, false).await.unwrap();
            subs.pay_invoice(renewal.invoice.id, PaymentDetails::new("b1"))
                .await
                .unwrap();
            let trail = common::trail(&subs, &student).await;
            assert_eq!(
                trail
                    .iter()
                    .filter(|e| *e == "plan_action.dispatched")
                    .count(),
                1,
                "{trail:?}"
            );
            assert_eq!(subs.overrides(&student).await.unwrap().len(), 1);
            // The stored form is data, never code.
            let plan = subs.plan("bundle").await.unwrap();
            let json = serde_json::to_value(&plan.actions).unwrap();
            assert_eq!(json[0]["type"], "grant_item");
        },
    )
    .await;
}
