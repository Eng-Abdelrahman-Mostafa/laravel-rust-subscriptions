//! The scheduled job (R28, R27, R43; invariants I7, I8, I16).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use laravel::time::ToSpan;
use subscriptions::ChargeOutcome;
use subscriptions::model::{IntervalUnit, Invoice, InvoiceStatus, Plan, Price, Status};
use subscriptions::subscribing::{ChangeOptions, PaymentDetails, SubscribeOptions};

#[tokio::test(flavor = "multi_thread")]
async fn reminders_transitions_and_renewal_invoices_happen_once() {
    common::run(
        "proc_once",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let id = subs
                .subscribe(&tenant, "basic", SubscribeOptions::new())
                .await
                .unwrap()
                .subscription
                .id();

            // Nothing to do on day 0.
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.examined, 1);
            assert!(report.actions.is_empty(), "{:?}", report.actions);

            // Three days before the trial ends: the first trial reminder, exactly once (I16).
            app.travel(4.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("trial_reminder"), 1);
            assert_eq!(
                subs.process(false).await.unwrap().count("trial_reminder"),
                0
            );
            app.travel(2.days());
            assert_eq!(
                subs.process(false).await.unwrap().count("trial_reminder"),
                1
            );

            // The trial ends unpaid: grace, one renewal invoice, the first dunning reminder.
            app.travel(2.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("renew"), 1, "{:?}", report.actions);
            assert_eq!(report.count("status"), 1);
            assert_eq!(report.count("dunning_reminder"), 1);
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.subscription.status, Status::PastDue);
            let second = subs.process(false).await.unwrap();
            assert!(
                second.actions.is_empty(),
                "a second run does nothing: {:?}",
                second.actions
            );
            let invoices = subs.invoices(&tenant).await.unwrap();
            assert_eq!(invoices.len(), 1);
            assert_eq!(invoices[0].status, InvoiceStatus::Open);

            // Later dunning stage, then suspension, then expiry.
            app.travel(3.days());
            assert_eq!(
                subs.process(false).await.unwrap().count("dunning_reminder"),
                1
            );
            app.travel(3.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("status"), 1);
            assert_eq!(
                subs.subscription(id).await.unwrap().subscription.status,
                Status::Suspended
            );
            app.travel(31.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("expire"), 1);
            let view = subs.subscription(id).await.unwrap();
            assert!(view.subscription.ended_at.is_some());
            assert_eq!(
                subs.process(false).await.unwrap().examined,
                0,
                "ended subscriptions leave the job"
            );

            let trail = common::trail(&subs, &tenant).await;
            for event in [
                "trial.ending",
                "trial.expired",
                "subscription.grace_started",
                "subscription.dunning_reminder",
                "subscription.suspended",
                "subscription.expired",
                "invoice.created",
            ] {
                assert!(
                    trail.iter().any(|e| e == event),
                    "{event} missing from {trail:?}"
                );
            }
            assert_eq!(trail.iter().filter(|e| *e == "trial.ending").count(), 2);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_changes_nothing() {
    common::run(
        "proc_dry",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new())
                .await
                .unwrap();
            app.travel(9.days());
            let dry = subs.process(true).await.unwrap();
            assert!(dry.dry_run);
            assert!(
                dry.count("renew") == 1 && dry.count("status") == 1,
                "{:?}",
                dry.actions
            );
            assert!(subs.invoices(&tenant).await.unwrap().is_empty());
            let before = common::trail(&subs, &tenant).await;
            // The real run then does what the dry run announced.
            let real = subs.process(false).await.unwrap();
            assert_eq!(real.count("renew"), 1);
            assert!(common::trail(&subs, &tenant).await.len() > before.len());
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_renews_automatically() {
    let charges = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&charges);
    common::run(
        "proc_gateway",
        common::config(),
        move |b| {
            let counter = Arc::clone(&counter);
            b.gateway(move |invoice: Invoice| {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(ChargeOutcome::Paid {
                        reference: format!("gw_{}", invoice.id),
                        method: Some("card".into()),
                    })
                }
            })
        },
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let paid = subs
                .subscribe(
                    &tenant,
                    "pro",
                    SubscribeOptions::new().paid(PaymentDetails::new("first")),
                )
                .await
                .unwrap();
            let id = paid.subscription.id();
            let end = paid.subscription.subscription.period_end.unwrap();

            // Reminders before the end: 7, 3 and 1 days.
            app.travel(25.days());
            assert_eq!(
                subs.process(false).await.unwrap().count("renewal_reminder"),
                1
            );

            app.travel(7.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("renew"), 1, "{:?}", report);
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.status(), Status::Active);
            assert_eq!(view.subscription.period_start, end);
            assert!(subs.process(false).await.unwrap().count("renew") == 0);
            let trail = common::trail(&subs, &tenant).await;
            assert!(
                trail.iter().any(|e| e == "subscription.renewed"),
                "{trail:?}"
            );
        },
    )
    .await;
    // Once per backend.
    assert!(charges.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_charge_is_recorded_and_the_invoice_stays_open() {
    common::run(
        "proc_failed",
        common::config(),
        |b| {
            b.gateway(|_invoice: Invoice| async {
                Ok(ChargeOutcome::Failed {
                    message: "card declined".into(),
                })
            })
        },
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let id = subs
                .subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p0")),
                )
                .await
                .unwrap()
                .subscription
                .id();
            app.travel(32.days());
            subs.process(false).await.unwrap();
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.status(), Status::PastDue);
            let invoices = subs.invoices(&tenant).await.unwrap();
            assert!(
                invoices
                    .iter()
                    .any(|i| i.status == InvoiceStatus::Open && i.reason == "renewal")
            );
            let trail = common::trail(&subs, &tenant).await;
            assert!(trail.iter().any(|e| e == "renewal.failed"), "{trail:?}");
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn comped_renewals_pauses_and_free_scheduled_changes() {
    common::run(
        "proc_comped",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            subs.create_plan(Plan::new("free").for_types(["tenant"]).all_audiences())
                .await
                .unwrap();
            subs.add_price("free", Price::recurring(0, "EGP", IntervalUnit::Month, 1))
                .await
                .unwrap();

            // A comped monthly subscription renews itself for free.
            let comped = common::tenant(1);
            let id = subs
                .subscribe(&comped, "pro", SubscribeOptions::new().comped())
                .await
                .unwrap()
                .subscription
                .id();
            // A paused one resumes on its date.
            let paused = common::tenant(2);
            let paused_id = subs
                .subscribe(
                    &paused,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p0")),
                )
                .await
                .unwrap()
                .subscription
                .id();
            let resumes = common::now().checked_add(72.hours()).unwrap();
            subs.pause(paused_id, Some(resumes)).await.unwrap();
            // A downgrade to a free plan at the period end applies without an invoice.
            let downgrading = common::tenant(3);
            let down_id = subs
                .subscribe(
                    &downgrading,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p1")),
                )
                .await
                .unwrap()
                .subscription
                .id();
            subs.change_plan(down_id, "free", ChangeOptions::at_period_end())
                .await
                .unwrap();

            app.travel(4.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("resume"), 1);
            assert_eq!(
                subs.subscription(paused_id).await.unwrap().status(),
                Status::Active
            );

            app.travel(30.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("renew_comped"), 1, "{:?}", report.actions);
            assert_eq!(
                report.count("apply_scheduled_change"),
                1,
                "{:?}",
                report.actions
            );
            let view = subs.subscription(id).await.unwrap();
            assert_eq!(view.status(), Status::Active);
            assert!(view.state.period_end.unwrap() > common::now());
            let down = subs.subscription(down_id).await.unwrap();
            assert_eq!(down.plan.key, "free");
            assert_eq!(down.status(), Status::Active);
            assert!(subs.invoices(&comped).await.unwrap().is_empty());
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_renew_can_be_turned_off() {
    let mut config = common::config();
    config.auto_renew = false;
    common::run(
        "proc_no_auto",
        config,
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(
                &tenant,
                "basic",
                SubscribeOptions::new().paid(PaymentDetails::new("p0")),
            )
            .await
            .unwrap();
            app.travel(32.days());
            let report = subs.process(false).await.unwrap();
            assert_eq!(report.count("renew"), 0);
            assert_eq!(report.count("status"), 1);
            assert!(
                subs.invoices(&tenant)
                    .await
                    .unwrap()
                    .iter()
                    .all(|i| i.reason != "renewal")
            );
        },
    )
    .await;
}
