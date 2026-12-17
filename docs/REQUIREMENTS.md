# Requirements

What `laravel-rust-subscriptions` must do, why each need exists, and the mistakes it must make
impossible. This document is a contract: everything listed under **Requirements** and
**Invariants** is implemented and tested. Things that belong to the application are listed under
**Application side** with the hook the crate offers for them.

Sources:

- **Products**: a multi-tenant learning platform (an LMS sold as SaaS to schools and training
  centres) with a Laravel backend, an admin single-page app and a student single-page app. Its
  needs are written below as general requirements, not as references to any one codebase.
- **Ecosystem**: Laravel Cashier, Laravel Pennant, `laravelcm/laravel-subscriptions` (the
  rinvex fork), `lucasdotvin/laravel-soulbscription`, Stripe Billing's subscription model.

## 1. Who subscribes, to what

The same engine has to serve two very different products:

| Realm | Subscriber | Plans |
| --- | --- | --- |
| Central B2B SaaS | a tenant (a school, a training centre) | SaaS plans with quotas and feature bundles |
| Inside a tenant | a student | course / material access plans, recurring or one-time |

**R1. Polymorphic subscriber.** A subscriber is any `(type, id)` pair: a tenant, a user, a
student, a team. Ids are stored as strings because tenant ids are integers, strings or UUIDs
(tenancy `IdKind`). Nothing in the crate assumes tenants.

**R2. Realms / connections.** Central SaaS subscriptions live in the central database; student
plans live in each tenant's database. The crate never uses "the default connection" implicitly: it
runs on a configured connection name, or (with the `tenancy` feature) explicitly on the tenancy
central connection or on the current tenant's connection. Its migrations are exported as a set
the application adds to the central migrations, to the tenant migrations, or both.

**R3. Several subscriptions per subscriber, one per slot.** A student can hold one subscription
per course plan at the same time; a tenant holds exactly one SaaS plan. Subscriptions carry a
*slot* (default `default`); a subscriber has at most one current subscription per slot, enforced
in the database. Add-ons attach to a subscription.

## 2. Catalog

**R4. Plans** with: unique key (slug), translatable name and description (frontends render the
name and the marketing bullets per language), category, kind (`plan` or `addon`), active / public
flags, sort order, a "popular"/"featured" flag, and free-form metadata (marketing bullets,
modules text, display settings).

**R5. Plan categories** with a translatable name, slug, icon, sort order and an active flag;
pricing pages group plans by category.

**R6. Prices per interval.** A plan has several prices: per interval (`day`, `week`, `month`,
`year` times a count), `one_time` with an access length, and `lifetime` (no end). Each price has
a currency and an amount in minor units, so one plan can be sold in several currencies (for
example EGP and USD). Prices can be labelled options shown side by side ("monthly", "termly",
"most popular") and carry an optional compare-at amount for "on sale" display.

**R7. Plan visibility per audience.** A plan is offered to some subscriber types and, within a
type, to some audiences (a tenant type such as "school" or "training centre"; for student plans,
a country or an education level). "Every audience" is an explicit flag; an empty list means
nobody — see invariant I4. A plan can be private to one subscriber (a custom deal based on a
public plan): it is listed only for that subscriber. A plan the subscriber currently holds is
always listed for it, so a renew screen never dead-ends on a plan that is no longer public.

**R8. Plan versions and grandfathering.** Changing a plan's features or prices publishes a new
version of the same plan family; existing subscribers keep the version they bought until they are
migrated explicitly. Only the newest version is offered. (Ecosystem: Stripe price versioning.)
Renewing at whatever the plan costs today must be a choice, not the only behaviour.

**R9. Add-ons.** Add-on plans with their own prices and features, attached to a subscription with
a quantity; their limits add to the base plan's. An add-on must be linked to the subscription that
bought it, not just exist as a priced catalog row.

## 3. Features

**R10. A DB-backed feature registry**, no enums: features are rows created at runtime (feature
keys such as `students`, `online-exams`, `store`, `messaging-accounts`). Each feature has a key,
translatable name, kind, unit, and display settings.

**R11. Feature kinds:**

- `boolean` — on or off.
- `limit` — a non-consumable cap on something the application counts (max students, max
  instructors, storage); the application reports the current count, the crate compares.
- `consumable` — a balance that is used up and resets (AI credits, messages per day, a game's
  daily play limit); frontends show "enabled, remaining".
- `metered` — usage that is recorded and billed after the fact, with no cap (active students over
  the included amount).

**R12. Plan features.** Per plan: enabled, a limit (`null` = unlimited, `0` = zero — never "0 or
null means unlimited"), a reset period override, an overage rule override, warning thresholds, an
overage unit price.

**R13. Reset periods:** `never`, `daily`, `weekly`, `monthly`, `yearly`, `billing_cycle`. Days and
months are computed in a configured timezone (a daily message cap resets at local midnight, not at
UTC midnight).

**R14. Overage rules:** `block` (hard cap), `allow_and_bill` (record the excess and bill it on
renewal with the per-unit price — e.g. extra students × price per student), `soft` (allow, but
report "over"). Warning thresholds (percentages, e.g. 80 and 100) fire an event once per period
each, so the admin app can show an "over the limit" notice.

**R15. Display policy when not entitled**, per feature, overridable per plan feature and per
subscriber:

- `hidden` — not shown at all (menus, tabs and routes are removed).
- `locked_teaser` — shown with a lock and an upsell target plan ("not on your current plan —
  upgrade").
- `visible_disabled` — shown disabled with the reason.

The upsell target is the feature's configured plan, or else the cheapest plan offered to the
subscriber that grants the feature.

**R16. Always-available features.** Some features must work whatever the subscription state, so a
lapsed subscriber can still reach the subscription page and renew, and some are granted to every
plan (settings, account access). Both are flags on the feature row.

**R17. Per-subscriber overrides, grants and manual extensions.** An operator can, for one
subscriber: enable or disable a feature, raise a limit by an amount or set it outright, for a time
window, with a reason. Extending a subscription by N days revives it if the new end is in the
future.

## 4. Trials

**R18. Plan trials.** `trial_days` per plan: `null` inherits the configured default, `0` means no
trial, `N` means N days; a global switch turns trials off. A trial is a real subscription state
(`trialing`), not `active` plus a nullable column, so no frontend can mistake a trial for an
expired subscription.

**R19. One trial per subscriber.** Recorded in a trials table with a unique key
(subscriber, trial scope), where the scope is the plan family or a shared key such as "saas";
starting a second trial returns the existing one.

**R20. Feature trials.** Try one feature for N days or N uses, once per subscriber and feature;
the snapshot says whether a trial is available (`trial.available`, `trial.days`, `trial.uses`),
so a frontend can offer it.

**R21. Trial conversion and expiry.** Paying during a trial converts it in place; a trial that
ends unpaid either ends (no payment method) or enters the unpaid flow (straight into grace), per
plan configuration. Reminders before a trial ends (for example 3 days and 1 day ahead).

**R22. Unpaid start.** Subscribing without a trial and without payment starts the subscription in
`past_due` with the grace countdown running.

## 5. Lifecycle

**R23. States:** `trialing`, `active`, `past_due` (grace), `suspended`, `paused`, `canceled`
(ends at period end, still entitled), `expired` (ended). Transitions: subscribe, renew,
upgrade/downgrade, cancel now / at period end, resume (undo cancel-at-period-end), pause / unpause,
grace → suspension → expiry, reactivation.

**R24. Grace → dunning → suspension → expiry.** After a period ends unpaid the subscription is in
grace for `grace_days` (configurable globally and per plan), keeping its plan. Dunning reminders
are sent at configured day offsets, each once; stages only move forward. After grace it is
suspended; after `suspend_days` more it expires and an event is emitted — deleting a lapsed
subscriber's data stays with the application.

**R25. Renewal.** Renewing early continues from the current period end; renewing late continues
from the last paid period end, unless the subscriber was away for longer than one period, in which
case the new period starts now. Renewing for several periods at once (1 for lifetime).

**R26. Upgrade/downgrade with proration.** Immediate change with a prorated credit for unused time
of the old price and a charge for the remaining time of the new price, or a change scheduled at
period end (typical downgrade). Proration is computed in minor units with explicit rounding.

**R27. Events for every transition** and an audit trail row for each (who, when, from, to, why).
Applications send notifications on start, ending soon, suspension warning and deletion warning;
the crate dispatches events the application turns into notifications.

**R28. Scheduled processing** through the framework scheduler: renew due subscriptions, end
trials, move grace → suspended → expired, apply scheduled plan changes and cancellations,
resume paused subscriptions, send reminders. One idempotent command, safe to run twice, with a
dry run. Each row is transitioned individually so events fire (a mass update would skip them).

**R29. Always a subscription (optional invariant).** A configured fallback plan per subscriber
type: `ensure_subscription()` gives a subscriber without a current subscription the fallback plan,
and is what every creation path calls (self-service signup, manual onboarding, a payment
webhook). A subscriber with no subscription and no fallback is denied, never allowed.

## 6. Entitlements

**R30. Fast checks:** `can(subscriber, feature)`, `remaining(subscriber, feature)`,
`consume(subscriber, feature, n)`, `release(subscriber, feature, n)`, `set_usage(subscriber,
feature, value)` for counts measured by the application (students, storage bytes).

**R31. Atomic, race-safe consumption.** Consuming checks and increments in one statement, so N
concurrent requests can never go over a `block` limit (a separate check followed by a separate
increment goes over the cap under load). Consumption accepts an idempotency key so a retried
request is not charged twice.

**R32. Decisions explain themselves.** Every check returns allowed/denied, a reason code from a
closed vocabulary, the display policy, the upsell plan, whether a trial is available, limit, used,
remaining, and when it resets, so a frontend can explain a denial without guessing.

**R33. Caching with invalidation.** Entitlement facts are cached per subscriber; any write
(subscribe, renew, change, grant, catalog edit) invalidates them after commit. Derived,
time-dependent state is never cached, so countdowns are never frozen and a cached feature list
never outlives a grace deadline. Usage counters are never read from cache (some cache stores
return numbers as strings).

**R34. HTTP middleware** that resolves the subscriber from the request (pluggable; default the
authenticated user; with `tenancy`, the current tenant) and:

- `RequireFeature` — denies with a structured payload when the feature is not entitled;
- `RequireSubscription` — denies when there is no entitled subscription, with the lifecycle state
  in the payload;
- `ConsumeFeature` — consumes one unit per request.

The payload uses a `{success: false, message, data: {code, …}}` envelope. Status codes are
configurable per reason. Defaults avoid 402 for feature locks, because SPAs commonly treat any
402/410 as "the whole site is unavailable", and feature locks use their own codes, distinct from
"subscription expired".

**R35. Entitlements snapshot** for SPAs: one serializable document with the subscriptions, the
lifecycle (status, trial days remaining, grace days remaining, ends at, suspended), and every
feature's decision; a route handler that returns it. The snapshot offers the shapes frontends
use: a full per-feature map, a flat `enabled_features` list and a `{key: true}` map, listing only
features whose display policy is not `hidden` when the subscriber is not entitled.

## 7. Content gating (courses)

**R36. Gated items.** Any `(item_type, item_id)` — course, section, lesson, exam, material — can
require: any active subscription in a slot, one of a set of plans, or a feature. The answer is an
action a course page can render directly: `access`, `preview`, `enroll`, `renew`, `locked`,
`coming_soon`.

**R37. Drip and scheduled unlocks:** unlock N days after the subscription started, or at an
absolute time. Access answers "unlocks at" so the UI can show `coming_soon`.

**R38. Access length per item** derived from the subscription's period, so renewing extends
access (computing it from the first purchase date would leave renewed students locked out), with
optional per-item access days.

**R39. Per-item overrides** per subscriber: grant (with an expiry) or deny/lock (e.g. a student
locked out of one course by staff), and a free-preview flag per item.

**R40. Custom gate conditions** registered by name, for application rules the crate cannot know
(prerequisite exams, sequential units).

## 8. Billing

**R41. Invoices from renewals.** Each renewal produces one invoice with lines (plan, add-ons,
proration, overage, metered usage, discounts), totals in minor units, currency, status
(`draft`, `open`, `paid`, `void`), idempotent per (subscription, period); the lines sum exactly to
the total.

**R42. Metered / overage billing at renewal.** For `allow_and_bill` and `metered` features, the
renewal invoice charges the usage over the included limit × the unit price
(`max(0, used − included) × unit_price`). The measured value comes from the usage table or from a
registered meter (R50).

**R43. Billing preview** — the same computation without writing, with the same eligibility check
as the real renewal.

**R44. Payment hook point.** A `PaymentGateway` trait the application implements (egypay or
anything else): charge an invoice, returning paid / pending (with a payment link) / failed.
Marking an invoice paid is idempotent on the payment reference, so repeated webhooks change
nothing.

**R45. Ledger.** Invoices and payments are append-only records; the subscription row never holds
"amount paid". Comped subscriptions (granted without money) are distinguishable from paid ones.

**R46. Multi-currency through the money crate** (`money` feature): price amounts convert to the
money crate's types, invoices total in one currency and can be checked with it, and proration
rounds in minor units half away from zero, as the money crate does.

## 9. Integrations

**R47. `tenancy` feature** (`laravel-rust-tenants = "0.4"`): the current tenant as a subscriber,
its `tenant_type` as the audience for plan visibility, central-scope execution for SaaS
subscriptions, and per-tenant connection for student plans.

**R48. `money` feature** (`laravel-rust-moneyable = "0.2"`, lib `money`): see R46.

**R49. Payment** via the trait in R44 (no dependency on egypay).

**R50. Meters.** A `Meter` trait the application registers per feature to measure a value at a
point in time (active students this period, storage bytes), used by `limit` checks and metered
billing.

**R51. Commands:** `subscriptions:process` (R28, with `--dry-run`, and `--tenants [--type T]` to
run inside every tenant), `subscriptions:show <type> <id>` (snapshot), `subscriptions:plans`
(catalog listing), `subscriptions:prune-usage --days N` (drop old usage periods), registered by
the service provider. Scheduling belongs to the application
(`schedule.command("subscriptions:process").hourly()`).

**R52. Plan actions on activation**, a closed set: `grant_feature` (an override for N days),
`grant_item` (a content-gate grant for N days), and `dispatch` (a named event the application
handles — notifications, balance top-ups, permission grants). They run when a subscription
becomes active and are recorded in the audit trail. No class names are ever taken from input.

## Invariants (each has a test)

| # | Invariant | Pitfall it prevents |
| --- | --- | --- |
| I1 | State is derived from the stored dates and `laravel::now()`, not trusted from a status column; a subscription whose period ended is not entitled before the scheduled job runs. | A status column that still reads `active` until a nightly job runs. |
| I2 | At most one current subscription per (subscriber, slot), enforced by a unique key. | A plan switch leaving two active rows, and a lookup that picks either. |
| I3 | Fail closed everywhere: an unknown feature, a missing plan feature, a missing subscription with no fallback, an unknown gate condition — all deny; an unreachable cache falls back to the database, never to an allow. | "No feature list means everything is allowed" defaults. |
| I4 | "Offered to everyone" is an explicit flag; an empty audience list offers to no one. One rule, used by listing, subscribing, renewing and previewing. | Two code paths reading an empty audience list differently (one as "all", one as "none"). |
| I5 | Always-available features stay entitled in every state, including expired and suspended. | A lapsed subscriber who can't reach the renew button. |
| I6 | One resolver decides entitlement for every caller (middleware, snapshot, content gates, commands); grace keeps the plan everywhere. | One check honouring grace while another denies uploads during grace. |
| I7 | Payment activation is idempotent on the payment reference; renewal is idempotent on (subscription, period). | Repeated webhooks; double renewals. |
| I8 | Cache invalidation never fails a write and runs after commit. | A cache error rolling back a charged renewal; cache keys cleared in the wrong tenant scope. |
| I9 | Counters are only read from the database; cached values are serde-typed. | Cache stores returning numbers as strings. |
| I10 | Times are stored as UTC instants; day/month boundaries are computed in code in a configured timezone, never with SQL `NOW()`. | Database-session vs. local-time drift; one tenant's timezone leaking into another's job. |
| I11 | Day counts are whole days computed from instants (no fractional "days left"). | Fractional day differences losing a day of access. |
| I12 | Content access follows the subscription's current period, so renewal extends it. | Access computed from the first purchase, not extended on renewal. |
| I13 | Plan-granted actions are a closed set; no class names from requests. | Instantiating arbitrary classes named in an admin request. |
| I14 | Display policy never grants access: `locked_teaser` and `visible_disabled` features are denied server-side. | Plan checks that only shape what the frontend shows while the APIs stay open. |
| I15 | Concurrent consumption never exceeds a `block` limit. | Check-then-act counters. |
| I16 | Lifecycle reminders fire once per stage; stages only move forward. | The same reminder sent every day forever. |
| I17 | A trial is distinguishable from a paid period in the payload (`status = trialing`). | A trial rendered as expired. |

## Application side (hooks, not built in)

- **What counts as an active student** (e.g. watched enough, paid, or attended) — the application
  implements a `Meter` (R50) for its `active_students` feature.
- **Limits that follow an outside provider** (a messaging provider's tier) — the application
  raises or lowers the feature limit for the subscriber with an override (R17).
- **Bring-your-own-key AI budgets** — model as a consumable feature only if the product wants plan
  AI credits.
- **Deleting a lapsed tenant** — the crate emits `SubscriptionExpired`; purging stays with the
  application.
- **Prerequisite exams, sequential units** — custom gate conditions (R40).
- **Notifications** — listeners on the crate's events.
- **The payment provider** — the `PaymentGateway` trait (R44).

## Ecosystem features included

- Cashier: `on_trial`, `on_grace_period`, `canceled`, `ended`, `swap` with proration, `cancel_now`,
  `resume`, incomplete/past-due states, invoices, idempotent webhooks.
- Pennant: feature checks with explicit scopes, a snapshot for the frontend.
- laravel-subscriptions / soulbscription: features with `resettable_period`, `consume`/`can_consume`,
  `feature tickets` (time-boxed grants → R17), plan `invoice_period`, `trial_period`, `grace_period`.
- Stripe: price objects per interval and currency, schedule changes at period end, pause collection,
  proration, metered usage records with idempotency keys.
