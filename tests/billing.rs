//! Invoices, add-ons, quantities, discounts, the gateway and the ledger (R8, R41–R45, R49).

mod common;

use laravel::time::ToSpan;
use subscriptions::ChargeOutcome;
use subscriptions::model::{Invoice, InvoiceStatus, LineKind, Status};
use subscriptions::subscribing::{PaymentDetails, SubscribeOptions};

#[tokio::test(flavor = "multi_thread")]
async fn renewal_invoices_list_every_line_and_sum_exactly() {
    common::run(
        "bill_lines",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            let paid = subs
                .subscribe(
                    &tenant,
                    "pro",
                    SubscribeOptions::new()
                        .quantity(2)
                        .paid(PaymentDetails::new("p0")),
                )
                .await
                .unwrap();
            let id = paid.subscription.id();
            // The first invoice is per seat.
            assert_eq!(paid.invoice.as_ref().unwrap().total, 2000);

            // R8: add-ons raise limits and are billed with the plan.
            let with_seats = subs.add_addon(id, "seats", 3).await.unwrap();
            assert_eq!(with_seats.addons.len(), 1);
            assert_eq!(
                subs.remaining(&tenant, "students").await.unwrap(),
                Some(100 + 60)
            );
            assert!(
                subs.add_addon(id, "pro", 1).await.is_err(),
                "a plan isn't an add-on"
            );

            // Usage over the included credits (allow_and_bill) and metered storage.
            subs.consume(&tenant, "ai_credits", 55, None).await.unwrap();
            subs.consume(&tenant, "storage", 7, None).await.unwrap();

            // R43: the preview is the same computation, written nowhere.
            let preview = subs.preview_renewal(id, 2).await.unwrap();
            assert_eq!(preview.status, InvoiceStatus::Draft);
            assert!(
                subs.invoices(&tenant)
                    .await
                    .unwrap()
                    .iter()
                    .all(|i| i.reason != "renewal")
            );
            let kinds: Vec<LineKind> = preview.lines.iter().map(|l| l.kind).collect();
            assert!(kinds.contains(&LineKind::Plan) && kinds.contains(&LineKind::Addon));
            let plan_line = preview
                .lines
                .iter()
                .find(|l| l.kind == LineKind::Plan)
                .unwrap();
            assert_eq!(
                (plan_line.quantity, plan_line.amount),
                (4, 4000),
                "2 seats × 2 periods"
            );
            let addon_line = preview
                .lines
                .iter()
                .find(|l| l.kind == LineKind::Addon)
                .unwrap();
            assert_eq!(addon_line.amount, 3 * 100 * 2);
            let overage = preview
                .lines
                .iter()
                .find(|l| l.reference.as_deref() == Some("ai_credits"))
                .unwrap();
            assert_eq!((overage.kind, overage.amount), (LineKind::Overage, 5 * 2));
            let metered = preview
                .lines
                .iter()
                .find(|l| l.reference.as_deref() == Some("storage"))
                .unwrap();
            assert_eq!((metered.kind, metered.amount), (LineKind::Metered, 7));
            // The lines sum exactly to the total.
            let sum: i64 = preview.lines.iter().map(|l| l.amount).sum();
            assert_eq!(sum, preview.total);
            assert_eq!(preview.subtotal - preview.discount, preview.total);

            // A standing discount adds a negative line.
            subs.set_discount(id, Some(10), Some("Partner"))
                .await
                .unwrap();
            let discounted = subs.preview_renewal(id, 2).await.unwrap();
            let line = discounted
                .lines
                .iter()
                .find(|l| l.kind == LineKind::Discount)
                .unwrap();
            assert_eq!(line.description, "Partner");
            assert_eq!(discounted.discount, (preview.total + 5) / 10);
            assert_eq!(discounted.total, preview.total - discounted.discount);
            assert!(subs.set_discount(id, Some(101), None).await.is_err());

            // The written invoice matches the preview.
            let renewal = subs.renew(id, 2, false).await.unwrap();
            assert_eq!(renewal.invoice.total, discounted.total);
            assert_eq!(renewal.invoice.status, InvoiceStatus::Open);
            assert!(renewal.invoice.number.starts_with("SUB-"));
            subs.set_discount(id, None, None).await.unwrap();
            assert_eq!(
                subs.invoice(renewal.invoice.id).await.unwrap().total,
                discounted.total,
                "written invoices keep their totals"
            );
            assert_eq!(
                subs.preview_renewal(id, 2).await.unwrap().total,
                preview.total
            );

            // Removing the add-on and lowering the quantity change the next invoice.
            subs.remove_addon(id, "seats").await.unwrap();
            subs.set_quantity(id, 1).await.unwrap();
            assert!(subs.set_quantity(id, 0).await.is_err());
            let smaller = subs.preview_renewal(id, 1).await.unwrap();
            assert!(smaller.lines.iter().all(|l| l.kind != LineKind::Addon));
            assert_eq!(
                smaller
                    .lines
                    .iter()
                    .find(|l| l.kind == LineKind::Plan)
                    .unwrap()
                    .amount,
                1000
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_charges_pending_and_failed() {
    common::run(
        "bill_gateway",
        common::config(),
        |b| {
            b.gateway(|invoice: Invoice| async move {
                Ok(match invoice.total {
                    500 => ChargeOutcome::Pending {
                        url: Some(format!("https://pay.test/{}", invoice.number)),
                    },
                    50 => ChargeOutcome::Failed {
                        message: "declined".into(),
                    },
                    _ => ChargeOutcome::Paid {
                        reference: format!("gw-{}", invoice.id),
                        method: Some("card".into()),
                    },
                })
            })
        },
        async |_app, subs| {
            common::seed(&subs).await;

            // Paid at once.
            let paid = subs
                .subscribe(
                    &common::tenant(1),
                    "pro",
                    SubscribeOptions::new()
                        .trial(subscriptions::subscribing::TrialChoice::Skip)
                        .charge(),
                )
                .await
                .unwrap();
            assert!(matches!(paid.charge, Some(ChargeOutcome::Paid { .. })));
            assert_eq!(paid.subscription.status(), Status::Active);
            let invoice = paid.invoice.unwrap();
            assert_eq!(invoice.status, InvoiceStatus::Paid);
            let payments = subs.payments(invoice.id).await.unwrap();
            assert_eq!(payments.len(), 1);
            assert_eq!(
                (payments[0].amount, payments[0].method.as_deref()),
                (1000, Some("card"))
            );

            // Pending: the invoice stays open with the payment link; a webhook pays it later.
            let pending = subs
                .subscribe(
                    &common::tenant(2),
                    "basic",
                    SubscribeOptions::new()
                        .trial(subscriptions::subscribing::TrialChoice::Skip)
                        .charge(),
                )
                .await
                .unwrap();
            assert!(matches!(
                pending.charge,
                Some(ChargeOutcome::Pending { .. })
            ));
            let invoice = pending.invoice.unwrap();
            assert_eq!(invoice.status, InvoiceStatus::Open);
            let stored = subs.invoice(invoice.id).await.unwrap();
            assert!(
                stored
                    .payment_url
                    .unwrap()
                    .starts_with("https://pay.test/SUB-")
            );
            assert_eq!(pending.subscription.status(), Status::PastDue);
            // R44: the webhook is idempotent on its reference.
            for _ in 0..3 {
                subs.pay_invoice(
                    invoice.id,
                    PaymentDetails::new("webhook-1").method("wallet"),
                )
                .await
                .unwrap();
            }
            assert_eq!(subs.payments(invoice.id).await.unwrap().len(), 1);
            assert_eq!(
                subs.subscription(pending.subscription.id())
                    .await
                    .unwrap()
                    .status(),
                Status::Active
            );

            // Failed: the invoice stays open and the subscription waits in grace.
            let failed = subs
                .subscribe(
                    &common::tenant(3),
                    "basic",
                    SubscribeOptions::new()
                        .trial(subscriptions::subscribing::TrialChoice::Skip)
                        .currency("USD")
                        .charge(),
                )
                .await
                .unwrap();
            assert!(matches!(failed.charge, Some(ChargeOutcome::Failed { .. })));
            assert_eq!(failed.invoice.unwrap().status, InvoiceStatus::Open);
            assert_eq!(failed.subscription.status(), Status::PastDue);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_ledger_separates_comped_from_paid() {
    common::run(
        "bill_ledger",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            // R45: a comped subscription has no invoice and never counts as paid.
            let comped = subs
                .subscribe(&common::tenant(1), "pro", SubscribeOptions::new().comped())
                .await
                .unwrap();
            assert!(comped.invoice.is_none());
            assert!(comped.subscription.subscription.comped);
            assert!(!comped.subscription.subscription.ever_paid);

            let tenant = common::tenant(2);
            let paid = subs
                .subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p0").amount(500)),
                )
                .await
                .unwrap();
            assert!(paid.subscription.subscription.ever_paid);
            let id = paid.subscription.id();
            // Each renewal is its own invoice; payments are rows, never an overwritten amount.
            app.travel(20.days());
            let first = subs.renew(id, 1, false).await.unwrap();
            subs.pay_invoice(first.invoice.id, PaymentDetails::new("p1"))
                .await
                .unwrap();
            let second = subs.renew(id, 1, false).await.unwrap();
            assert_ne!(second.invoice.id, first.invoice.id);
            subs.pay_invoice(second.invoice.id, PaymentDetails::new("p2"))
                .await
                .unwrap();
            let invoices = subs.invoices(&tenant).await.unwrap();
            assert_eq!(invoices.len(), 3);
            assert!(invoices.iter().all(|i| i.status == InvoiceStatus::Paid));
            let numbers: std::collections::BTreeSet<_> =
                invoices.iter().map(|i| i.number.clone()).collect();
            assert_eq!(numbers.len(), 3, "invoice numbers are unique");
            // Voiding a paid invoice is refused; voiding an open one works once.
            assert!(subs.void_invoice(first.invoice.id).await.is_err());
            let third = subs.renew(id, 1, false).await.unwrap();
            assert_eq!(
                subs.void_invoice(third.invoice.id).await.unwrap().status,
                InvoiceStatus::Void
            );
            assert!(subs.void_invoice(third.invoice.id).await.is_err());
            // A partial payment doesn't pay the invoice.
            let fourth = subs.renew(id, 1, false).await.unwrap();
            assert_ne!(
                fourth.invoice.id, third.invoice.id,
                "a void invoice doesn't block the period"
            );
            assert!(
                subs.pay_invoice(fourth.invoice.id, PaymentDetails::new("half").amount(250))
                    .await
                    .is_err()
            );
            assert_eq!(
                subs.invoice(fourth.invoice.id).await.unwrap().status,
                InvoiceStatus::Open
            );
            let trail = common::trail(&subs, &tenant).await;
            assert!(trail.iter().filter(|e| *e == "invoice.paid").count() >= 3);
        },
    )
    .await;
}
