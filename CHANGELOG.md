# Changelog

All notable changes to this crate are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate follows
[Semantic Versioning](https://semver.org/).

## [0.3.0] - 2026-12-17

### Changed

- **Requires `laravel-rust` 0.4** (was 0.3), and with the optional features
  `laravel-rust-tenants` 0.5 (was 0.4) and `laravel-rust-moneyable` 0.2 (was 0.1). Cargo can't
  build one application against two `laravel-rust` versions, so this is a breaking release:
  applications that stay on `laravel-rust` 0.3 keep `laravel-rust-subscriptions` 0.2. The crate's
  own API and tables are unchanged.

### Upgrading from 0.2

1. In `Cargo.toml`, set `laravel-rust = "=0.4.0"` and
   `subscriptions = { package = "laravel-rust-subscriptions", version = "0.3", ... }`. If you name
   them directly, also `laravel-rust-tenants = "0.5"` and
   `money = { package = "laravel-rust-moneyable", version = "0.2" }`.
2. Work through the [Laravel Rust 0.4 upgrade guide](https://github.com/laravel/rust-framework/blob/v0.4.0/docs/upgrade.md#v0-4-0)
   for your own code. No migration is needed for this crate's tables.

## [0.2.0] - 2026-12-17

Existing data behaves differently in two common setups (see "Upgrading from 0.1.2" below), so this
is a minor-version release although no public signature changed.

### Added

- Scopes: `Scope::{Current, Central, Tenant(id)}` and `Owner`. `Subscriptions::scoped(scope)`,
  `central()`, `for_tenant(id)` and `scope()`: one process can sell the platform's plans to its
  tenants and each tenant's plans to its users, with central and tenant handles side by side.
  Every statement filters and writes `tenant_id`, runs inside the scope and caches under the
  owner. Works with one shared database and with a database (or schema) per tenant.
- Per-owner settings (`subscriptions::overrides`): `SettingsProvider`, `SettingsProviders`,
  `StaticSettings`, `EnvSettings`, `TenantDataSettings` (`tenancy`), `CachedSettings` and
  `DatabaseSettings` (a spatie/laravel-settings compatible `settings` table, central or per
  tenant, with central locks). `SubscriptionsServiceProvider::settings(provider)`,
  `SubscriptionsBuilder::settings` / `settings_providers`, `Subscriptions::settings()`,
  `SubscriptionsSettings::resolve(&scope)` and `SubscriptionsConfig::apply`. A tenant's trial,
  grace, suspension, reminder, dunning, renewal, invoice prefix, timezone, locale, fallback plan
  and HTTP status settings apply to its calls.
- `RequireFeature`, `ConsumeFeature`, `RequireSubscription` and `ResolveSubscriber` take
  `.scope(scope)`.
- Every console command takes `--scope central|current|tenant:<id>`; `subscriptions:process`
  also takes `--scope all-tenants`.
- `migrations::central()`, `migrations::tenant()` and `migrations::settings_table()`.

### Changed

- Migration `2026_12_17_000006_add_subscription_owner_columns` adds `tenant_id` to every table
  and makes the unique keys per owner. On MySQL it narrows `subscriber_type` to 100 characters in
  `subs_subscriptions`, `subs_trials`, `subs_feature_trials`, `subs_usage` and
  `subs_usage_records` (the new keys must fit in 3072 bytes); it fails if a stored type is longer.
- `Realm` only picks the default scope: `Realm::Central` defaults to `Scope::Central`,
  `Realm::Tenant` and `Realm::Default` to `Scope::Current`. A central-realm handle moved to a
  tenant (`for_tenant`) now uses the tenant's connection instead of the central one.
- The cache namespace includes the owner.

### Upgrading from 0.1.2

Run the new migration wherever the tables are (`migrate`, and `tenants:migrate` for tenant
databases). Behaviour that changes for existing data:

- **Platform plans read inside tenant requests (the common SaaS setup):** if the platform's
  subscriptions of its tenants live in the central or a shared database and you read them from
  inside tenant requests with `Realm::Default` or `Realm::Named`, those calls now run in
  `Scope::Current`, which inside a tenant means that tenant's records, so every tenant reads as
  unsubscribed. Set `SUBSCRIPTIONS_REALM=central` (`Realm::Central` defaults to
  `Scope::Central`), or use `subs.central()` and `.scope(Scope::Central)` on the middleware.
- **One shared database holding tenants' own records:** the migration can't tell whose a row
  was, so every existing row becomes central. Move a tenant's rows with
  `UPDATE subs_<table> SET tenant_id = '<id>' WHERE …` for each table.
- **A database per tenant:** `tenants:migrate` marks each tenant's existing rows as its own;
  nothing else to do.
- `subscriptions:process` without options only processes central records; schedule
  `subscriptions:process --tenants` for tenant records.
- `error_response` (called from exception handlers, outside a service call) uses the base HTTP
  statuses, not a tenant's.

## [0.1.2] - 2026-12-17

### Fixed

- The migrations run on MySQL. The `item_overrides` lookup index covered four 255-character
  columns, more than MySQL's 3072-byte index limit with utf8mb4, so the content-gating migration
  failed there. Its `subscriber_type` and `item_type` columns are now 100 characters (fresh
  installs; PostgreSQL and SQLite databases that already ran it keep their columns).
- Racing `consume`, `try_consume`, `release` and `set_usage` calls no longer fail on MySQL with
  "Deadlock found when trying to get lock". The usage write runs again from the start when the
  database cancels it for a deadlock, a serialization failure or a lock wait timeout (up to 10
  attempts; inside an outer transaction it still runs once).
- Module documentation examples that showed `route.middleware(..).post(..)`, which the router
  doesn't offer, now use `.group(..)`.

### Changed

- Every test also runs on MySQL when built with the `mysql` feature and given
  `SUBSCRIPTIONS_TEST_MYSQL_URL`; CI runs a MySQL 8.4 service and the `mysql` feature build.
  Without the `sqlite` feature, the tests skip SQLite instead of failing.
- Every README and module documentation example is compiled as a doctest.

## [0.1.1] - 2026-12-17

### Changed

- Documentation only: a cover image and a Support section at the top of the README, and Gumroad
  links on the repository's Sponsor button.

## [0.1.0] - 2026-12-17

### Added

- Polymorphic subscribers (`Subscriber`, `AsSubscriber`) and slots: one current subscription per
  subscriber and slot.
- A database catalog:
  - categories, plans and add-ons, with prices per interval and currency, compare-at prices and
    lifetime prices;
  - visibility by subscriber type, audience, unlisted and private plans;
  - plan versions with grandfathering;
  - fallback plans per subscriber type.
- A feature registry with `boolean`, `limit`, `consumable` and `metered` kinds:
  - reset periods;
  - the overage rules `block`, `soft` and `allow_and_bill`;
  - usage thresholds;
  - the display policies `hidden`, `locked_teaser` and `visible_disabled`;
  - always-available and every-plan features.
- Entitlements:
  - `check`, `can`, `remaining`, `usage` and `usage_history`;
  - atomic, idempotent `consume`, `try_consume`, `release` and `set_usage`;
  - meters;
  - per-subscriber overrides (`enable`, `disable`, `add`, `set`, `unlimited`, time-boxed);
  - upsell suggestions and the frontend snapshot.
- Trials:
  - plan trials, once per subscriber and trial scope, converted in place by payment;
  - feature trials by days and/or uses.
- The lifecycle `trialing → active → past_due (grace) → suspended → expired`, derived from dates,
  with:
  - cancel, resume, pause, unpause, suspend, unsuspend and extend;
  - plan changes now (prorated) or at the period end;
  - quantities, add-ons and standing discounts.
- Billing:
  - renewal invoices with plan, add-on, proration, overage, metered and discount lines;
  - previews, idempotent renewals and payments, and voiding;
  - a `PaymentGateway` trait (closures accepted) with paid, pending and failed outcomes;
  - an append-only ledger.
- The scheduled job `process`:
  - resumes pauses, applies scheduled changes, renews comped subscriptions and auto-renews;
  - persists status changes;
  - sends trial, renewal and dunning reminders once per stage;
  - supports a dry run.
- Content gating for any item type:
  - plan, slot or feature requirements;
  - free previews, drip, scheduled release and access windows;
  - per-subscriber grants and locks, and named custom conditions;
  - Course-page actions (`access`, `preview`, `enroll`, `renew`, `locked`, `coming_soon`).
- Plan actions on activation: `grant_feature`, `grant_item` and `dispatch`.
- Events for every lifecycle, billing and entitlement change, dispatched after the commit and
  recorded in an audit trail.
- HTTP:
  - the middleware `RequireFeature`, `ConsumeFeature`, `RequireSubscription` and
    `ResolveSubscriber`, with structured denials (`FEATURE_LOCKED`, `QUOTA_EXCEEDED`,
    `SUBSCRIPTION_REQUIRED`, `SUBSCRIPTION_INACTIVE`, `SUBSCRIBER_UNKNOWN`);
  - the `snapshot_handler` endpoint.
- Console commands: `subscriptions:process`, `subscriptions:show`, `subscriptions:plans` and
  `subscriptions:prune-usage`.
- `SubscriptionsServiceProvider`, migrations for PostgreSQL, SQLite and MySQL, and configuration
  from the environment.
- `tenancy` feature:
  - tenants as subscribers, with tenant types as audiences;
  - central and tenant realms;
  - `process_tenants`;
  - a `CurrentTenant` resolver.
- `money` feature: currency validation, plus `Money`-typed prices and invoices, conversion and
  formatting.
