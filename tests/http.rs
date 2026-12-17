//! The service provider, the middleware, the snapshot endpoint and the console commands, through
//! real requests and command lines (R34, R35, R51).

mod common;

use std::sync::Arc;

use laravel::Application;
use laravel::auth::{Authenticatable, UserProvider};
use laravel::hash::PasswordHash;
use laravel::http::{IntoResponse as _, Json, Request, Response};
use laravel::testing::prelude::*;
use serde_json::{Value, json};
use subscriptions::SubscriptionsConfig;
use subscriptions::http::{
    ConsumeFeature, FromRequest, RequireFeature, RequireSubscription, ResolveSubscriber,
    error_response, snapshot_handler,
};
use subscriptions::overrides::StaticSettings;
use subscriptions::provider::SubscriptionsServiceProvider;
use subscriptions::subscribing::{PaymentDetails, SubscribeOptions};
use subscriptions::{Owner, Scope, Subscriber, Subscriptions};

/// The subscriber is the tenant named by the `x-tenant` header.
fn by_header() -> FromRequest<impl Fn(&Request) -> Option<Subscriber> + Clone + Send + Sync> {
    FromRequest(|request: &Request| {
        request
            .header("x-tenant")
            .map(|id| Subscriber::new("tenant", id))
    })
}

fn ok() -> Json<Value> {
    Json(json!({ "ok": true }))
}

/// A signed-in user (the session guard needs a provider; nobody logs in through it here).
#[derive(Clone)]
struct User(u64);

impl Authenticatable for User {
    type Id = u64;

    fn auth_id(&self) -> u64 {
        self.0
    }

    fn auth_password(&self) -> Option<&PasswordHash> {
        None
    }

    fn remember_token(&self) -> Option<&str> {
        None
    }
}

struct Users;

impl UserProvider for Users {
    type User = User;

    async fn find(&self, id: &u64) -> laravel::Result<Option<User>> {
        Ok(Some(User(*id)))
    }

    async fn find_for_login(&self, _: &str) -> laravel::Result<Option<User>> {
        Ok(None)
    }

    async fn update_password(&self, _: &User, _: &PasswordHash) -> laravel::Result<()> {
        Ok(())
    }

    async fn update_remember_token(&self, _: &User, _: &str) -> laravel::Result<()> {
        Ok(())
    }
}

/// A handler that consumes directly and turns the package's error into the shared envelope.
async fn direct(request: Request) -> laravel::Result<Response> {
    let subs = Subscriptions::current().await?;
    let tenant = Subscriber::new("tenant", request.header("x-tenant").unwrap_or("0"));
    match subs.consume(&tenant, "ai_credits", 100, None).await {
        Ok(_) => Ok(ok().into_response()),
        Err(error) => error_response(&subs, &error).ok_or(error),
    }
}

fn application(
    backend: common::Backend,
    label: &str,
    config: SubscriptionsConfig,
) -> (Application, String) {
    common::app_with(backend, label, config, |builder| {
        builder
            .with_auth(|auth, _| {
                auth.session::<Users>();
            })
            .with_services(|app| {
                app.instance(Users);
            })
            .with_providers(|providers| {
                // Owner "7" (a tenant's records) answers locked features with 451.
                providers.add(SubscriptionsServiceProvider::new().settings(
                    StaticSettings::new().set(
                        Owner::Tenant("7".into()),
                        "subscriptions",
                        "http",
                        json!({ "feature_locked": 451 }),
                    ),
                ));
            })
            .with_routing(|routing, _| {
                routing.routes(|route| {
                    route
                        .middleware(RequireFeature::new("reports").resolver(by_header()))
                        .group(|route| {
                            route.get("/reports", async || ok());
                        });
                    route
                        .middleware(
                            RequireFeature::new("students")
                                .amount(5)
                                .resolver(by_header()),
                        )
                        .group(|route| {
                            route.get("/students/import", async || ok());
                        });
                    route
                        .middleware(ConsumeFeature::new("ai_credits", 2).resolver(by_header()))
                        .group(|route| {
                            route.post("/ai", async || ok());
                            route.post("/ai/fail", async || {
                                Json(json!({ "ok": false }))
                                    .into_response()
                                    .with_status(500)
                            });
                        });
                    route
                        .middleware(RequireSubscription::new().resolver(by_header()))
                        .group(|route| {
                            route.get("/app", async || ok());
                        });
                    route
                        .middleware(
                            RequireSubscription::new()
                                .plans(["pro"])
                                .resolver(by_header()),
                        )
                        .group(|route| {
                            route.get("/pro", async || ok());
                        });
                    route
                        .middleware(ResolveSubscriber::new().resolver(by_header()))
                        .group(|route| {
                            route.get("/entitlements", snapshot_handler);
                        });
                    route.post("/direct", direct);
                    route
                        .middleware(
                            RequireFeature::new("reports")
                                .scope(Scope::tenant(7))
                                .resolver(by_header()),
                        )
                        .group(|route| {
                            route.get("/seven/reports", async || ok());
                        });
                });
                // The signed-in user, as ("user", id) by default or as another type (the web
                // group carries the session).
                routing.web(|route| {
                    route
                        .middleware(RequireFeature::new("reports"))
                        .group(|route| {
                            route.get("/me/reports", async || ok());
                        });
                    route
                        .middleware(RequireFeature::new("reports").users("student"))
                        .group(|route| {
                            route.get("/student/reports", async || ok());
                        });
                    route.get("/me/entitlements", snapshot_handler);
                });
            })
    })
}

async fn each_backend(label: &str, test: impl AsyncFn(Arc<Application>, Subscriptions)) {
    each_backend_with(label, common::config(), test).await;
}

async fn each_backend_with(
    label: &str,
    config: SubscriptionsConfig,
    test: impl AsyncFn(Arc<Application>, Subscriptions),
) {
    use futures::FutureExt as _;

    for backend in common::backends() {
        let (app, database) = application(backend, label, config.clone());
        app.freeze_second();
        let app = Arc::new(app);
        // The provider registered the migrations with the application's.
        app.command("migrate").await.assert_successful();
        let client = Arc::clone(&app);
        let outcome = std::panic::AssertUnwindSafe(app.scope(async || {
            let subs = Subscriptions::current().await.unwrap();
            common::seed(&subs).await;
            test(Arc::clone(&client), subs).await;
            laravel::db::default_connection().unwrap().close().await;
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

#[tokio::test(flavor = "multi_thread")]
async fn middleware_denials_are_structured() {
    each_backend("http_denials", async |client, subs| {
        // No subscriber at all.
        let unknown = client.get("/reports").await;
        unknown.assert_status(401);
        assert_eq!(unknown.json()["data"]["code"], "SUBSCRIBER_UNKNOWN");

        // No subscription.
        let none = client.get("/app").header("x-tenant", "1").await;
        none.assert_status(403);
        assert_eq!(none.json()["success"], false);
        assert_eq!(none.json()["data"]["code"], "SUBSCRIPTION_REQUIRED");

        let tenant = common::tenant(1);
        subs.subscribe(
            &tenant,
            "basic",
            SubscribeOptions::new().paid(PaymentDetails::new("p0")),
        )
        .await
        .unwrap();
        client
            .get("/app")
            .header("x-tenant", "1")
            .await
            .assert_status(200);

        // A feature outside the plan: 403 with what to show and the upsell.
        let locked = client.get("/reports").header("x-tenant", "1").await;
        locked.assert_status(403);
        let body = locked.json();
        assert_eq!(body["data"]["code"], "FEATURE_LOCKED");
        assert_eq!(body["data"]["feature"], "reports");
        assert_eq!(body["data"]["reason"], "not_in_plan");
        assert_eq!(body["data"]["display"], "locked_teaser");
        assert_eq!(body["data"]["upsell"]["family"], "pro");
        assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()));
        let wrong_plan = client.get("/pro").header("x-tenant", "1").await;
        wrong_plan.assert_status(403);
        assert_eq!(wrong_plan.json()["data"]["code"], "SUBSCRIPTION_REQUIRED");

        // A limit checked for an amount: 429 with the numbers.
        client
            .get("/students/import")
            .header("x-tenant", "1")
            .await
            .assert_status(200);
        subs.set_usage(&tenant, "students", 8).await.unwrap();
        let quota = client.get("/students/import").header("x-tenant", "1").await;
        quota.assert_status(429);
        let body = quota.json();
        assert_eq!(body["data"]["code"], "QUOTA_EXCEEDED");
        assert_eq!(
            (
                body["data"]["limit"].as_i64(),
                body["data"]["used"].as_i64()
            ),
            (Some(10), Some(8))
        );
        assert_eq!(body["data"]["requested"], 5);

        // Never 402.
        for path in ["/reports", "/pro", "/students/import"] {
            assert_ne!(
                client
                    .get(path)
                    .header("x-tenant", "1")
                    .await
                    .status()
                    .as_u16(),
                402
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn consumption_through_the_middleware() {
    each_backend("http_consume", async |client, subs| {
        let tenant = common::tenant(1);
        subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
            .await
            .unwrap();

        client
            .post("/ai")
            .header("x-tenant", "1")
            .await
            .assert_status(200);
        assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 2);
        // A failed response gives the units back.
        client
            .post("/ai/fail")
            .header("x-tenant", "1")
            .await
            .assert_status(500);
        assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 2);
        // A retried request with the same idempotency key counts once.
        for _ in 0..2 {
            client
                .post("/ai")
                .header("x-tenant", "1")
                .header("idempotency-key", "abc")
                .await
                .assert_status(200);
        }
        assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 4);
        // Out of credits.
        let denied = client.post("/ai").header("x-tenant", "1").await;
        denied.assert_status(429);
        assert_eq!(denied.json()["data"]["code"], "QUOTA_EXCEEDED");
        assert_eq!(subs.usage(&tenant, "ai_credits").await.unwrap(), 4);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inactive_subscription_is_423() {
    each_backend("http_inactive", async |client, subs| {
        let tenant = common::tenant(1);
        let id = subs
            .subscribe(&tenant, "basic", SubscribeOptions::new().comped())
            .await
            .unwrap()
            .subscription
            .id();
        subs.suspend(id, Some("unpaid")).await.unwrap();
        for path in ["/app", "/students/import"] {
            let response = client.get(path).header("x-tenant", "1").await;
            response.assert_status(423);
            let body = response.json();
            assert_eq!(body["data"]["code"], "SUBSCRIPTION_INACTIVE");
            assert_eq!(body["data"]["lifecycle"]["status"], "suspended", "{body}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_snapshot_endpoint() {
    each_backend("http_snapshot", async |client, subs| {
        let tenant = common::tenant(3);
        subs.subscribe(&tenant, "pro", SubscribeOptions::new())
            .await
            .unwrap();
        let response = client.get("/entitlements").header("x-tenant", "3").await;
        response.assert_status(200);
        let body = response.json();
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["subscriber"]["id"], "3");
        assert_eq!(body["data"]["feature_map"]["reports"], true);
        assert_eq!(body["data"]["lifecycle"]["status"], "trialing");
        assert!(body["data"]["features"].get("beta").is_none());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn console_commands() {
    each_backend("http_commands", async |client, subs| {
        let tenant = common::tenant(1);
        subs.subscribe(&tenant, "basic", SubscribeOptions::new())
            .await
            .unwrap();
        subs.consume(&tenant, "ai_credits", 2, None).await.unwrap();

        let plans = client.command("subscriptions:plans").await;
        plans.assert_successful();
        assert!(
            plans.output().contains("basic") && plans.output().contains("pro"),
            "{}",
            plans.output()
        );

        let show = client.command("subscriptions:show tenant 1").await;
        show.assert_successful();
        assert!(show.output().contains("basic"), "{}", show.output());
        let json = client.command("subscriptions:show tenant 1 --json").await;
        json.assert_successful();
        let parsed: Value = serde_json::from_str(json.output().trim()).unwrap();
        assert_eq!(parsed["features"]["ai_credits"]["used"], 2);

        let dry = client.command("subscriptions:process --dry-run").await;
        dry.assert_successful();
        let text = format!("{}{}", dry.output(), dry.error_output());
        assert!(text.contains("would run"), "{text}");
        client
            .command("subscriptions:process")
            .await
            .assert_successful();
        client
            .command("subscriptions:prune-usage --days 400")
            .await
            .assert_successful();
        let missing = client.command("subscriptions:show tenant").await;
        missing.assert_failed();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_signed_in_user_is_the_default_subscriber() {
    each_backend("http_users", async |client, subs| {
        // A guest: 401, structured.
        let guest = client.get("/me/reports").await;
        guest.assert_status(401);
        assert_eq!(guest.json()["data"]["code"], "SUBSCRIBER_UNKNOWN");
        client.get("/me/entitlements").await.assert_status(401);

        subs.create_plan(
            subscriptions::model::Plan::new("member")
                .for_types(["user", "student"])
                .all_audiences(),
        )
        .await
        .unwrap();
        subs.add_price(
            "member",
            subscriptions::model::Price::recurring(
                100,
                "EGP",
                subscriptions::model::IntervalUnit::Month,
                1,
            ),
        )
        .await
        .unwrap();
        subs.set_plan_feature(
            "member",
            "reports",
            subscriptions::model::PlanFeature::enabled(),
        )
        .await
        .unwrap();
        let user = User(5);
        subs.subscribe(
            &Subscriber::new("user", 5),
            "member",
            SubscribeOptions::new().comped(),
        )
        .await
        .unwrap();
        // ("user", "5"): the numeric id becomes the subscriber id.
        client
            .get("/me/reports")
            .acting_as(&user)
            .await
            .assert_status(200);
        let snapshot = client.get("/me/entitlements").acting_as(&user).await;
        snapshot.assert_status(200);
        assert_eq!(snapshot.json()["data"]["subscriber"]["type"], "user");
        assert_eq!(snapshot.json()["data"]["subscriber"]["id"], "5");
        // The same user as a student has no subscription.
        let student = client.get("/student/reports").acting_as(&user).await;
        student.assert_status(403);
        assert_eq!(student.json()["data"]["code"], "SUBSCRIPTION_REQUIRED");
        subs.subscribe(
            &Subscriber::new("student", 5),
            "member",
            SubscribeOptions::new().comped(),
        )
        .await
        .unwrap();
        client
            .get("/student/reports")
            .acting_as(&user)
            .await
            .assert_status(200);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn handler_errors_and_configured_statuses() {
    let mut config = common::config();
    config.http.quota_exceeded = 409;
    config.http.feature_locked = 451;
    each_backend_with("http_statuses", config, async |client, subs| {
        let tenant = common::tenant(1);
        subs.subscribe(&tenant, "basic", SubscribeOptions::new().comped())
            .await
            .unwrap();
        // `error_response` gives a handler's own consume error the same envelope and status.
        let direct = client.post("/direct").header("x-tenant", "1").await;
        direct.assert_status(409);
        let body = direct.json();
        assert_eq!(body["success"], false);
        assert_eq!(body["data"]["code"], "QUOTA_EXCEEDED");
        assert_eq!(body["data"]["requested"], 100);
        assert_eq!(body["data"]["limit"], 5);
        // The middleware uses the configured statuses too.
        client
            .get("/reports")
            .header("x-tenant", "1")
            .await
            .assert_status(451);
        subs.set_usage(&tenant, "students", 9).await.unwrap();
        client
            .get("/students/import")
            .header("x-tenant", "1")
            .await
            .assert_status(409);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scoped_middleware_and_commands() {
    each_backend("http_scoped", async |client, subs| {
        // Owner 7 has its own catalog: subscriber 1 on pro (reports), 2 on basic (no reports).
        let seven = subs.for_tenant(7);
        common::seed(&seven).await;
        seven
            .subscribe(&common::tenant(1), "pro", SubscribeOptions::new().comped())
            .await
            .unwrap();
        seven
            .subscribe(
                &common::tenant(2),
                "basic",
                SubscribeOptions::new().comped(),
            )
            .await
            .unwrap();
        subs.subscribe(
            &common::tenant(2),
            "basic",
            SubscribeOptions::new().comped(),
        )
        .await
        .unwrap();

        // The scoped middleware reads owner 7's records, the plain one the central records.
        client
            .get("/seven/reports")
            .header("x-tenant", "1")
            .await
            .assert_status(200);
        client
            .get("/reports")
            .header("x-tenant", "1")
            .await
            .assert_status(403);
        // Each owner's denial status.
        let locked = client.get("/seven/reports").header("x-tenant", "2").await;
        locked.assert_status(451);
        assert_eq!(locked.json()["data"]["code"], "FEATURE_LOCKED");
        client
            .get("/reports")
            .header("x-tenant", "2")
            .await
            .assert_status(403);

        // The commands' --scope.
        let show = client
            .command("subscriptions:show tenant 1 --scope tenant:7 --json")
            .await;
        show.assert_successful();
        let parsed: Value = serde_json::from_str(show.output().trim()).unwrap();
        assert_eq!(parsed["subscriptions"][0]["plan"], "pro");
        let central = client
            .command("subscriptions:show tenant 1 --scope central --json")
            .await;
        central.assert_successful();
        let parsed: Value = serde_json::from_str(central.output().trim()).unwrap();
        assert_eq!(parsed["subscriptions"].as_array().map(Vec::len), Some(0));
        let dry = client
            .command("subscriptions:process --dry-run --scope tenant:7")
            .await;
        dry.assert_successful();
        let text = format!("{}{}", dry.output(), dry.error_output());
        assert!(text.contains("2 subscriptions examined"), "{text}");
        client
            .command("subscriptions:plans --scope nowhere")
            .await
            .assert_failed();
    })
    .await;
}
