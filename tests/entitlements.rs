//! Entitlement checks, atomic consumption, overrides, feature trials, display policy, upsell and
//! the snapshot (R10–R17, R20, R30–R35, R50; invariants I3, I5, I6, I9, I14, I15).

mod common;

use laravel::time::ToSpan;
use subscriptions::entitlement::{Reason, Source};
use subscriptions::entitlements::OverrideGrant;
use subscriptions::model::{Display, Feature, FeatureKind, PlanFeature, ResetPeriod};
use subscriptions::period::Window;
use subscriptions::subscribing::{PaymentDetails, SubscribeOptions};
use subscriptions::{Subscriber, SubscriptionError};

fn code(error: &laravel::Error) -> Option<&'static str> {
    subscriptions::error::as_subscription_error(error).map(SubscriptionError::code)
}

#[tokio::test(flavor = "multi_thread")]
async fn decisions_explain_themselves_and_fail_closed() {
    common::run(
        "ent_decisions",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);

            // I3: unknown features and missing subscriptions deny.
            let unknown = subs.check(&tenant, "nope").await.unwrap();
            assert!(!unknown.allowed);
            assert_eq!(unknown.reason, Some(Reason::UnknownFeature));
            let none = subs.check(&tenant, "students").await.unwrap();
            assert_eq!(none.reason, Some(Reason::NoSubscription));
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(0));
            assert!(subs.usage(&tenant, "nope").await.is_err());

            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            let reports = subs.check(&tenant, "reports").await.unwrap();
            // R32: why, what to show, and which plan unlocks it.
            assert!(!reports.allowed);
            assert_eq!(reports.reason, Some(Reason::NotInPlan));
            assert_eq!(reports.display, Display::LockedTeaser);
            assert!(reports.visible);
            assert_eq!(
                reports.upsell.as_ref().map(|u| u.family.as_str()),
                Some("pro")
            );
            assert_eq!(reports.upsell.as_ref().and_then(|u| u.amount), Some(1000));

            // Without a configured upsell, the cheapest plan that includes the feature is suggested.
            let storage = subs.check(&tenant, "storage").await.unwrap();
            assert_eq!(
                storage.upsell.as_ref().map(|u| u.family.as_str()),
                Some("pro")
            );
            // A hidden feature stays hidden (and is still denied).
            let beta = subs.check(&tenant, "beta").await.unwrap();
            assert!(!beta.allowed && !beta.visible);
            assert_eq!(beta.display, Display::Hidden);

            let students = subs.check(&tenant, "students").await.unwrap();
            assert!(students.allowed);
            assert_eq!(students.source, Some(Source::Plan));
            assert_eq!(
                (students.limit, students.used, students.remaining),
                (Some(10), Some(0), Some(10))
            );
            // The always-available feature (I5).
            assert!(subs.check(&tenant, "support").await.unwrap().allowed);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn display_policy_never_grants_access() {
    common::run(
        "ent_display",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            // The plan can show a feature it doesn't include as disabled…
            subs.set_plan_feature(
                "basic",
                "beta",
                PlanFeature::disabled().display(Display::VisibleDisabled),
            )
            .await
            .unwrap();
            let beta = subs.check(&tenant, "beta").await.unwrap();
            assert_eq!(beta.display, Display::VisibleDisabled);
            // …and I14: shown is not granted.
            assert!(!beta.allowed);
            assert!(!subs.can(&tenant, "beta").await);
            assert!(subs.consume(&tenant, "ai_credits", 6, None).await.is_err());
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn consumption_is_atomic_idempotent_and_releasable() {
    common::run(
        "ent_consume",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();

            // A retried request with the same key counts once.
            subs.consume(&tenant, "ai_credits", 2, Some("req-1"))
                .await
                .unwrap();
            subs.consume(&tenant, "ai_credits", 2, Some("req-1"))
                .await
                .unwrap();
            assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 2);

            // Over the limit: a structured error, and nothing is counted.
            let error = subs
                .consume(&tenant, "ai_credits", 4, None)
                .await
                .unwrap_err();
            assert_eq!(code(&error), Some("quota_exceeded"));
            match subscriptions::error::as_subscription_error(&error) {
                Some(SubscriptionError::QuotaExceeded {
                    limit,
                    used,
                    requested,
                    ..
                }) => {
                    assert_eq!((*limit, *used, *requested), (5, 2, 4));
                }
                other => panic!("unexpected {other:?}"),
            }
            let denied = subs
                .try_consume(&tenant, "ai_credits", 4, None)
                .await
                .unwrap();
            assert!(!denied.allowed);
            assert_eq!(denied.reason, Some(Reason::QuotaExceeded));
            assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 2);

            // Release gives units back, never below zero.
            subs.release(&tenant, "ai_credits", 1).await.unwrap();
            assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 1);
            subs.release(&tenant, "ai_credits", 10).await.unwrap();
            assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 0);

            // A `limit` feature is set by the application; a boolean one isn't consumed.
            subs.set_usage(&tenant, "students", 9).await.unwrap();
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(1));
            assert!(subs.set_usage(&tenant, "students", -1).await.is_err());
            assert!(subs.consume(&tenant, "ai_credits", 0, None).await.is_err());

            // R13: monthly usage resets with the calendar month.
            subs.consume(&tenant, "ai_credits", 5, None).await.unwrap();
            assert_eq!(
                subs.remaining(&tenant, "ai_credits").await.unwrap(),
                Some(0)
            );
            let resets_at = subs
                .check(&tenant, "ai_credits")
                .await
                .unwrap()
                .resets_at
                .unwrap();
            assert!(resets_at > common::now());
            app.travel_to(resets_at);
            assert_eq!(
                subs.remaining(&tenant, "ai_credits").await.unwrap(),
                Some(5)
            );
            subs.consume(&tenant, "ai_credits", 1, None).await.unwrap();
            let history = subs.usage_history(&tenant).await.unwrap();
            assert!(
                history
                    .iter()
                    .filter(|(feature, _, _)| feature == "ai_credits")
                    .count()
                    >= 2
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_consumption_never_exceeds_a_block_limit() {
    // I15: one statement checks and increments, so N racing requests can't overshoot.
    common::run(
        "ent_race",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            let app = std::sync::Arc::new(app.clone());
            let mut tasks = Vec::new();
            for _ in 0..20 {
                let app = std::sync::Arc::clone(&app);
                let subs = subs.clone();
                let tenant = tenant.clone();
                tasks.push(tokio::spawn(async move {
                    app.scope(async || {
                        subs.try_consume(&tenant, "ai_credits", 1, None)
                            .await
                            .map(|d| d.allowed)
                    })
                    .await
                }));
            }
            let mut allowed = 0;
            let mut denied = 0;
            for task in tasks {
                match task.await.unwrap() {
                    Ok(true) => allowed += 1,
                    Ok(false) => denied += 1,
                    Err(error) => panic!("a racing consume failed: {error}"),
                }
            }
            assert_eq!(allowed, 5, "exactly the limit");
            assert_eq!(denied, 15);
            assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 5);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn racing_retries_of_one_request_count_once() {
    // The same idempotency key from racing tasks: one unit counted, every retry allowed, and no
    // deadlock surfaces as an error (MySQL cancels some of the racing transactions; they rerun).
    common::run(
        "ent_race_idem",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            let app = std::sync::Arc::new(app.clone());
            let mut tasks = Vec::new();
            for _ in 0..12 {
                let app = std::sync::Arc::clone(&app);
                let subs = subs.clone();
                let tenant = tenant.clone();
                tasks.push(tokio::spawn(async move {
                    app.scope(async || {
                        subs.try_consume(&tenant, "ai_credits", 1, Some("request-1"))
                            .await
                            .map(|d| d.allowed)
                    })
                    .await
                }));
            }
            for task in tasks {
                assert!(task.await.unwrap().expect("a racing retry failed"));
            }
            assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 1);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn overage_rules_and_thresholds() {
    common::run(
        "ent_overage",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(
                &tenant,
                "pro",
                SubscribeOptions::new().paid(PaymentDetails::new("p0")),
            )
            .await
            .unwrap();

            // allow_and_bill: going over the limit is allowed and marked.
            subs.consume(&tenant, "ai_credits", 39, None).await.unwrap();
            let decision = subs.consume(&tenant, "ai_credits", 1, None).await.unwrap();
            assert!(!decision.over);
            subs.consume(&tenant, "ai_credits", 20, None).await.unwrap();
            let decision = subs.check(&tenant, "ai_credits").await.unwrap();
            assert!(decision.allowed && decision.over);
            assert_eq!(decision.used, Some(60));

            // The 80 % and 100 % thresholds fired once each (I16).
            let trail = common::trail(&subs, &tenant).await;
            assert_eq!(
                trail
                    .iter()
                    .filter(|e| *e == "usage.threshold_reached")
                    .count(),
                2,
                "{trail:?}"
            );
            subs.consume(&tenant, "ai_credits", 1, None).await.unwrap();
            let trail = common::trail(&subs, &tenant).await;
            assert_eq!(
                trail
                    .iter()
                    .filter(|e| *e == "usage.threshold_reached")
                    .count(),
                2
            );

            // Soft: allowed over the limit, marked, not billed.
            subs.set_plan_feature(
                "pro",
                "students",
                PlanFeature::limit(1).overage(subscriptions::model::Overage::Soft),
            )
            .await
            .unwrap();
            subs.set_usage(&tenant, "students", 3).await.unwrap();
            let students = subs.check(&tenant, "students").await.unwrap();
            assert!(students.allowed && students.over);

            // R42: the renewal bills the overage at the plan feature's unit price.
            let preview = subs
                .preview_renewal(
                    subs.subscription_in(&tenant, "default")
                        .await
                        .unwrap()
                        .unwrap()
                        .id(),
                    1,
                )
                .await
                .unwrap();
            let overage = preview
                .lines
                .iter()
                .find(|l| l.reference.as_deref() == Some("ai_credits"))
                .unwrap();
            assert_eq!(
                (overage.quantity, overage.unit_amount, overage.amount),
                (11, 2, 22)
            );
            assert_eq!(preview.total, 1000 + 22);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn overrides_grant_revoke_and_invalidate_the_cache() {
    common::run(
        "ent_overrides",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();

            // Warm the cache, then change it through an override: the next check sees it (R33).
            assert!(!subs.can(&tenant, "reports").await);
            let grant = subs
                .grant(
                    &tenant,
                    "reports",
                    OverrideGrant::enable().for_days(3).reason("pilot"),
                )
                .await
                .unwrap();
            let decision = subs.check(&tenant, "reports").await.unwrap();
            assert!(decision.allowed);
            assert_eq!(decision.source, Some(Source::Override));

            // `add` raises a limit, `set` replaces it, `unlimited` removes it, `disable` wins.
            subs.grant(&tenant, "students", OverrideGrant::add(5))
                .await
                .unwrap();
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(15));
            let set = subs
                .grant(&tenant, "students", OverrideGrant::set(2))
                .await
                .unwrap();
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(2));
            subs.revoke(&tenant, set.id).await.unwrap();
            let unlimited = subs
                .grant(&tenant, "ai_credits", OverrideGrant::unlimited())
                .await
                .unwrap();
            assert_eq!(subs.remaining(&tenant, "ai_credits").await.unwrap(), None);
            subs.revoke(&tenant, unlimited.id).await.unwrap();
            let off = subs
                .grant(&tenant, "support", OverrideGrant::disable())
                .await
                .unwrap();
            assert_eq!(
                subs.check(&tenant, "support").await.unwrap().reason,
                Some(Reason::Disabled)
            );
            subs.revoke(&tenant, off.id).await.unwrap();
            assert!(subs.revoke(&tenant, off.id).await.is_err());
            assert!(
                subs.grant(&tenant, "students", OverrideGrant::enable().reason("x"))
                    .await
                    .is_ok()
            );
            assert_eq!(subs.overrides(&tenant).await.unwrap().len(), 3);

            // The timed grant ends by itself.
            app.travel(4.days());
            assert!(!subs.can(&tenant, "reports").await);
            let _ = grant;
            let trail = common::trail(&subs, &tenant).await;
            assert!(trail.iter().filter(|e| *e == "override.changed").count() >= 6);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn feature_trials_by_days_or_uses() {
    common::run(
        "ent_feature_trial",
        common::config(),
        |b| b,
        async |app, subs| {
            common::seed(&subs).await;
            subs.define_feature(
                Feature::new("ai_grading", FeatureKind::Consumable)
                    .trial_uses(3)
                    .display(Display::LockedTeaser),
            )
            .await
            .unwrap();
            subs.define_feature(
                Feature::new("exports", FeatureKind::Boolean)
                    .trial_days(2)
                    .display(Display::LockedTeaser),
            )
            .await
            .unwrap();
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();

            let decision = subs.check(&tenant, "ai_grading").await.unwrap();
            assert!(!decision.allowed);
            assert!(decision.trial.available);
            assert_eq!(decision.trial.uses, Some(3));

            // R20: three uses, then it's over; a retried request counts once.
            subs.start_feature_trial(&tenant, "ai_grading")
                .await
                .unwrap();
            let error = subs
                .start_feature_trial(&tenant, "ai_grading")
                .await
                .unwrap_err();
            assert_eq!(code(&error), Some("trial_used"));
            subs.consume(&tenant, "ai_grading", 1, Some("k1"))
                .await
                .unwrap();
            subs.consume(&tenant, "ai_grading", 1, Some("k1"))
                .await
                .unwrap();
            let decision = subs.check(&tenant, "ai_grading").await.unwrap();
            assert!(decision.on_trial);
            assert_eq!(decision.source, Some(Source::Trial));
            // The request that uses the trial up, retried with its key: still allowed, counted once.
            for _ in 0..2 {
                let last = subs
                    .try_consume(&tenant, "ai_grading", 2, Some("k2"))
                    .await
                    .unwrap();
                assert!(last.allowed, "{last:?}");
            }
            assert!(subs.consume(&tenant, "ai_grading", 1, None).await.is_err());
            let decision = subs.check(&tenant, "ai_grading").await.unwrap();
            assert!(!decision.allowed);
            assert!(
                !decision.trial.available,
                "a used trial isn't offered again"
            );

            // By days.
            subs.start_feature_trial(&tenant, "exports").await.unwrap();
            assert!(subs.can(&tenant, "exports").await);
            app.travel(3.days());
            assert!(!subs.can(&tenant, "exports").await);

            // Features without a trial, and features already granted, can't be trialed.
            assert_eq!(
                code(
                    &subs
                        .start_feature_trial(&tenant, "reports")
                        .await
                        .unwrap_err()
                ),
                Some("no_trial")
            );
            subs.define_feature(Feature::new("students", FeatureKind::Limit).trial_days(1))
                .await
                .unwrap();
            assert!(subs.start_feature_trial(&tenant, "students").await.is_err());
            let trail = common::trail(&subs, &tenant).await;
            assert_eq!(
                trail
                    .iter()
                    .filter(|e| *e == "feature_trial.started")
                    .count(),
                2
            );
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn meters_measure_values_the_application_owns() {
    // R50: a registered meter measures the usage instead of the counters.
    common::run(
        "ent_meter",
        common::config(),
        |b| {
            b.meter(
                "students",
                |subscriber: Subscriber, _window: Window| async move {
                    Ok(if subscriber.id == "1" { 8 } else { 0 })
                },
            )
        },
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            assert_eq!(subs.remaining(&tenant, "students").await.unwrap(), Some(2));
            assert!(
                subs.check_amount(&tenant, "students", 3)
                    .await
                    .unwrap()
                    .reason
                    == Some(Reason::QuotaExceeded)
            );
            // A metered value can't be consumed.
            assert!(subs.consume(&tenant, "students", 1, None).await.is_err());
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_plan_features_and_reset_overrides() {
    common::run(
        "ent_every_plan",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            subs.define_feature(Feature::new("profile", FeatureKind::Boolean).every_plan())
                .await
                .unwrap();
            let tenant = common::tenant(1);
            assert!(
                !subs.can(&tenant, "profile").await,
                "every plan, but no plan"
            );
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            assert!(subs.can(&tenant, "profile").await);

            // A plan feature can reset daily where the feature resets monthly.
            subs.set_plan_feature(
                "basic",
                "ai_credits",
                PlanFeature::limit(5).reset(ResetPeriod::Daily),
            )
            .await
            .unwrap();
            subs.consume(&tenant, "ai_credits", 5, None).await.unwrap();
            let resets = subs
                .check(&tenant, "ai_credits")
                .await
                .unwrap()
                .resets_at
                .unwrap();
            assert!(resets.as_second() - common::now().as_second() <= 86_400);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_snapshot_lists_what_to_show() {
    common::run(
        "ent_snapshot",
        common::config(),
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            subs.subscribe(&tenant, "basic", SubscribeOptions::new())
                .await
                .unwrap();
            let snapshot = subs.snapshot(&tenant).await.unwrap();
            // R35: granted features, plus locked ones that may be shown, never hidden ones.
            assert!(snapshot.enabled_features.contains(&"students".to_owned()));
            assert!(snapshot.enabled_features.contains(&"support".to_owned()));
            assert!(snapshot.features.contains_key("reports"));
            assert!(!snapshot.features["reports"].allowed);
            assert!(!snapshot.features.contains_key("beta"));
            assert_eq!(snapshot.feature_map.get("students"), Some(&true));
            assert!(!snapshot.feature_map.contains_key("reports"));
            let lifecycle = snapshot.lifecycle.as_ref().unwrap();
            assert_eq!(lifecycle.status, subscriptions::model::Status::Trialing);
            assert_eq!(snapshot.subscriptions.len(), 1);
            // I9: it round-trips through JSON with typed numbers.
            let json = serde_json::to_value(&snapshot).unwrap();
            assert!(json["features"]["students"]["limit"].is_number());
            let back: subscriptions::entitlements::Snapshot = serde_json::from_value(json).unwrap();
            assert_eq!(back, snapshot);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_cache_the_database_decides_the_same() {
    // I3: no cache (disabled here; an unreachable store behaves the same) never means "allow".
    let mut config = common::config();
    config.cache.enabled = false;
    common::run(
        "ent_no_cache",
        config,
        |b| b,
        async |_app, subs| {
            common::seed(&subs).await;
            let tenant = common::tenant(1);
            assert!(!subs.can(&tenant, "students").await);
            assert_eq!(
                subs.check(&tenant, "nope").await.unwrap().reason,
                Some(Reason::UnknownFeature)
            );
            subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
                .await
                .unwrap();
            assert!(!subs.can(&tenant, "reports").await);
            subs.consume(&tenant, "ai_credits", 5, None).await.unwrap();
            assert!(subs.consume(&tenant, "ai_credits", 1, None).await.is_err());
            subs.grant(&tenant, "reports", OverrideGrant::enable())
                .await
                .unwrap();
            assert!(subs.can(&tenant, "reports").await);
            let snapshot = subs.snapshot(&tenant).await.unwrap();
            assert_eq!(snapshot.feature_map.get("reports"), Some(&true));
        },
    )
    .await;
}
