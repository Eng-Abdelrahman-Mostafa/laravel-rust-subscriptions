# Design

How `laravel-rust-subscriptions` meets [REQUIREMENTS.md](REQUIREMENTS.md). Requirement numbers
(R*) and invariants (I*) refer to that file.

## Layers

```
            ┌──────────── http (middleware, snapshot handler, denial payloads)
            │     ┌────── commands (subscriptions:process / show / plans), provider, schedule
            ▼     ▼
        Subscriptions  (service: lifecycle, entitlements, trials, overrides, usage, billing, gates)
            │
   ┌────────┼──────────────┬──────────────┐
 Catalog   Store (SQL)    FactsCache     events + audit
   │        │
   └─ pure core: lifecycle::derive, entitlement::resolve, period math, proration, billing lines
```

The pure core has no I/O and takes `now` as an argument, so every rule is unit-tested without a
database. The service loads *facts* (rows), derives state with the pure core using
`laravel::now()` (I1, I10), and writes through the store.

## Subscribers, owners and scopes (R1, R2, R47)

- `Subscriber { kind: String, id: String }`; `AsSubscriber` turns application types into one.
- An *owner* is whose records a row is: `Owner::Central` (`tenant_id = ''`) or
  `Owner::Tenant(id)`. Every table has `tenant_id`, and every unique key starts with it, so two
  owners can use the same plan keys, invoice idempotency keys and payment references.
- A `Subscriptions` handle works in one `Scope` (`Current`, `Central`, `Tenant(id)`); `scoped`,
  `central` and `for_tenant` return a handle on the same shared state in another scope.
- Every public call runs through `Subscriptions::enter`: it resolves the owner's effective
  configuration (see Settings), puts it in a task-local for the call, and runs the body inside
  `scope.run` unless the task is already there. The body is only polled inside the scope, so the
  connections it asks for are the scope's (a tenant's database with database isolation). Nested
  calls in the same scope reuse the task-local instead of resolving again.
- `Store` holds the scope and adds `tenant_id = owner` to every `WHERE` and every `INSERT`,
  including the four hand-written statements (superseding, paging current subscriptions, feature
  trial uses, usage increments).
- `Realm` now only picks the default scope and, for `Named`, the connection:
  - `Realm::Named(name)` — that connection, whatever the scope.
  - `Realm::Default` — `Scope::Current`, on the scope's default connection.
  - `tenancy` feature: `Realm::Central` — `Scope::Central` on tenancy's central connection (a
    central-realm handle moved to a tenant uses the tenant's connection); `Realm::Tenant` —
    `Scope::Current`, refusing to run in central context (fails closed), while `.central()` and
    `.for_tenant(id)` still work.
- The cache namespace is the connection name and the owner (I8).
- Migrations: `migrations::central()` / `migrations::tenant()` (the same set) and the opt-in
  `migrations::settings_table()`. `2026_12_17_000006` adds the column and the per-owner keys;
  run in a tenant scope on a connection other than the central one, it marks the existing rows
  with the tenant id, otherwise they stay central. Table names come from
  `SubscriptionsConfig::table_prefix` (default `subs_`).

## Settings

- `SubscriptionsSettings` is `SubscriptionsConfig`; `SubscriptionsConfig::apply(&Map)` applies a
  JSON object of overrides atomically (all or nothing, an error names the key) and
  `SubscriptionsSettings::resolve(&scope)` / `resolve_with` layer the configuration, the central
  values of the `SettingsProviders` (group `subscriptions`) and the tenant's unlocked values.
- The service reads the effective configuration of the call's owner (`effective_config`) wherever
  a policy applies: trial availability and length, grace and suspension snapshotted on the
  subscription, reminder and dunning stages, auto-renew and period caps, invoice numbers, the
  timezone of period boundaries, the display locale, fallback plans and the HTTP statuses of the
  middleware. `Subscriptions::config()` stays the base configuration.
- `error_response` is synchronous (exception handlers call it), so outside a service call it uses
  the base HTTP statuses.

## Tables

| Table | Purpose |
| --- | --- |
| `subs_plan_categories` | R5 |
| `subs_plans` | R4, R7, R8, R9, R18, R52 — `key`, `family`, `version`, `is_latest`, `kind` (`plan`/`addon`), `audiences` JSON + `all_audiences`, `subscriber_types` JSON, `owner_type/owner_id` (private plan), `trial_days` nullable, `trial_scope`, `trial_end_behavior`, `grace_days` nullable, `actions` JSON |
| `subs_prices` | R6 — `interval_unit` (`day`,`week`,`month`,`year`,`one_time`,`lifetime`), `interval_count`, `currency`, `amount` (minor), `compare_at`, `label`, `is_default`, `active` |
| `subs_features` | R10, R11, R13–R16 — `key`, `kind`, `unit`, `reset_period`, `overage`, `thresholds` JSON, `display`, `upsell_plan`, `always_available`, `every_plan`, `trial_days`, `trial_uses` |
| `subs_plan_features` | R12 — `plan_id`, `feature_id`, `enabled`, `limit` (null = unlimited), overrides of reset/overage/display, `unit_price` |
| `subs_subscriptions` | R3, R23 — `subscriber_type/id`, `slot`, `current_slot` (unique with subscriber, NULL once ended: I2), `plan_id`, `price_id`, `quantity`, `status` (last persisted), `trial_ends_at`, `period_start`, `period_end` (null = lifetime), `grace_days`, `suspend_days`, `cancel_at_period_end`, `canceled_at`, `ended_at`, `paused_at`, `resumes_at`, `suspended_at` (manual), `scheduled_plan_id/price_id`, `dunning_stage`, `reminder_stage`, `ever_paid`, `comped`, `auto_renew`, `lock_version`, `metadata` |
| `subs_subscription_addons` | R9 |
| `subs_overrides` | R17 — `subscriber`, `feature_id`, `mode` (`enable`,`disable`,`add`,`set`,`unlimited`), `value`, `display`, `starts_at`, `ends_at`, `reason`, `source` |
| `subs_trials` | R19 — unique (`subscriber`, `scope`) |
| `subs_feature_trials` | R20 — unique (`subscriber`, `feature_id`), `ends_at`, `uses_limit`, `uses` |
| `subs_usage` | R30, R31 — unique (`subscriber`, `feature_id`, `period_key`), `used`, `notified` |
| `subs_usage_records` | R31 idempotency + metered ledger — unique (`subscriber`, `feature_id`, `idempotency_key`) |
| `subs_invoices` / `subs_invoice_lines` | R41, R45 — unique `idempotency_key` (`renewal:<sub>:<period_start>`), status, totals |
| `subs_payments` | R44, R45 — unique `reference` (I7) |
| `subs_events` | R27 audit trail |
| `subs_gated_items` / `subs_item_overrides` | R36–R40 |

Every table also has `tenant_id` (indexed, `''` for the central application); the unique keys
above are per owner (`(tenant_id, …)`, named `<table>_owner_uq`).

Timestamps are UTC instants (`Value::Timestamp`); amounts are `BIGINT` minor units.

## Lifecycle (R23–R28, I1, I11, I16, I17)

`lifecycle::derive(&SubscriptionRow, now) -> Derived` is the single state function:

1. `ended_at` set → `expired`.
2. manual `suspended_at` → `suspended`.
3. `paused_at` and (`resumes_at` absent or in the future) → `paused`.
4. trialing and `trial_ends_at > now` → `trialing`.
5. no `period_end` (lifetime) → `active`.
6. `now < period_end` → `active`, or `canceled` when `cancel_at_period_end`.
7. past the end: canceled, non-renewing (one-time) prices, or trials whose plan ends unpaid trials
   → `expired`; within `grace_days` → `past_due` (entitled, R24); within `suspend_days` more →
   `suspended`; after → `expired`.

Entitled states: `trialing`, `active`, `canceled`, `past_due`. `Derived` carries whole-day counts
(`days_remaining`, `trial_days_remaining`, `grace_days_remaining`, ceiling, never below 1 while
open — I11).

`subscriptions:process` loads candidate rows, derives each, and for every row whose derived state
differs from the stored one writes it one row at a time (with `lock_version`), dispatches the
transition event and an audit row. Reminder stages (`reminder_stage`, `dunning_stage`) only move
forward (I16). The same pass applies due scheduled changes, auto-renews due subscriptions, and
resumes paused ones.

Renewal start (R25): `max(period_end, now)` when early or within one period of lateness; `now`
when later than one full period or never paid.

## Entitlements (R30–R35, I3–I6, I9, I14, I15)

`entitlement::resolve(&Facts, feature_key, now) -> Grant | Denied` is the single resolver (I6):

1. unknown feature → deny `unknown_feature` (I3).
2. active `disable` override → deny `disabled`.
3. `always_available` → allow (I5).
4. sources: entitled subscriptions' plan features, add-ons × quantity, `every_plan` features,
   active feature trials, `enable`/`add`/`set`/`unlimited` overrides. Limits: any unlimited source
   → unlimited; otherwise the sum; `set` replaces.
5. nothing grants → `subscription_inactive` (a non-entitled subscription's plan would grant),
   `no_subscription`, or `not_in_plan`.
6. limited kinds compare usage for the current period: `block` + exhausted → `quota_exceeded`;
   `soft`/`allow_and_bill` → allowed with `over = true`.

The decision carries `display` (subscriber override → plan feature → feature default), `upsell`
(feature's `upsell_plan` or the cheapest plan offered to the subscriber that grants it), `trial`
availability, `limit/used/remaining/resets_at`. Display never grants access (I14).

Facts (subscriptions, plans, plan features, add-ons, overrides, trials) are cached per subscriber
and realm with serde types; usage is always read from the database (I9). Writes invalidate in a
non-failing `after_commit` style step (I8). A catalog edit bumps a catalog generation that is part
of every facts key.

Consumption (R31, I15) in one transaction:

1. optional idempotency record insert (unique) — a duplicate returns the earlier result;
2. `INSERT … ON CONFLICT DO NOTHING` the period's usage row;
3. `UPDATE usage SET used = used + n WHERE … AND used + n <= limit` for `block`; zero rows → deny;
4. thresholds crossed for the first time this period → `UsageThresholdReached` (bitmask column).

## Trials (R18–R22)

- Plan trial length: `trial_days` null → `default_trial_days` config; 0 → none; global switch.
- `subs_trials` unique (subscriber, scope) where scope is the plan's `trial_scope` or its family.
- Unpaid trial end: `trial_end_behavior` = `expire` (no grace) or `grace` (into `past_due`).
- Feature trials: once per (subscriber, feature), days and/or uses; uses are consumed atomically.

## Billing (R41–R46)

- `billing::renewal_lines(..)` (pure) builds lines: plan × quantity × periods, add-ons, overage
  `max(0, used − included) × unit_price` for `allow_and_bill`, metered totals, proration credits.
- `renew()` writes the invoice once per (subscription, period) and, with a `PaymentGateway`,
  charges it; `pay_invoice(id, reference)` is idempotent on the reference (I7) and applies the
  renewal. A zero total is paid immediately. `preview_renewal()` runs the same code without
  writing and with the same eligibility check (I4).
- Proration (R26): `credit = old_amount × remaining / period`, `charge = new_amount × remaining /
  period`, rounded half away from zero in minor units (the same rule as the money crate), so
  the result is valid in any currency's minor units with or without the `money` feature.
- A standing percentage discount (`set_discount`, stored in the subscription's metadata) adds a
  negative `discount` line to every renewal; invoices already written keep their totals.
- A payment below the invoice total is refused (it never activates anything). Voiding an open
  invoice releases its idempotency key, so the same period can be invoiced again.

## Content gating (R36–R40, I12)

`gates().access(subscriber, item_type, item_id)` → `Access { action, allowed, reason, unlocks_at,
expires_at, required_plans, upsell }`, `action` ∈ `access`, `preview`, `enroll`, `renew`,
`locked`, `coming_soon` (what a course page renders). Order: deny override →
grant override → free item → requirement (via the entitlement resolver) → drip (`drip_days` from
the subscription's start, `unlock_at`) → custom conditions (registered closures) → access until the
subscription's period end (or `access_days` after start, whichever is first).

## HTTP (R34, R35)

- `SubscriberResolver` trait; `AuthenticatedUser`, `FromRequest(closure)`, and with `tenancy`
  `CurrentTenant`.
- `RequireFeature::new("ai_grading")`, `RequireSubscription::new()`, `ConsumeFeature::new(key, n)`
  (releases the units when the response status is ≥ 400 and no idempotency key was sent; an
  `Idempotency-Key` header makes retries count once), `ResolveSubscriber` (stores the subscriber
  for later middleware and handlers without checking anything). A subscriber already stored in
  the request wins over the resolver.
- Denials: `{success: false, message, data: {code, reason, feature, display, upsell, trial, limit,
  used, remaining, requested, resets_at, lifecycle}}`; codes `FEATURE_LOCKED`, `QUOTA_EXCEEDED`,
  `SUBSCRIPTION_REQUIRED`, `SUBSCRIPTION_INACTIVE`, `SUBSCRIBER_UNKNOWN`; statuses configurable,
  defaults 403 / 429 / 403 / 423 / 401. Never 402.
- `snapshot_handler` returns the snapshot of the request's subscriber.
- `usage_history(subscriber)` lists the stored usage periods; `prune_usage(days)` drops old ones.
- With `tenancy`, `process_tenants(tenant_type, dry_run)` runs the job inside every tenant.

## Events

`SubscriptionCreated`, `TrialStarted`, `TrialConverted`, `TrialEnding`, `TrialExpired`,
`SubscriptionRenewed`, `RenewalFailed`, `PlanChanged`, `PlanChangeScheduled`,
`SubscriptionCanceled`, `SubscriptionResumed`, `SubscriptionPaused`, `SubscriptionUnpaused`,
`EnteredGracePeriod`, `DunningReminder`, `RenewalReminder`, `SubscriptionSuspended`,
`SubscriptionExpired`, `SubscriptionReactivated`, `SubscriptionExtended`, `SubscriptionUpdated`
(quantity, add-ons, discount and other in-place changes), `InvoiceCreated`,
`InvoicePaid`, `UsageThresholdReached`, `FeatureTrialStarted`, `OverrideChanged`,
`PlanActionDispatched`.
All are dispatched after the write commits and also recorded in `subs_events`.
