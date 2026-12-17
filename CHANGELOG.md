# Changelog

All notable changes to this crate are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate follows
[Semantic Versioning](https://semver.org/).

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
