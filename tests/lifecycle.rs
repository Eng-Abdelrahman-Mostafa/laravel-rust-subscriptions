//! Subscribing, trials, payment, renewal, plan changes and the state machine (R18–R27, R29;
//! invariants I1, I2, I5, I7, I11, I17).

mod common;

use laravel::time::ToSpan;
use subscriptions::model::{InvoiceStatus, Plan, PlanFeature, Status};
use subscriptions::subscribing::{ChangeOptions, PaymentDetails, SubscribeOptions, TrialChoice};
use subscriptions::{Subscriber, SubscriptionError};

fn code(error: &laravel::Error) -> Option<&'static str> {
    subscriptions::error::as_subscription_error(error).map(SubscriptionError::code)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trial_runs_into_grace_suspension_and_expiry_by_the_clock() {
    common::run(
        "life_states",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let subscribed = subs
                .subscribe(&tenant, "basic", SubscribeOptions::new())
                .await
                .unwrap();
            let id = subscribed.subscription.id();
            let state = &subscribed.subscription.state;
            // I17: a trial is a trial, with whole days left (I11).
            assert_eq!(state.status, Status::Trialing);
            assert!(state.on_trial && state.entitled);
            assert_eq!(state.trial_days_remaining, Some(7));
            assert!(subs.can(&tenant, "students").await);

            // I1: the state follows the clock without the scheduled job.
            app.travel(8.days());
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.status(), Status::PastDue);
            assert!(view.state.in_grace);
            assert_eq!(view.state.grace_days_remaining, Some(4));
            assert_eq!(
                view.subscription.status,
                Status::Trialing,
                "the stored status is only a cache"
            );
            assert!(
                subs.can(&tenant, "students").await,
                "grace keeps the plan (I6)"
            );

            app.travel(5.days());
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.status(), Status::Suspended);
            assert!(!subs.can(&tenant, "students").await);
            // I5: always-available features work in every state.
            assert!(subs.can(&tenant, "support").await);
            let decision = subs.check(&tenant, "students").await.unwrap();
            assert_eq!(
                decision.reason.map(|r| r.as_str()),
                Some("subscription_inactive")
            );

            app.travel(31.days());
            assert_eq!(
                subs.subscription(id).await.unwrap().status(),
                Status::Expired
            );
            assert!(subs.can(&tenant, "support").await);
            // An expired subscription doesn't block a new one in its slot.
            let again = subs
                .subscribe(&tenant, "pro", SubscribeOptions::new().comped())
                .await
                .unwrap();
            assert_ne!(again.subscription.id(), id);
            assert_eq!(subs.history(&tenant).await.unwrap().len(), 2);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_trial_per_subscriber_and_scope() {
    common::run(
        "life_one_trial",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            subs.create_plan(
                Plan::new("starter")
                    .for_types(["tenant"])
                    .all_audiences()
                    .trial_days(10)
                    .shared_trial("platform"),
            )
            .await
            .unwrap();
            subs.create_plan(
                Plan::new("growth")
                    .for_types(["tenant"])
                    .all_audiences()
                    .trial_days(10)
                    .shared_trial("platform"),
            )
            .await
            .unwrap();
            for plan in ["starter", "growth"] {
                subs.add_price(
                    plan,
                    subscriptions::model::Price::recurring(
                        300,
                        "EGP",
                        subscriptions::model::IntervalUnit::Month,
                        1,
                    ),
                )
                .await
                .unwrap();
            }

            let tenant = common::tenant(1);
            let first = subs
                .subscribe(&tenant, "basic", SubscribeOptions::new())
                .await
                .unwrap();
            assert_eq!(first.subscription.status(), Status::Trialing);
            subs.cancel(first.subscription.id(), true, Some("testing"))
                .await
                .unwrap();

            // R19: the same plan's trial isn't given twice; the subscription starts unpaid instead.
            let second = subs
                .subscribe(&tenant, "basic", SubscribeOptions::new())
                .await
                .unwrap();
            assert_eq!(second.subscription.status(), Status::PastDue);
            assert!(second.invoice.is_some());
            subs.cancel(second.subscription.id(), true, None)
                .await
                .unwrap();
            let error = subs
                .subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new().trial(TrialChoice::Require),
                )
                .await
                .unwrap_err();
            assert_eq!(code(&error), Some("trial_used"));

            // Plans sharing a trial scope share one trial.
            let starter = subs
                .subscribe(&tenant, "starter", SubscribeOptions::new())
                .await
                .unwrap();
            assert_eq!(starter.subscription.status(), Status::Trialing);
            subs.cancel(starter.subscription.id(), true, None)
                .await
                .unwrap();
            let growth = subs
                .subscribe(&tenant, "growth", SubscribeOptions::new())
                .await
                .unwrap();
            assert_eq!(growth.subscription.status(), Status::PastDue);
            subs.cancel(growth.subscription.id(), true, None)
                .await
                .unwrap();

            // Skipping the trial is allowed; requiring one of a plan without a trial isn't.
            let skipped = subs
                .subscribe(
                    &common::tenant(2),
                    "pro",
                    SubscribeOptions::new().trial(TrialChoice::Skip),
                )
                .await
                .unwrap();
            assert_eq!(skipped.subscription.status(), Status::PastDue);
            subs.create_plan(Plan::new("plain").for_types(["tenant"]).all_audiences())
                .await
                .unwrap();
            subs.add_price(
                "plain",
                subscriptions::model::Price::recurring(
                    10,
                    "EGP",
                    subscriptions::model::IntervalUnit::Month,
                    1,
                ),
            )
            .await
            .unwrap();
            let error = subs
                .subscribe(
                    &common::tenant(3),
                    "plain",
                    SubscribeOptions::new().trial(TrialChoice::Require),
                )
                .await
                .unwrap_err();
            assert_eq!(code(&error), Some("no_trial"));
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn paying_converts_a_trial_in_place_and_is_idempotent() {
    common::run(
        "life_convert",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let trial = subs
                .subscribe(&tenant, "pro", SubscribeOptions::new())
                .await
                .unwrap();
            assert_eq!(trial.subscription.status(), Status::Trialing);
            app.travel(3.days());

            let paid = subs
                .subscribe(
                    &tenant,
                    "pro",
                    SubscribeOptions::new().paid(PaymentDetails::new("pay_1").method("card")),
                )
                .await
                .unwrap();
            // R21: the same subscription, active, its period starting now.
            assert_eq!(paid.subscription.id(), trial.subscription.id());
            assert_eq!(paid.subscription.status(), Status::Active);
            assert!(!paid.subscription.state.on_trial);
            assert_eq!(
                paid.subscription.state.days_remaining.map(|d| d >= 28),
                Some(true)
            );
            let invoice = paid.invoice.clone().unwrap();
            assert_eq!(invoice.status, InvoiceStatus::Paid);
            assert_eq!(invoice.total, 1000);

            // I7: the same payment again changes nothing.
            let again = subs
                .subscribe(
                    &tenant,
                    "pro",
                    SubscribeOptions::new().paid(PaymentDetails::new("pay_1")),
                )
                .await
                .unwrap();
            assert_eq!(again.subscription.id(), paid.subscription.id());
            assert_eq!(
                again.subscription.subscription.period_end,
                paid.subscription.subscription.period_end
            );
            let applied = subs
                .pay_invoice(invoice.id, PaymentDetails::new("pay_1"))
                .await
                .unwrap();
            assert!(!applied.applied);
            assert_eq!(subs.invoices(&tenant).await.unwrap().len(), 1);
            assert_eq!(subs.payments(invoice.id).await.unwrap().len(), 1);
            // Another reference on a paid invoice is refused.
            assert!(
                subs.pay_invoice(invoice.id, PaymentDetails::new("pay_2"))
                    .await
                    .is_err()
            );

            let trail = common::trail(&subs, &tenant).await;
            for event in [
                "subscription.created",
                "trial.started",
                "invoice.created",
                "invoice.paid",
                "trial.converted",
            ] {
                assert!(
                    trail.iter().any(|e| e == event),
                    "{event} missing from {trail:?}"
                );
            }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unpaid_start_waits_in_grace_for_its_invoice() {
    common::run(
        "life_unpaid",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let subscribed = subs
                .subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new()
                        .trial(TrialChoice::Skip)
                        .currency("USD"),
                )
                .await
                .unwrap();
            // R22: in grace now, with an open invoice for the first period, in the chosen currency.
            assert_eq!(subscribed.subscription.status(), Status::PastDue);
            let invoice = subscribed.invoice.unwrap();
            assert_eq!(invoice.status, InvoiceStatus::Open);
            assert_eq!((invoice.total, invoice.currency.as_str()), (50, "USD"));
            assert!(invoice.number.starts_with("SUB-"));

            let paid = subs
                .pay_invoice(invoice.id, PaymentDetails::new("cash_1").method("cash"))
                .await
                .unwrap();
            assert!(paid.applied);
            let view = subs
                .subscription(subscribed.subscription.id())
                .await
                .unwrap();
            assert_eq!(view.status(), Status::Active);
            assert!(view.subscription.ever_paid);
            // A void invoice can't be paid.
            let second = subs.renew(view.id(), 1, false).await.unwrap();
            subs.void_invoice(second.invoice.id).await.unwrap();
            assert!(
                subs.pay_invoice(second.invoice.id, PaymentDetails::new("late"))
                    .await
                    .is_err()
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn renewals_continue_from_the_period_end_and_are_idempotent() {
    common::run(
        "life_renew",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let paid = subs
                .subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p0")),
                )
                .await
                .unwrap();
            let id = paid.subscription.id();
            let first_end = paid.subscription.subscription.period_end.unwrap();

            // Early renewal for three periods continues from the current end (R25).
            app.travel(10.days());
            let preview = subs.preview_renewal(id, 3).await.unwrap();
            assert_eq!(preview.total, 1500);
            assert_eq!(preview.id, 0, "a preview writes nothing");
            let renewal = subs.renew(id, 3, false).await.unwrap();
            // I7: renewing the same period again returns the same invoice.
            let repeat = subs.renew(id, 3, false).await.unwrap();
            assert_eq!(repeat.invoice.id, renewal.invoice.id);
            subs.pay_invoice(renewal.invoice.id, PaymentDetails::new("p1"))
                .await
                .unwrap();
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.subscription.period_start, first_end);
            assert!(view.subscription.period_end.unwrap() > first_end);
            let months = (view.subscription.period_end.unwrap().as_second()
                - first_end.as_second())
                / 86_400;
            assert!(
                (89..=92).contains(&months),
                "three months, got {months} days"
            );

            // Too many periods is refused.
            assert!(subs.renew(id, 37, false).await.is_err());
            assert!(subs.renew(id, 0, false).await.is_err());
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_changes_prorate_or_wait_for_the_period_end() {
    common::run(
        "life_change",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let paid = subs
                .subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p0")),
                )
                .await
                .unwrap();
            let id = paid.subscription.id();
            app.travel(10.days());

            // R26: an immediate upgrade credits the unused part of basic and charges pro's.
            let change = subs
                .change_plan(id, "pro", ChangeOptions::now())
                .await
                .unwrap();
            assert_eq!(change.subscription.plan.key, "pro");
            assert!(
                change.credit > 0 && change.credit < 500,
                "credit {}",
                change.credit
            );
            assert!(change.charge > change.credit);
            let invoice = change.invoice.unwrap();
            assert_eq!(invoice.reason, "proration");
            assert_eq!(invoice.total, change.charge - change.credit);
            assert!(subs.can(&tenant, "reports").await);

            // A downgrade at the period end is scheduled, and the renewal bills the new plan.
            let scheduled = subs
                .change_plan(id, "basic", ChangeOptions::at_period_end())
                .await
                .unwrap();
            assert_eq!(scheduled.subscription.plan.key, "pro");
            assert!(
                scheduled
                    .subscription
                    .subscription
                    .scheduled_plan_id
                    .is_some()
            );
            let renewal = subs.preview_renewal(id, 1).await.unwrap();
            assert_eq!(renewal.total, 500);
            subs.pay_invoice(invoice.id, PaymentDetails::new("p1"))
                .await
                .unwrap();
            let renewal = subs.renew(id, 1, false).await.unwrap();
            subs.pay_invoice(renewal.invoice.id, PaymentDetails::new("p2"))
                .await
                .unwrap();
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.plan.key, "basic");
            assert!(view.subscription.scheduled_plan_id.is_none());

            let trail = common::trail(&subs, &tenant).await;
            assert!(trail.iter().any(|e| e == "plan.changed"), "{trail:?}");
            assert!(
                trail.iter().any(|e| e == "plan.change_scheduled"),
                "{trail:?}"
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_resume_pause_suspend_and_extend() {
    common::run(
        "life_actions",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let paid = subs
                .subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p0")),
                )
                .await
                .unwrap();
            let id = paid.subscription.id();
            let end = paid.subscription.subscription.period_end.unwrap();

            // Cancel at the period end: still entitled until then; resume undoes it.
            let canceled = subs.cancel(id, false, Some("too expensive")).await.unwrap();
            assert_eq!(canceled.status(), Status::Canceled);
            assert!(subs.can(&tenant, "students").await);
            assert_eq!(subs.resume(id).await.unwrap().status(), Status::Active);

            // Pause: not entitled; unpausing pushes the period end by the paused time.
            subs.pause(id, None).await.unwrap();
            assert!(!subs.can(&tenant, "students").await);
            app.travel(4.days());
            let unpaused = subs.unpause(id).await.unwrap();
            assert_eq!(unpaused.status(), Status::Active);
            let shifted = unpaused.subscription.period_end.unwrap();
            assert_eq!(shifted.as_second() - end.as_second(), 4 * 86_400);

            // An operator suspension holds until lifted.
            subs.suspend(id, Some("abuse")).await.unwrap();
            assert!(!subs.can(&tenant, "students").await);
            assert!(subs.suspend(id, None).await.is_err());
            assert_eq!(subs.unsuspend(id).await.unwrap().status(), Status::Active);

            // A manual extension adds days.
            let extended = subs.extend(id, 10, Some("goodwill")).await.unwrap();
            assert_eq!(
                extended.subscription.period_end.unwrap().as_second() - shifted.as_second(),
                10 * 86_400
            );

            // Cancel now ends it at once and frees the slot.
            let ended = subs.cancel(id, true, None).await.unwrap();
            assert_eq!(ended.status(), Status::Expired);
            assert!(
                subs.subscription_in(&tenant, "default")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(subs.resume(id).await.is_err());

            // Extending an ended subscription revives it.
            let revived = subs.extend(id, 5, None).await.unwrap();
            assert_eq!(revived.status(), Status::Active);

            let trail = common::trail(&subs, &tenant).await;
            for event in [
                "subscription.canceled",
                "subscription.resumed",
                "subscription.paused",
                "subscription.unpaused",
                "subscription.suspended",
                "subscription.extended",
            ] {
                assert!(
                    trail.iter().any(|e| e == event),
                    "{event} missing from {trail:?}"
                );
            }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_current_subscription_per_slot() {
    common::run(
        "life_slots",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let first = subs
                .subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            // I2: a second subscription in the same slot is refused…
            let error = subs
                .subscribe(&tenant, "pro", SubscribeOptions::new().comped())
                .await
                .unwrap_err();
            assert_eq!(code(&error), Some("already_subscribed"));
            // …another slot is fine (a student holds one per course).
            let course = subs
                .subscribe(
                    &tenant,
                    "pro",
                    SubscribeOptions::new().comped().slot("course:7"),
                )
                .await
                .unwrap();
            assert_ne!(course.subscription.id(), first.subscription.id());
            assert_eq!(subs.subscriptions_of(&tenant).await.unwrap().len(), 2);
            assert_eq!(
                subs.subscription_in(&tenant, "course:7")
                    .await
                    .unwrap()
                    .unwrap()
                    .plan
                    .key,
                "pro"
            );
            // Features from both subscriptions apply, and their limits add up.
            assert!(subs.can(&tenant, "reports").await);
            assert_eq!(
                subs.remaining(&tenant, "students").await.unwrap(),
                Some(110)
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fallback_plan_keeps_every_subscriber_on_a_plan() {
    let mut config = common::config();
    config.fallback_plans.insert("tenant".into(), "free".into());
    common::run(
        "life_fallback",
        config,
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            subs.create_plan(Plan::new("free").for_types(["tenant"]).all_audiences())
                .await
                .unwrap();
            subs.set_plan_feature("free", "students", PlanFeature::limit(3))
                .await
                .unwrap();

            // R29: without any subscription the fallback plan's features apply…
            let tenant = common::tenant(1);
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(3));
            // …and `ensure_subscription` materializes it (idempotently).
            let ensured = subs.ensure_subscription(&tenant).await.unwrap().unwrap();
            assert_eq!(ensured.plan.key, "free");
            assert_eq!(ensured.status(), Status::Active);
            let again = subs.ensure_subscription(&tenant).await.unwrap().unwrap();
            assert_eq!(again.id(), ensured.id());
            // Other subscriber types have no fallback.
            assert!(
                subs.ensure_subscription(&Subscriber::new("user", 1))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                subs.remaining(&Subscriber::new("user", 1), "students")
                    .await
                    .unwrap(),
                Some(0)
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unpaid_trial_can_expire_without_grace() {
    use subscriptions::model::{IntervalUnit, Price, TrialEndBehavior};

    common::run(
        "life_trial_expire",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            subs.create_plan(
                Plan::new("strict")
                    .for_types(["tenant"])
                    .all_audiences()
                    .trial_days(3)
                    .trial_end(TrialEndBehavior::Expire),
            )
            .await
            .unwrap();
            subs.add_price(
                "strict",
                Price::recurring(100, "EGP", IntervalUnit::Month, 1),
            )
            .await
            .unwrap();
            subs.set_plan_feature("strict", "students", PlanFeature::limit(4))
                .await
                .unwrap();
            let tenant = common::tenant(1);
            let id = subs
                .subscribe(&tenant, "strict", SubscribeOptions::new())
                .await
                .unwrap()
                .subscription
                .id();
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(4));

            // R21: the trial ends unpaid and the subscription ends with it, no grace.
            app.travel(4.days());
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.status(), Status::Expired);
            assert!(!view.state.in_grace);
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(0));
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("renew"), 0, "an expired trial isn't invoiced");
            let trail = common::trail(&subs, &tenant).await;
            assert!(trail.iter().any(|e| e == "trial.expired"), "{trail:?}");
            // The slot is free again; the trial is used.
            let again = subs
                .subscribe(&tenant, "strict", SubscribeOptions::new())
                .await
                .unwrap();
            assert_eq!(again.subscription.status(), Status::PastDue);
        },
    )
    .await;
}
