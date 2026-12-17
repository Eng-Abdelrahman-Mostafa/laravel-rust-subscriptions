//! Events reach the application's listeners once, after the write (R27, I8), on a named
//! connection realm (R2).

mod common;

use std::sync::Mutex;

use laravel::event::Event;
use subscriptions::Subscriptions;
use subscriptions::config::Realm;
use subscriptions::events::{EventKind, SubscriptionEvent};
use subscriptions::model::Status;
use subscriptions::subscribing::{ChangeOptions, PaymentDetails, SubscribeOptions};

static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn take() -> Vec<String> {
    std::mem::take(&mut *SEEN.lock().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn listeners_receive_each_event_once() {
    use futures::FutureExt as _;

    for backend in common::backends() {
        let connection_name = match backend {
            common::Backend::Sqlite => "sqlite",
            common::Backend::Postgres => "pgsql",
        };
        let mut config = common::config();
        config.realm = Realm::Named(connection_name.to_owned());
        let (app, database) = common::app_with(backend, "events", config.clone(), |builder| {
            builder.with_events(|events, _| {
                events.listen(async |event: Event<SubscriptionEvent>| {
                    let line = format!(
                        "{} {:?}->{:?} {}",
                        event.name, event.from, event.to, event.subscriber
                    );
                    SEEN.lock().unwrap().push(line);
                    assert_eq!(event.name, event.kind.as_str());
                });
            })
        });
        app.freeze_second();
        let outcome = std::panic::AssertUnwindSafe(app.scope(async || {
            let connection = laravel::db::connection(connection_name).unwrap();
            subscriptions::migrations::run(connection.clone())
                .await
                .unwrap();
            let subs = Subscriptions::builder(config.clone()).build();
            common::seed(&subs).await;
            take();

            let tenant = common::tenant(1);
            let trial = subs
                .subscribe(&tenant, "basic", SubscribeOptions::new())
                .await
                .unwrap();
            let seen = take();
            assert_eq!(
                seen,
                vec![
                    "subscription.created None->Some(Trialing) tenant:1".to_owned(),
                    "trial.started None->Some(Trialing) tenant:1".to_owned(),
                ],
                "{seen:?}"
            );

            // A refused write dispatches nothing.
            assert!(
                subs.subscribe(&tenant, "pro", SubscribeOptions::new())
                    .await
                    .is_err()
            );
            assert!(take().is_empty());

            // Paying: the invoice, its payment and the conversion, once each, even when the
            // webhook repeats.
            for _ in 0..2 {
                subs.subscribe(
                    &tenant,
                    "basic",
                    SubscribeOptions::new().paid(PaymentDetails::new("p1")),
                )
                .await
                .unwrap();
            }
            let seen = take();
            for name in ["invoice.created", "invoice.paid", "trial.converted"] {
                assert_eq!(
                    seen.iter().filter(|line| line.starts_with(name)).count(),
                    1,
                    "{name}: {seen:?}"
                );
            }
            assert!(
                seen.iter()
                    .any(|line| line.contains("Some(Trialing)->Some(Active)")),
                "{seen:?}"
            );

            subs.change_plan(
                trial.subscription.id(),
                "pro",
                ChangeOptions::now().without_proration(),
            )
            .await
            .unwrap();
            assert!(
                take()
                    .iter()
                    .any(|line| line.starts_with(EventKind::PlanChanged.as_str()))
            );
            subs.cancel(trial.subscription.id(), true, None)
                .await
                .unwrap();
            let seen = take();
            assert!(
                seen.iter()
                    .any(|line| line.starts_with("subscription.canceled")),
                "{seen:?}"
            );
            assert_eq!(
                subs.subscription(trial.subscription.id())
                    .await
                    .unwrap()
                    .status(),
                Status::Expired
            );
            // Every dispatched event is in the audit trail too.
            assert!(common::trail(&subs, &tenant).await.len() >= 6);
            connection.close().await;
        }))
        .catch_unwind()
        .await;
        common::drop_database(backend, &database);
        if let Err(panic) = outcome {
            eprintln!("the test failed on {backend:?}");
            std::panic::resume_unwind(panic);
        }
    }
}
