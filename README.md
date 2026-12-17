<p align="center">
  <img src="https://raw.githubusercontent.com/Eng-Abdelrahman-Mostafa/laravel-rust-subscriptions/main/assets/cover.png" alt="laravel-rust-subscriptions cover" width="640">
</p>

# laravel-rust-subscriptions

[![crates.io](https://img.shields.io/crates/v/laravel-rust-subscriptions.svg)](https://crates.io/crates/laravel-rust-subscriptions)
[![docs.rs](https://img.shields.io/docsrs/laravel-rust-subscriptions)](https://docs.rs/laravel-rust-subscriptions)
[![CI](https://github.com/Eng-Abdelrahman-Mostafa/laravel-rust-subscriptions/actions/workflows/ci.yml/badge.svg)](https://github.com/Eng-Abdelrahman-Mostafa/laravel-rust-subscriptions/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Support

laravel-rust-subscriptions is free and MIT-licensed. If it saves you time, you can support its development:

<p>
  <a href="https://mostafawave675.gumroad.com/l/rpveec"><img alt="One-time support on Gumroad" src="https://img.shields.io/badge/One--time_support-Pay_what_you_want-ff90e8?style=for-the-badge&logo=gumroad&logoColor=black"></a>
  <a href="https://mostafawave675.gumroad.com/l/isrfm"><img alt="Monthly sponsorship on Gumroad" src="https://img.shields.io/badge/Monthly_sponsor-From_%245%2Fmonth-ff90e8?style=for-the-badge&logo=gumroad&logoColor=black"></a>
</p>

- [One-time contribution](https://mostafawave675.gumroad.com/l/rpveec): pay what you want.
- [Monthly sponsorship](https://mostafawave675.gumroad.com/l/isrfm): Supporter $5, Backer $15 or Sponsor $50 a month.

## Overview

Plans, quotas, feature gating, trials, billing and content access for
[Laravel Rust](https://crates.io/crates/laravel-rust) applications.

`subscriptions` answers three questions for any subscriber (a tenant, a user, a student, a team):

1. **What may it do?** Features are defined in the database. Each is a boolean switch, a limit, a
   consumable counter or a metered value, with its own reset period and overage rule. Plans,
   add-ons, overrides and trials grant features. One resolver decides for every caller:
   middleware, the frontend snapshot, content gates and commands.
2. **What should it see?** Each feature has a display policy. `hidden` features are not shown.
   `locked_teaser` features are shown with a lock and an upsell to the plan that unlocks them.
   `visible_disabled` features are shown greyed out. Showing a feature never grants it.
3. **What does it owe?** Subscriptions move through trial, active, grace (`past_due`), suspension
   and expiry. Renewals write invoices, a payment gateway trait charges them, and a scheduled job
   sends reminders once per stage.

Nothing assumes tenants or SaaS. Subscriber types are plain strings, and plans can be scoped to
types and audiences. Slots let one subscriber hold several subscriptions, so the same crate sells
platform plans to tenants and course subscriptions to students. It also gates items inside a
course: drip, scheduled release, per-item grants and custom conditions.

Main points:

- Fails closed. Unknown features, missing subscriptions and unknown conditions deny.
- Consumption is atomic. One conditional `UPDATE` checks and increments, so racing requests never
  exceed a `block` limit. Idempotency keys make retries count once.
- State comes from dates. A subscription whose period ended is not entitled, even if the job
  hasn't run yet.
- Events and cache invalidation run after the commit. A payment gateway is never called inside a
  transaction.
- Supports PostgreSQL, SQLite and MySQL.
- Optional integrations with `laravel-rust-tenants` (tenants as subscribers, tenant types as
  audiences, central and per-tenant realms) and with [`laravel-rust-moneyable`](https://crates.io/crates/laravel-rust-moneyable) (currencies and
  `Money`-typed prices and invoices).

## Install

```toml
[dependencies]
laravel-rust = "=0.4.0"
# The library is named `subscriptions`; the rename keeps `use subscriptions::...` explicit.
subscriptions = { package = "laravel-rust-subscriptions", version = "0.3", features = ["postgres"] }
```

| Feature | What it adds |
| --- | --- |
| `postgres` (default), `sqlite`, `mysql` | Database drivers |
| `tenancy` | `laravel-rust-tenants` 0.5: tenants as subscribers, realms, `process_tenants` |
| `money` | `laravel-rust-moneyable` 0.2: currency validation and `Money`-typed prices and invoices |

Register the provider. It adds the service, the migrations and the console commands:

```rust,no_run
use subscriptions::provider::SubscriptionsServiceProvider;
# use subscriptions::model::Invoice;
# use subscriptions::period::Window;
# use subscriptions::{ChargeOutcome, Subscriber};
# struct MyGateway;
# impl MyGateway { fn new() -> Self { MyGateway } }
# #[async_trait::async_trait]
# impl subscriptions::service::PaymentGateway for MyGateway {
#     async fn charge(&self, _: &Invoice) -> subscriptions::Result<ChargeOutcome> {
#         Ok(ChargeOutcome::Pending { url: None })
#     }
# }
# struct ActiveStudents;
# #[async_trait::async_trait]
# impl subscriptions::service::Meter for ActiveStudents {
#     async fn measure(&self, _: &Subscriber, _: &Window) -> subscriptions::Result<i64> { Ok(0) }
# }

laravel::Application::configure()
    .with_providers(|providers| {
        providers.add(SubscriptionsServiceProvider::new().configure(|builder| {
            builder
                .gateway(MyGateway::new())
                .meter("active_students", ActiveStudents)
        }));
    })
#   ;
```

Then run `migrate`. The tables are prefixed `subs_` by default.

Schedule the job in your application. The package doesn't schedule anything by itself:

```rust,no_run
# laravel::Application::configure().with_schedule(|schedule, _| {
schedule.command("subscriptions:process").hourly();
# });
```

### Configuration

`SubscriptionsConfig::from_env` reads these environment variables:

| Variable | Default | Meaning |
| --- | --- | --- |
| `SUBSCRIPTIONS_REALM` | `default` | Where the tables live: `default`, `central` or `tenant` (with `tenancy`), or a connection name |
| `SUBSCRIPTIONS_CONNECTION` | | A named connection (same as `SUBSCRIPTIONS_REALM=<name>`) |
| `SUBSCRIPTIONS_TABLE_PREFIX` | `subs_` | Table prefix |
| `SUBSCRIPTIONS_TIMEZONE` | `UTC` | The timezone that day and month boundaries are computed in |
| `SUBSCRIPTIONS_TRIALS` | `true` | The global switch for trials |
| `SUBSCRIPTIONS_TRIAL_DAYS` | `0` | Trial length for plans that don't set one |
| `SUBSCRIPTIONS_GRACE_DAYS` | `5` | Days in `past_due` before suspension |
| `SUBSCRIPTIONS_SUSPEND_DAYS` | `30` | Days suspended before expiry |
| `SUBSCRIPTIONS_CACHE`, `_CACHE_STORE`, `_CACHE_TTL` | on, default store, 300 s | Caching of the catalog and of entitlement facts |

Other settings are fields of `SubscriptionsConfig`, which you set in code (most of them can also be
set per tenant: see [Per-tenant settings](#per-tenant-settings)):

- reminder days: `renewal_reminder_days` `[7, 3, 1]`, `trial_reminder_days` `[3, 1]`,
  `dunning_days` `[0, 3]`
- `fallback_plans` per subscriber type
- `auto_renew`
- `max_periods` (36)
- `invoice_prefix` (`SUB-`)
- the HTTP statuses

## Quick start

```rust,no_run
use subscriptions::model::*;
use subscriptions::subscribing::{PaymentDetails, SubscribeOptions};
use subscriptions::{Subscriber, Subscriptions};

# async fn example() -> subscriptions::Result<()> {
let subs = Subscriptions::current().await?;

// Features.
subs.define_feature(Feature::new("students", FeatureKind::Limit)).await?;
subs.define_feature(
    Feature::new("reports", FeatureKind::Boolean)
        .display(Display::LockedTeaser)
        .upsell("pro"),
).await?;

// A plan with a price, a trial and features.
subs.create_plan(Plan::new("pro").for_types(["tenant"]).all_audiences().trial_days(14)).await?;
subs.add_price("pro", Price::recurring(100_000, "EGP", IntervalUnit::Month, 1).default_price()).await?;
subs.set_plan_feature("pro", "students", PlanFeature::limit(500)).await?;
subs.set_plan_feature("pro", "reports", PlanFeature::enabled()).await?;

// Subscribe (starts the 14-day trial), then check.
let tenant = Subscriber::new("tenant", 42);
subs.subscribe(&tenant, "pro", SubscribeOptions::new()).await?;
assert!(subs.can(&tenant, "reports").await);
assert_eq!(subs.remaining(&tenant, "students").await?, Some(500));

// Later: the payment webhook converts the trial in place (idempotent on the reference).
subs.subscribe(&tenant, "pro", SubscribeOptions::new().paid(PaymentDetails::new("txn_123"))).await?;
# Ok(())
# }
```

## Features

### Subscribers

A subscriber is `(type, id)`. Implement `AsSubscriber` for your own models:

```rust,no_run
# struct Student { id: i64 }
impl subscriptions::AsSubscriber for Student {
    fn subscriber(&self) -> subscriptions::Subscriber {
        subscriptions::Subscriber::new("student", self.id)
    }
}
```

With the `tenancy` feature, `tenancy::Tenant` already implements it as `("tenant", id)`, and
`integrations::tenancy::current_tenant()` returns the tenant the request runs in.

### The catalog: categories, plans, prices, versions and add-ons

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
# let subscription_id = 1;
let schools = subs.save_category(Category::new("schools").name("en", "Schools").icon("school")).await?;

subs.create_plan(
    Plan::new("school")
        .name("en", "School").name("ar", "مدرسة")
        .category(schools.id)
        .for_types(["tenant"])          // which subscriber types may hold it
        .audiences(["school"])          // which audiences see it (an empty list offers it to no one)
        .featured()
        .trial_days(14)
        .shared_trial("platform")       // one trial across every plan of this scope
        .grace_days(7),                 // overrides the global grace period
).await?;

// Several prices per plan: intervals and currencies, with an optional compare-at "was" price.
subs.add_price("school", Price::recurring(70_000, "EGP", IntervalUnit::Month, 1).default_price()).await?;
subs.add_price("school", Price::recurring(700_000, "EGP", IntervalUnit::Year, 1).compare_at(840_000)).await?;
subs.add_price("school", Price::recurring(2_500, "USD", IntervalUnit::Month, 1)).await?;
subs.add_price("lifetime-pack", Price::lifetime(1_000_000, "EGP")).await?;

// Visibility: unlisted plans are sold by direct link; private plans go to named subscribers only.
subs.create_plan(Plan::new("partner").for_types(["tenant"]).all_audiences().unlisted()).await?;
subs.create_plan(Plan::new("acme").for_types(["tenant"]).private_to(Subscriber::new("tenant", 7))).await?;

// Versions and grandfathering: a copy keyed `school@2` with the same prices and features; edit it,
// then only it is offered. Existing subscribers keep v1 until moved with change_plan.
let v2 = subs.publish_version("school").await?;
subs.set_plan_feature(&v2.key, "students", PlanFeature::limit(800)).await?;

// Add-ons are plans too, bought on top of a subscription; their features are multiplied by quantity.
subs.create_plan(Plan::new("seats").addon().for_types(["tenant"]).all_audiences()).await?;
subs.set_plan_feature("seats", "students", PlanFeature::limit(50)).await?;
subs.add_addon(subscription_id, "seats", 3).await?;      // +150 students

// What a subscriber can buy, with prices and feature lists for a pricing page.
let offers = subs.offers(&tenant, false).await?;
# Ok(())
# }
```

To decide audiences yourself, register an `AudienceResolver` with `builder.audiences(..)`. With
`tenancy`, a tenant's `tenant_type` is its audience by default.

### Features: kinds, resets, overage and thresholds

| Kind | Meaning | Example |
| --- | --- | --- |
| `Boolean` | On or off | `reports` |
| `Limit` | A ceiling on a count the application owns (`set_usage` or a meter) | `students` |
| `Consumable` | A counter that `consume` increments and that resets | `ai_credits` monthly |
| `Metered` | Usage that is recorded and billed, with no ceiling | `storage` GB |

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
subs.define_feature(
    Feature::new("ai_credits", FeatureKind::Consumable)
        .reset(ResetPeriod::Monthly)        // never, daily, weekly, monthly, yearly, billing_cycle
        .overage(Overage::Block)            // block, soft (allow and flag), allow_and_bill
        .thresholds([80, 100])              // UsageThresholdReached, once per period each
        .display(Display::VisibleDisabled)
        .trial_uses(3),                     // a feature trial of three uses
).await?;
subs.define_feature(Feature::new("support", FeatureKind::Boolean).always_available()).await?; // every state, even expired
subs.define_feature(Feature::new("profile", FeatureKind::Boolean).every_plan()).await?;       // any entitled plan

// The plan decides the amount, and may override the reset period, overage rule, display and unit price.
subs.set_plan_feature("pro", "ai_credits",
    PlanFeature::limit(1_000).overage(Overage::AllowAndBill).unit_price(5)).await?;
subs.set_plan_feature("basic", "reports", PlanFeature::disabled().display(Display::LockedTeaser)).await?;
# Ok(())
# }
```

Limits from several sources add up: subscriptions in other slots, add-ons multiplied by their
quantity, overrides and trials. An unlimited source makes the total unlimited, and a `set`
override replaces the total.

### Checking and consuming

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
subs.can(&tenant, "reports").await;                     // bool; denies on any error
subs.remaining(&tenant, "students").await?;             // None = unlimited, Some(0) = not entitled
let decision = subs.check(&tenant, "ai_credits").await?;
// decision.allowed, reason, source, limit, used, remaining, resets_at, over, display, visible,
// upsell (the plan to buy), trial (an available feature trial), on_trial

subs.check_amount(&tenant, "students", 25).await?;      // room for 25 more?
subs.consume(&tenant, "ai_credits", 10, Some("job-981")).await?;   // atomic; QuotaExceeded error
let d = subs.try_consume(&tenant, "ai_credits", 10, None).await?;  // returns a Decision instead
subs.release(&tenant, "ai_credits", 10).await?;         // give units back (never below zero)
subs.set_usage(&tenant, "students", 312).await?;        // limit features the application counts
subs.usage(&tenant, "ai_credits").await?;
subs.usage_history(&tenant).await?;                     // (feature, period, used)
# Ok(())
# }
```

A **meter** measures a value the application already owns, for limit checks and metered billing.
For example, active students are those who watched 5 hours, paid or attended:

```rust,no_run
# use subscriptions::Subscriber;
# use subscriptions::period::Window;
# use laravel::time::Timestamp;
# async fn active_students(_: &Subscriber, _: Option<Timestamp>, _: Option<Timestamp>) -> subscriptions::Result<i64> { Ok(0) }
# fn register(builder: subscriptions::SubscriptionsBuilder) -> subscriptions::SubscriptionsBuilder {
builder.meter("students", |subscriber: Subscriber, window: Window| async move {
    active_students(&subscriber, window.start, window.end).await
})
# }
```

### Overrides (per-subscriber grants)

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
use subscriptions::entitlements::OverrideGrant;

subs.grant(&tenant, "reports", OverrideGrant::enable().for_days(14).reason("pilot")).await?;
subs.grant(&tenant, "students", OverrideGrant::add(100)).await?;     // +100 on top of the plan
subs.grant(&tenant, "students", OverrideGrant::set(20)).await?;      // exactly 20
subs.grant(&tenant, "ai_credits", OverrideGrant::unlimited()).await?;
let off = subs.grant(&tenant, "exports", OverrideGrant::disable()).await?;  // wins over everything
subs.revoke(&tenant, off.id).await?;
subs.overrides(&tenant).await?;
# Ok(())
# }
```

Overrides invalidate the subscriber's cached facts after the write commits.

### Trials

- **Plan trials.** `Plan::trial_days(n)` (0 means none; `None` uses the configured default).
  There is one trial per subscriber and trial scope, which is the plan family or a
  `shared_trial` scope. `SubscribeOptions::trial(TrialChoice::Skip | Require | Auto)` controls
  it. Paying converts the trial in place. An unpaid trial end either expires at once or enters
  grace (`Plan::trial_end(TrialEndBehavior::Grace)`).
- **Feature trials.** `Feature::trial_days(n)` and/or `trial_uses(n)`, once per subscriber and
  feature. Denied decisions advertise them (`decision.trial.available`).

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
subs.start_feature_trial(&tenant, "ai_grading").await?;
# Ok(())
# }
```

### Lifecycle

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
# use subscriptions::subscribing::{ChangeOptions, PaymentDetails, SubscribeOptions};
# let (id, price_id) = (1, 1);
# let resume_at = laravel::now().timestamp();
let s = subs.subscribe(&tenant, "pro", SubscribeOptions::new()
    .price(price_id).currency("USD").quantity(5).slot("default")
    .paid(PaymentDetails::new("txn_1").method("card"))     // or .charge() through the gateway, .comped()
    .actor("admin:3")).await?;

subs.change_plan(id, "enterprise", ChangeOptions::now()).await?;        // prorated credit and charge
subs.change_plan(id, "basic", ChangeOptions::at_period_end()).await?;   // scheduled downgrade
subs.cancel(id, false, Some("too expensive")).await?;   // at the period end; `true` cancels now
subs.resume(id).await?;
subs.pause(id, Some(resume_at)).await?;   subs.unpause(id).await?;     // the period end moves
subs.suspend(id, Some("abuse")).await?;   subs.unsuspend(id).await?;
subs.extend(id, 10, Some("goodwill")).await?;
subs.set_quantity(id, 8).await?;
subs.ensure_subscription(&tenant).await?;               // materialize the fallback plan
# Ok(())
# }
```

States: `trialing`, `active`, `canceled` (until the period end), `past_due` (grace), `suspended`,
`paused` and `expired`. They are derived from the stored dates at read time. The status column is
only a cache that the job persists. `subscription.state` carries whole-day counters
(`days_remaining`, `trial_days_remaining`, `grace_days_remaining`).

There is one current subscription per subscriber and slot, enforced by a unique key. Use slots
for per-course subscriptions: `.slot("course:7")`.

### The scheduled job

`subscriptions:process`, or `subs.process(dry_run)`, does the following for each subscription:

1. Resumes finished pauses.
2. Applies scheduled changes to free or comped plans.
3. Renews comped subscriptions.
4. Writes one renewal invoice per period, and charges it when a gateway is registered.
5. Persists status changes and emits `TrialExpired`, `EnteredGracePeriod`, `SubscriptionSuspended`
   and `SubscriptionExpired`.
6. Sends trial, renewal and dunning reminders once per stage. Stages only move forward.

With `--dry-run` it reports what it would do and writes nothing. With `tenancy`,
`subscriptions:process --tenants [--type school]`, or `subs.process_tenants(..)`, runs the job
inside every tenant.

### Billing

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
# use subscriptions::subscribing::PaymentDetails;
# let (id, invoice_id) = (1, 1);
let preview = subs.preview_renewal(id, 3).await?;   // same lines and eligibility, nothing written
let renewal = subs.renew(id, 3, true).await?;       // one invoice per period; `true` charges it
subs.pay_invoice(renewal.invoice.id, PaymentDetails::new("webhook-77")).await?; // idempotent
subs.void_invoice(invoice_id).await?;               // the period can then be invoiced again
subs.set_discount(id, Some(10), Some("Partner")).await?;  // a standing 10 % discount line
subs.invoices(&tenant).await?;   subs.payments(invoice_id).await?;
# Ok(())
# }
```

Invoice lines are `plan`, `addon`, `proration`, `overage` (`allow_and_bill` usage over the limit
× unit price), `metered`, `discount` and `adjustment`. Amounts are in minor units, and the lines
sum exactly to the total. Invoices and payments are append-only, and comped subscriptions are
never marked as paid. A payment below the total is refused.

The payment gateway is a trait, so any provider fits (EgyPay, Paymob, Stripe). A closure works
too:

```rust,no_run
# use subscriptions::ChargeOutcome;
# use subscriptions::model::Invoice;
# async fn create_payment(_: i64, _: &str, _: &str) -> subscriptions::Result<String> { Ok(String::new()) }
# fn register(builder: subscriptions::SubscriptionsBuilder) -> subscriptions::SubscriptionsBuilder {
builder.gateway(|invoice: Invoice| async move {
    // Start a payment with your provider (egypay, Paymob, Stripe) and send the payer to it.
    let link = create_payment(invoice.total, &invoice.currency, &invoice.number).await?;
    Ok(ChargeOutcome::Pending { url: Some(link) })    // or Paid { reference, method } / Failed { message }
})
# }
```

### Content gating (courses, lessons, anything)

```rust,no_run
# use subscriptions::model::*;
# use subscriptions::Subscriber;
# async fn example(subs: subscriptions::Subscriptions) -> subscriptions::Result<()> {
# let tenant = Subscriber::new("tenant", 1);
# let student = Subscriber::new("student", 1);
# let (release, until) = (laravel::now().timestamp(), laravel::now().timestamp());
use subscriptions::model::{GatedItem, Requirement};

subs.gate(GatedItem::new("course", 7, Requirement::plans(["course-7"]))).await?;
subs.gate(GatedItem::new("lesson", 71, Requirement::plans(["course-7"])).free_preview()).await?;
subs.gate(GatedItem::new("lesson", 72, Requirement::plans(["course-7"])).drip_days(7)).await?;
subs.gate(GatedItem::new("lesson", 74, Requirement::plans(["course-7"])).access_days(30)).await?;
subs.gate(GatedItem::new("exam", 73, Requirement::feature("exams"))).await?;
subs.gate(GatedItem::new("lesson", 80, Requirement::Free).unlock_at(release)).await?;
subs.gate(GatedItem::new("lesson", 81, Requirement::any()).condition("finished_previous")).await?;

let access = subs.access(&student, "lesson", "72").await?;
// access.action: access | preview | enroll | renew | locked | coming_soon
// plus allowed, reason, unlocks_at, expires_at, required_plans, upsell

subs.grant_item(&student, "course", "7", Some(until), Some("scholarship")).await?;
subs.lock_item(&student, "lesson", "81", None, Some("cheating")).await?;
subs.clear_item_overrides(&student, "lesson", "81").await?;
# Ok(())
# }
```

Conditions are closures registered by name with `builder.condition(name, ..)`. They return
`None` to allow, or `Some(reason)` to lock. Unknown conditions lock. Access follows the
subscription's current period, so a renewal extends it.

Plans can run a closed set of **actions** once on activation: `PlanAction::GrantItem`,
`GrantFeature` and `Dispatch`. `Dispatch` is a named event that your listener handles, such as
sending a welcome pack.

### HTTP middleware and the snapshot endpoint

```rust,no_run
use subscriptions::http::*;

# laravel::Application::configure().with_routing(|routing, _| { routing.routes(|route| {
route.middleware(RequireFeature::new("reports")).group(|route| { /* … */ });
route.middleware(RequireFeature::new("students").amount(25)).group(|route| { /* imports */ });
route.middleware(ConsumeFeature::new("ai_credits", 1)).group(|route| { /* AI calls */ });
route.middleware(RequireSubscription::new().plans(["pro", "enterprise"])).group(|route| { /* … */ });
route.middleware(ResolveSubscriber::new()).group(|route| {
    route.get("/api/entitlements", snapshot_handler);
});
# }); });
```

By default the subscriber is the signed-in user as `("user", id)`. This needs the application's
session guard (`with_auth`) and a route in the `web` group; without one the request fails with a
500 configuration error rather than a denial. You can change the subscriber:

- `.users("student")` keeps the signed-in user but changes the type.
- `.resolver(FromRequest(|request| ..))` reads the subscriber from the request.
- With `tenancy`, `.resolver(CurrentTenant)` uses the tenant the request runs in.

A subscriber stored in the request by an earlier middleware takes priority.

`ConsumeFeature` gives the units back when the response status is 400 or above. When the request
sends an `Idempotency-Key` header, retries count once.

Denials share one envelope:

```json
{ "success": false, "message": "…",
  "data": { "code": "QUOTA_EXCEEDED", "reason": "quota_exceeded", "feature": "ai_credits",
            "limit": 50, "used": 50, "remaining": 0, "requested": 1, "resets_at": "…",
            "display": "visible_disabled", "upsell": { "family": "pro", "amount": 100000, … },
            "trial": { "available": false, … }, "lifecycle": { "status": "active", … } } }
```

| Code | Status | When |
| --- | --- | --- |
| `FEATURE_LOCKED` | 403 | The plan doesn't include the feature, or it is disabled |
| `QUOTA_EXCEEDED` | 429 | The limit is used up |
| `SUBSCRIPTION_REQUIRED` | 403 | No subscription, or not one of the required plans |
| `SUBSCRIPTION_INACTIVE` | 423 | Suspended, paused, or past its grace period |
| `SUBSCRIBER_UNKNOWN` | 401 | No subscriber could be resolved |

The statuses are configurable, and a denial is never a 402. To turn package errors such as
`QuotaExceeded` from `consume` into the same envelope inside your handlers, use
`error_response(&service, &error)`.

The snapshot (`subs.snapshot(&subscriber)`) lists the subscriptions, the lifecycle, a decision
for every visible feature (locked teasers included, hidden features omitted), `enabled_features`
and a `feature_map` for the frontend.

### Events and audit trail

The package emits these events after the write commits:

- `SubscriptionCreated`, `TrialStarted`, `TrialConverted`, `TrialEnding`, `TrialExpired`
- `SubscriptionRenewed`, `RenewalFailed`, `PlanChanged`, `PlanChangeScheduled`
- `SubscriptionCanceled`, `SubscriptionResumed`, `SubscriptionPaused`, `SubscriptionUnpaused`
- `EnteredGracePeriod`, `DunningReminder`, `RenewalReminder`
- `SubscriptionSuspended`, `SubscriptionExpired`, `SubscriptionReactivated`,
  `SubscriptionExtended`, `SubscriptionUpdated`
- `InvoiceCreated`, `InvoicePaid`
- `UsageThresholdReached`, `FeatureTrialStarted`, `OverrideChanged`, `PlanActionDispatched`

All of them arrive as `SubscriptionEvent`:

```rust,no_run
# async fn notify_admins(_: &subscriptions::events::SubscriptionEvent) {}
# laravel::Application::configure()
.with_events(|events, _| {
    events.listen(async |event: laravel::event::Event<subscriptions::events::SubscriptionEvent>| {
        // event.kind, event.subscriber, event.subscription_id, event.from / event.to, event.data
        notify_admins(&event).await;
    });
})
# ;
```

Every event is also written to the audit trail: `subs.audit(&subscriber)` and
`subs.history(&subscriber)`.

### Console commands

| Command | What it does |
| --- | --- |
| `subscriptions:process [--dry-run] [--tenants [--type T]]` | The scheduled job |
| `subscriptions:show <type> <id> [--json]` | A subscriber's subscriptions and entitlement snapshot |
| `subscriptions:plans [--all]` | The catalog |
| `subscriptions:prune-usage [--days 400]` | Drop old usage periods |

Every command takes `--scope central|current|tenant:<id>` to work on one owner's records (see
[Tenancy and scopes](#tenancy-and-scopes)); `subscriptions:process --scope all-tenants` is
`--tenants`.

### Tenancy and money integrations

- **`tenancy` feature:** tenants are subscribers (`tenant.subscriber()`, the `CurrentTenant`
  resolver, a tenant's type as its audience), and `process_tenants` runs the job inside every
  tenant. Central and tenant records are covered in [Tenancy and scopes](#tenancy-and-scopes).
- **`money` feature:**
  - `add_price` rejects unknown currency codes.
  - Prices offer `price.money()`, `compare_at_money()`, `convert(&converter, "USD")` and
    `format(Locale::Ar)`.
  - Invoices offer `invoice.total_money()`, `line_money()` and `verify_totals()`.

## Tenancy and scopes

Every table has a `tenant_id` column (`''` for the central application), and a `Subscriptions`
service works for one owner, chosen with a `Scope`:

- `Scope::Current` (the default): the current tenant inside a tenant scope, central otherwise;
- `Scope::Central`: the central application's records, even from inside a tenant's request;
- `Scope::Tenant(id)` (`Scope::tenant(id)`): that tenant's records, from anywhere.

Every statement of a scoped service filters and writes `tenant_id`, runs inside the scope (on the
tenant's database with a database per tenant) and caches under the owner, so one process can sell
the platform's plans to its tenants and each tenant's plans to its students:

```rust,no_run
# async fn example() -> subscriptions::Result<()> {
use subscriptions::subscribing::SubscribeOptions;
use subscriptions::{Scope, Subscriber, Subscriptions};

let subs = Subscriptions::current().await?; // Scope::Current
let platform = subs.scoped(Scope::Central); // or subs.central()

// Inside a tenant's request: the tenant's own course plan for one of its students...
let student = Subscriber::new("student", 7);
subs.subscribe(&student, "course", SubscribeOptions::new()).await?;
// ...and the plan the tenant itself bought from the platform.
let tenant = Subscriber::new("tenant", "acme");
let allowed = platform.can(&tenant, "ai_grading").await;

// From central code (an admin screen, a job): any tenant's records.
let acme = subs.for_tenant("acme"); // Scope::tenant("acme")
let plans = acme.catalog().await?.plans;
# let _ = (allowed, plans);
# Ok(()) }
```

`subs.scope()` tells which scope a service works in. The middleware take `.scope(..)` too, so a
tenant's route can be gated on the plan the tenant bought:

```rust,no_run
# #[cfg(feature = "tenancy")]
# fn routes() {
use subscriptions::Scope;
use subscriptions::http::{CurrentTenant, RequireFeature};
# async fn grade() -> &'static str { "" }

# laravel::Application::configure().with_routing(|routing, _| { routing.routes(|route| {
route
    .middleware(RequireFeature::new("ai_grading").scope(Scope::Central).resolver(CurrentTenant))
    .group(|route| {
        route.post("/grade", grade);
    });
# }); });
# }
```

It works with every layout of [laravel-rust-tenants](https://crates.io/crates/laravel-rust-tenants)
(feature `tenancy`):

| Layout | `migrate` (central) | `tenants:migrate` |
| --- | --- | --- |
| no tenancy, or one shared database (`TENANCY_ISOLATION=none`, `rls`) | `migrations::central()` | nothing |
| a database (or schema) per tenant, tenant records only | nothing | `migrations::tenant()` |
| a database per tenant, central and tenant records | `migrations::central()` | `migrations::tenant()` |

For the tenant side, use `SubscriptionsServiceProvider::new().without_migrations()` and
`builder.tenant_migrations(subscriptions::migrations::tenant())` on the tenancy provider.

The realms still work and now only pick the default scope: `Realm::Central` defaults to
`Scope::Central` (on tenancy's central connection, from anywhere), `Realm::Tenant` to
`Scope::Current` and refuses to run outside a tenant, `Realm::Default` to `Scope::Current`, and
`Realm::Named` always uses its connection. A `Realm::Central` service can still
`.for_tenant(id)`, and a `Realm::Tenant` service can still `.central()`.

`subscriptions:process` without options processes the central records; `--tenants` (or
`--scope all-tenants`) runs it inside every tenant, and `--scope tenant:<id>` for one.

**Upgrading from 0.1.2:** if the platform's subscriptions of its tenants are read inside tenant
requests with the default realm, set `SUBSCRIPTIONS_REALM=central` (or call `.central()`):
`Scope::Current` inside a tenant now means that tenant's own records. The migration adds `tenant_id` to every table (`2026_12_17_000006`), turns the unique keys
into per-owner ones and, on MySQL, narrows `subscriber_type` to 100 characters (the length the
gate tables already used) so the keys fit in 3072 bytes. In a shared database, existing rows
become central; run inside a tenant's own database or schema (`tenants:migrate`), the migration
marks that tenant's existing rows as its own.

## Per-tenant settings

The settings of a scope's owner are layered: `SubscriptionsConfig` (code and `SUBSCRIPTIONS_*`),
then the central values of the settings providers (group `subscriptions`), then the tenant's
values, except keys locked centrally. The per-owner keys are `trials_enabled`,
`default_trial_days`, `grace_days`, `suspend_days`, `renewal_reminder_days`,
`trial_reminder_days`, `dunning_days`, `auto_renew`, `max_periods`, `invoice_prefix`, `timezone`,
`locale`, `fallback_plans` and `http` (the denial statuses). A service applies its owner's
settings to every call: a tenant's trial switch and length, grace and suspension (snapshotted on
the subscription when it starts or renews), reminders and dunning, invoice numbers and statuses.

```rust,no_run
# async fn example() -> subscriptions::Result<()> {
use laravel::Application;
use serde_json::json;
use subscriptions::overrides::{CachedSettings, DatabaseSettings};
use subscriptions::provider::SubscriptionsServiceProvider;
use subscriptions::{Owner, Scope, Subscriptions, SubscriptionsSettings};

Application::configure().with_providers(|providers| {
    // Settings are resolved on every call: cache the table (a minute by default).
    providers.add(
        SubscriptionsServiceProvider::new().settings(CachedSettings::new(DatabaseSettings::new())),
    );
});

// An admin screen: suspension is the platform's call; one tenant gives no trials and ten days
// of grace.
let settings = DatabaseSettings::new();
settings.put(&Owner::Central, "subscriptions", "suspend_days", &json!(14), true).await?;
let acme = Owner::Tenant("acme".into());
settings.put(&acme, "subscriptions", "trials_enabled", &json!(false), false).await?;
settings.put(&acme, "subscriptions", "grace_days", &json!(10), false).await?;

let effective = SubscriptionsSettings::resolve(&Scope::tenant("acme")).await?;
let same = Subscriptions::current().await?.for_tenant("acme").settings().await?;
# let _ = (effective, same);
# Ok(()) }
```

Providers added later win. Every service call resolves its owner's settings once (nested calls
reuse them), so wrap database-backed providers in `CachedSettings` and call its `forget(&owner)`
after an admin changes a value. `DatabaseSettings` reads and writes a spatie/laravel-settings
compatible `settings` table (`subscriptions::migrations::settings_table()`): in the central
database with a `tenant:<id>:` group prefix, or in each tenant's own database with a database per
tenant. `StaticSettings`, `EnvSettings` (`SUBSCRIPTIONS__GRACE_DAYS`,
`SUBSCRIPTIONS__TENANT_<ID>__GRACE_DAYS`, `SUBSCRIPTIONS__LOCKED__SUSPEND_DAYS`) and
`CachedSettings` are the other providers; implement `SettingsProvider` for your own source.
Without any, the default is the tenant's `data.subscriptions` object (feature `tenancy`). A value
that doesn't parse makes that owner's calls fail with an error naming the key.
`Subscriptions::builder(config).settings(provider)` does the same outside the provider.

## Laravel / PHP mapping

| Laravel / PHP | laravel-rust-subscriptions |
| --- | --- |
| Cashier `$user->subscribed('default')` | `subs.subscription_in(&user, "default").await?` / `RequireSubscription` |
| Cashier `onTrial()`, `onGracePeriod()`, `canceled()`, `ended()` | `view.state.on_trial`, `in_grace`, `status() == Canceled`, `status().is_ended()` |
| Cashier `swap('pro')` / `swapAndInvoice` | `change_plan(id, "pro", ChangeOptions::now())` |
| Cashier `cancel()` / `cancelNow()` / `resume()` | `cancel(id, false, ..)` / `cancel(id, true, ..)` / `resume(id)` |
| Cashier `incrementQuantity()` | `set_quantity(id, n)` |
| Cashier webhooks (idempotent) | `pay_invoice(id, PaymentDetails::new(reference))` |
| Pennant `Feature::active('reports')` | `subs.can(&subscriber, "reports").await` |
| Pennant `Feature::for($team)` | Any `Subscriber::new("team", id)` |
| Pennant `@feature` + shared props | `snapshot_handler` / `subs.snapshot(..)` |
| laravel-subscriptions `canConsume` / `recordFeatureUsage` | `check_amount` / `consume` |
| soulbscription feature tickets | `grant(.., OverrideGrant::add(n).for_days(d))` |
| `resettable_period`, `resettable_interval` | `Feature::reset(ResetPeriod::Monthly)` |
| `abort(403)` in a gate | `RequireFeature` middleware (structured denial) |
| Scheduled `subscriptions:check` command | `subscriptions:process` (schedule it hourly) |
| Model observers on subscription changes | Listeners on `SubscriptionEvent` |
| `config/subscriptions.php` | `SubscriptionsConfig` / `SUBSCRIPTIONS_*` env |

## Testing

```sh
cargo test --all-features
```

Every integration test runs on SQLite, on PostgreSQL when `psql` can reach it, and on MySQL when
built with the `mysql` feature and given a server. The tenancy tests (feature `tenancy`) run each
scenario with one shared database and with a database per tenant.

| Variable | Effect |
| --- | --- |
| `SUBSCRIPTIONS_TEST_POSTGRES_URL` | The PostgreSQL server (default `postgres://$USER@127.0.0.1:5432`) |
| `SUBSCRIPTIONS_TEST_MYSQL_URL` | The MySQL server (`mysql://user:password@host:3306`) |
| `SUBSCRIPTIONS_TEST_STRICT=1` | Fail instead of skipping a backend that isn't reachable |
| `SUBSCRIPTIONS_TEST_SKIP_POSTGRES=1` | Skip PostgreSQL |

## License

MIT
