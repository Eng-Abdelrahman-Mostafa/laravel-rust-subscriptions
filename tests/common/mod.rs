//! A throwaway application and database for integration tests.
//!
//! Every test runs on SQLite (a file in a per-run temp directory) and, when a PostgreSQL server
//! is reachable, on PostgreSQL too (a fresh `lrs_<label>_<pid>_<n>` database, dropped after the
//! test). Set `SUBSCRIPTIONS_TEST_STRICT=1` to fail instead of skipping PostgreSQL, and
//! `SUBSCRIPTIONS_TEST_POSTGRES_URL` (`postgres://user:password@host:5432`) to point at a server.

#![allow(dead_code)]

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use laravel::Application;
use laravel::time::Timestamp;
use subscriptions::{Subscriptions, SubscriptionsBuilder, SubscriptionsConfig};

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A database backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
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

/// Whether PostgreSQL can be used (prints why not; panics in strict mode).
pub fn postgres_available() -> bool {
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
    let mut backends = vec![Backend::Sqlite];
    if postgres_available() {
        backends.push(Backend::Postgres);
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
        })
        .create();
    (app, database)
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
