//! A throwaway application and database for integration tests.
//!
//! Every test runs on SQLite (a file in a per-run temp directory) and, when a PostgreSQL server
//! is reachable, on PostgreSQL too (a fresh `lrs_<label>_<pid>_<n>` database, dropped after the
//! test). Built with the `mysql` feature and given `SUBSCRIPTIONS_TEST_MYSQL_URL`
//! (`mysql://user:password@host:3306`), every test runs on MySQL as well, the same way. Set
//! `SUBSCRIPTIONS_TEST_STRICT=1` to fail instead of skipping a backend, and
//! `SUBSCRIPTIONS_TEST_POSTGRES_URL` (`postgres://user:password@host:5432`) to point at a server.

#![allow(dead_code)]

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use laravel::Application;
use laravel::foundation::ApplicationBuilder;
use laravel::time::Timestamp;
use subscriptions::{Subscriptions, SubscriptionsBuilder, SubscriptionsConfig};

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A database backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
    Mysql,
}

impl Backend {
    /// The connection name the test application configures for this backend.
    pub fn connection(self) -> &'static str {
        match self {
            Backend::Sqlite => "sqlite",
            Backend::Postgres => "pgsql",
            Backend::Mysql => "mysql",
        }
    }
}

pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn strict() -> bool {
    env("SUBSCRIPTIONS_TEST_STRICT").is_some_and(|value| value != "0")
}

pub fn server_url() -> String {
    env("SUBSCRIPTIONS_TEST_POSTGRES_URL").unwrap_or_else(|| {
        let user = std::env::var("USER").unwrap_or_else(|_| "postgres".into());
        format!("postgres://{user}@127.0.0.1:5432")
    })
}

fn psql(database: &str, sql: &str) -> bool {
    Command::new("psql")
        .arg(format!("{}/{database}", server_url()))
        .args(["-v", "ON_ERROR_STOP=1", "-q", "-c", sql])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// The MySQL server URL (`mysql://user:password@host:port`), without a trailing slash.
pub fn mysql_url() -> Option<String> {
    env("SUBSCRIPTIONS_TEST_MYSQL_URL").map(|url| url.trim_end_matches('/').to_owned())
}

/// Run `sql` on the MySQL server through the `mysql` client.
fn mysql(sql: &str) -> bool {
    let Some(url) = mysql_url() else {
        return false;
    };
    let rest = url.trim_start_matches("mysql://");
    let (credentials, address) = rest.rsplit_once('@').unwrap_or(("root", rest));
    let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let (host, port) = address.split_once(':').unwrap_or((address, "3306"));
    Command::new("mysql")
        .args([
            "-h",
            host,
            "-P",
            port,
            "-u",
            user,
            "--protocol=TCP",
            "-e",
            sql,
        ])
        .env("MYSQL_PWD", password)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Whether MySQL can be used: built with the `mysql` feature and `SUBSCRIPTIONS_TEST_MYSQL_URL`
/// set and reachable (prints why not; panics in strict mode when the driver is built in).
pub fn mysql_available() -> bool {
    if !cfg!(feature = "mysql") {
        return false;
    }
    if mysql_url().is_none() {
        assert!(
            !strict(),
            "SUBSCRIPTIONS_TEST_STRICT is set, but SUBSCRIPTIONS_TEST_MYSQL_URL is not"
        );
        eprintln!("SUBSCRIPTIONS_TEST_MYSQL_URL is not set; skipping the MySQL run");
        return false;
    }
    let ok = mysql("SELECT 1");
    if !ok {
        assert!(
            !strict(),
            "SUBSCRIPTIONS_TEST_STRICT is set, but MySQL isn't reachable"
        );
        eprintln!("MySQL isn't reachable; skipping the MySQL run");
    }
    ok
}

/// Whether PostgreSQL can be used (prints why not; panics in strict mode when the driver is
/// built in).
pub fn postgres_available() -> bool {
    if !cfg!(feature = "postgres") {
        // Built without the PostgreSQL driver (`--no-default-features --features sqlite`).
        return false;
    }
    if env("SUBSCRIPTIONS_TEST_SKIP_POSTGRES").is_some() {
        assert!(
            !strict(),
            "SUBSCRIPTIONS_TEST_STRICT is set, but PostgreSQL is skipped"
        );
        return false;
    }
    let ok = psql("postgres", "SELECT 1");
    if !ok {
        assert!(
            !strict(),
            "SUBSCRIPTIONS_TEST_STRICT is set, but PostgreSQL isn't reachable"
        );
        eprintln!("PostgreSQL isn't reachable; skipping the PostgreSQL run");
    }
    ok
}

/// The backends to run on.
pub fn backends() -> Vec<Backend> {
    let mut backends = Vec::new();
    // Built without the SQLite driver (`--no-default-features --features mysql`), only the
    // server backends run.
    if cfg!(feature = "sqlite") {
        backends.push(Backend::Sqlite);
    }
    if postgres_available() {
        backends.push(Backend::Postgres);
    }
    if mysql_available() {
        backends.push(Backend::Mysql);
    }
    backends
}

fn database_name(label: &str) -> String {
    format!(
        "lrs_{}_{}_{}",
        label.replace(|c: char| !c.is_ascii_alphanumeric(), "_"),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// A test application for `backend` with `config` as the subscriptions configuration.
pub fn app(backend: Backend, label: &str, config: SubscriptionsConfig) -> (Application, String) {
    app_with(backend, label, config, |builder| builder)
}

/// Like [`app`], customizing the builder (events, routes, providers).
pub fn app_with(
    backend: Backend,
    label: &str,
    config: SubscriptionsConfig,
    customize: impl FnOnce(ApplicationBuilder) -> ApplicationBuilder,
) -> (Application, String) {
    let database = database_name(label);
    let (connection, url) = match backend {
        Backend::Sqlite => {
            let dir = std::env::temp_dir().join(format!("lrs_sqlite_{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            (
                "sqlite",
                format!("sqlite://{}/{database}.sqlite?mode=rwc", dir.display()),
            )
        }
        Backend::Postgres => {
            assert!(
                psql("postgres", &format!("CREATE DATABASE {database}")),
                "creating {database} failed"
            );
            ("pgsql", format!("{}/{database}", server_url()))
        }
        Backend::Mysql => {
            assert!(
                mysql(&format!("CREATE DATABASE `{database}`")),
                "creating {database} failed"
            );
            ("mysql", format!("{}/{database}", mysql_url().unwrap()))
        }
    };
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("DB_CONNECTION", connection.to_owned()),
            ("DATABASE_URL", url),
            ("CACHE_STORE", "memory".to_owned()),
            ("QUEUE_CONNECTION", "sync".to_owned()),
            ("SESSION_DRIVER", "memory".to_owned()),
        ])
        .with_config(move |settings, _| {
            settings.set(config.clone());
        });
    (customize(app).create(), database)
}

/// Drop the test database.
pub fn drop_database(backend: Backend, database: &str) {
    match backend {
        Backend::Sqlite => {
            let dir = std::env::temp_dir().join(format!("lrs_sqlite_{}", std::process::id()));
            let _ = std::fs::remove_file(dir.join(format!("{database}.sqlite")));
        }
        Backend::Postgres => {
            let _ = psql(
                "postgres",
                &format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"),
            );
        }
        Backend::Mysql => {
            let _ = mysql(&format!("DROP DATABASE IF EXISTS `{database}`"));
        }
    }
}

/// The default test configuration: cache on (memory store), UTC.
pub fn config() -> SubscriptionsConfig {
    SubscriptionsConfig::default()
}

/// Run `test` on every backend with a migrated database and a service built from `config` and
/// `build`.
pub async fn run<B, F>(label: &str, config: SubscriptionsConfig, build: B, test: F)
where
    B: Fn(SubscriptionsBuilder) -> SubscriptionsBuilder + Clone,
    F: AsyncFn(&Application, Subscriptions),
{
    for backend in backends() {
        run_on(backend, label, config.clone(), build.clone(), &test).await;
    }
}

/// Run `test` on one backend.
pub async fn run_on<B, F>(
    backend: Backend,
    label: &str,
    config: SubscriptionsConfig,
    build: B,
    test: &F,
) where
    B: Fn(SubscriptionsBuilder) -> SubscriptionsBuilder,
    F: AsyncFn(&Application, Subscriptions),
{
    use futures::FutureExt as _;

    let (app, database) = app(backend, label, config.clone());
    app.freeze_second();
    let outcome = std::panic::AssertUnwindSafe(app.scope(async || {
        let connection = laravel::db::default_connection().unwrap();
        subscriptions::migrations::run(connection.clone())
            .await
            .unwrap();
        let service = build(Subscriptions::builder(config)).build();
        test(&app, service).await;
        connection.close().await;
    }))
    .catch_unwind()
    .await;
    drop_database(backend, &database);
    if let Err(panic) = outcome {
        eprintln!("the test failed on {backend:?}");
        std::panic::resume_unwind(panic);
    }
}

/// An instant from RFC 3339.
pub fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

/// The current test time.
pub fn now() -> Timestamp {
    laravel::now().timestamp()
}

/// The catalog most tests use (prices in EGP minor units):
///
/// | feature | kind | basic | pro |
/// |---|---|---|---|
/// | `reports` | boolean, locked teaser, upsell `pro` | – | yes |
/// | `students` | limit | 10 | 100 |
/// | `ai_credits` | consumable, monthly, thresholds 80/100 | 5 | 50, allow and bill at 2 |
/// | `storage` | metered at 1 per unit | – | yes |
/// | `support` | always available | – | – |
/// | `beta` | boolean, hidden | – | – |
///
/// `basic`: 500 EGP (and 50 USD) a month, 7-day trial. `pro`: 1000 EGP a month, 14-day trial.
/// `seats`: an add-on at 100 EGP a month adding 20 `students` per unit. Plans are for tenants,
/// every audience.
pub async fn seed(subs: &Subscriptions) {
    use subscriptions::model::{
        Display, Feature, FeatureKind, IntervalUnit, Overage, Plan, PlanFeature, Price, ResetPeriod,
    };

    subs.define_feature(
        Feature::new("reports", FeatureKind::Boolean)
            .name("en", "Reports")
            .display(Display::LockedTeaser)
            .upsell("pro"),
    )
    .await
    .unwrap();
    subs.define_feature(Feature::new("students", FeatureKind::Limit).name("en", "Students"))
        .await
        .unwrap();
    subs.define_feature(
        Feature::new("ai_credits", FeatureKind::Consumable)
            .reset(ResetPeriod::Monthly)
            .thresholds([80, 100])
            .display(Display::VisibleDisabled),
    )
    .await
    .unwrap();
    subs.define_feature(Feature::new("storage", FeatureKind::Metered).unit("GB"))
        .await
        .unwrap();
    subs.define_feature(Feature::new("support", FeatureKind::Boolean).always_available())
        .await
        .unwrap();
    subs.define_feature(Feature::new("beta", FeatureKind::Boolean))
        .await
        .unwrap();

    subs.create_plan(
        Plan::new("basic")
            .name("en", "Basic")
            .for_types(["tenant"])
            .all_audiences()
            .trial_days(7),
    )
    .await
    .unwrap();
    subs.add_price(
        "basic",
        Price::recurring(500, "EGP", IntervalUnit::Month, 1).default_price(),
    )
    .await
    .unwrap();
    subs.add_price("basic", Price::recurring(50, "USD", IntervalUnit::Month, 1))
        .await
        .unwrap();
    subs.set_plan_feature("basic", "students", PlanFeature::limit(10))
        .await
        .unwrap();
    subs.set_plan_feature("basic", "ai_credits", PlanFeature::limit(5))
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
    subs.set_plan_feature("pro", "reports", PlanFeature::enabled())
        .await
        .unwrap();
    subs.set_plan_feature("pro", "students", PlanFeature::limit(100))
        .await
        .unwrap();
    subs.set_plan_feature(
        "pro",
        "ai_credits",
        PlanFeature::limit(50)
            .overage(Overage::AllowAndBill)
            .unit_price(2),
    )
    .await
    .unwrap();
    subs.set_plan_feature("pro", "storage", PlanFeature::enabled().unit_price(1))
        .await
        .unwrap();

    subs.create_plan(
        Plan::new("seats")
            .addon()
            .name("en", "Seats")
            .for_types(["tenant"])
            .all_audiences(),
    )
    .await
    .unwrap();
    subs.add_price(
        "seats",
        Price::recurring(100, "EGP", IntervalUnit::Month, 1).default_price(),
    )
    .await
    .unwrap();
    subs.set_plan_feature("seats", "students", PlanFeature::limit(20))
        .await
        .unwrap();
}

/// A tenant subscriber.
pub fn tenant(id: i64) -> subscriptions::Subscriber {
    subscriptions::Subscriber::new("tenant", id)
}

/// The audit trail event names of a subscriber, oldest first.
pub async fn trail(subs: &Subscriptions, subscriber: &subscriptions::Subscriber) -> Vec<String> {
    let mut entries = subs.audit(subscriber).await.unwrap();
    entries.sort_by_key(|e| e.id);
    entries.into_iter().map(|e| e.event).collect()
}

/// Applications with laravel-rust-tenants on every backend: a fresh central database, an isolation
/// mode (`none`: one shared database, `database`: a database per tenant), the subscription and
/// settings tables migrated centrally and (with a database per tenant) into every tenant's
/// database, and the provider registered with the given settings providers.
#[cfg(feature = "tenancy")]
pub mod tenancy_app {
    use futures::FutureExt as _;
    use laravel::Application;
    use subscriptions::provider::SubscriptionsServiceProvider;
    use tenancy::{Tenancy, TenancyConfig, TenancyServiceProvider, Tenant};

    use super::{Backend, mysql_url, server_url};

    fn url(backend: Backend, database: &str) -> String {
        match backend {
            Backend::Sqlite => {
                let dir = std::env::temp_dir()
                    .join(format!("lrs_tenancy_{}", tenancy::testing::run_id()));
                std::fs::create_dir_all(&dir).unwrap();
                format!("sqlite://{}/{database}.sqlite?mode=rwc", dir.display())
            }
            Backend::Postgres => format!("{}/{database}", server_url()),
            Backend::Mysql => format!("{}/{database}", mysql_url().unwrap()),
        }
    }

    /// The tenant migrations: the subscription tables and the settings table.
    pub fn tenant_migrations() -> laravel::db::Migrations {
        let mut migrations = subscriptions::migrations::tenant();
        migrations.add(subscriptions::migrations::settings_table());
        migrations
    }

    /// Run `test` in an application on `backend` with `isolation`; `provider` customizes the
    /// subscriptions provider (its settings providers); `tenant_migrations` replaces the tenant
    /// migrations (database isolation).
    pub async fn run<F, Fut>(
        backend: Backend,
        isolation: &str,
        label: &str,
        provider: fn(SubscriptionsServiceProvider) -> SubscriptionsServiceProvider,
        tenant_migrations: Option<fn() -> laravel::db::Migrations>,
        test: F,
    ) where
        F: FnOnce(Tenancy) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        eprintln!("{label}: {backend:?}, TENANCY_ISOLATION={isolation}");
        let label = format!("{label}_{}", backend.connection());
        let central = tenancy::testing::database_name(&label);
        let per_tenant = isolation != "none";
        let app = Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_env("DB_CONNECTION", backend.connection())
            .with_env("DATABASE_URL", url(backend, &central))
            .with_env("CACHE_STORE", "memory")
            .with_env("QUEUE_CONNECTION", "sync")
            .with_env("SESSION_DRIVER", "memory")
            .with_env("TENANCY_ISOLATION", isolation)
            .with_env("TENANCY_CENTRAL_DOMAINS", "central.test")
            .with_config({
                let label = label.clone();
                move |config, _| {
                    tenancy::testing::configure(config.section_mut::<TenancyConfig>(), &label);
                    config.set(super::config());
                }
            })
            .with_providers(move |providers| {
                providers.add(TenancyServiceProvider::new().bootstrappers(move |builder| {
                    let builder = builder.default_bootstrappers();
                    if per_tenant {
                        builder.tenant_migrations(
                            tenant_migrations.map_or_else(self::tenant_migrations, |make| make()),
                        )
                    } else {
                        builder
                    }
                }));
                providers.add(provider(
                    SubscriptionsServiceProvider::new().without_migrations(),
                ));
            })
            .create();
        app.freeze_second();
        let outcome = app
            .scope(async || {
                let tenancy = Tenancy::current_instance().await.unwrap();
                let admin = tenancy.admin();
                admin.drop_database(&central).await.unwrap();
                admin.create_database(&central).await.unwrap();
                let mut migrations = tenancy::migrations::central();
                migrations.add(subscriptions::migrations::central());
                migrations.add(subscriptions::migrations::settings_table());
                tenancy::testing::fresh_central(&tenancy, &migrations)
                    .await
                    .unwrap();
                let outcome = std::panic::AssertUnwindSafe(test(tenancy.clone()))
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
            eprintln!("the test failed on {backend:?} with TENANCY_ISOLATION={isolation}");
            std::panic::resume_unwind(panic);
        }
    }

    /// Provision a tenant with a fresh id.
    pub async fn provision(tenancy: &Tenancy) -> Tenant {
        tenancy::provision::Provisioner::new(tenancy.clone())
            .provision(Tenant::new(tenancy::testing::fresh_id(
                tenancy.config().id_kind,
            )))
            .await
            .unwrap()
    }
}
