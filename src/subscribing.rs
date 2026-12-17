//! The subscription lifecycle: subscribe, change plan, cancel, resume, pause, suspend, extend,
//! quantities and add-ons, and the fallback plan.

use laravel::db::Connection;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::error::{Result, SubscriptionError};
use crate::events::EventKind;
use crate::lifecycle::{Derived, derive};
use crate::model::{
    FeatureOverride, InvoiceLine, ItemEffect, ItemOverride, LineKind, Plan, PlanAction, PlanKind,
    Price, Status, Subscription, SubscriptionAddon, TrialEndBehavior,
};
use crate::period::{add_days, add_seconds};
use crate::pricing::prorate;
use crate::service::{Catalog, ChargeOutcome, Outbox, Subscriptions};
use crate::subscriber::Subscriber;

/// The subscription metadata key holding a standing renewal discount (`{"percent", "label"}`).
pub(crate) const DISCOUNT_KEY: &str = "discount";

/// The default slot.
pub const DEFAULT_SLOT: &str = "default";

/// How [`Subscriptions::subscribe`] treats the plan's trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TrialChoice {
    /// Start the plan's trial when it has one and the subscriber hasn't used it.
    #[default]
    Auto,
    /// Don't start a trial.
    Skip,
    /// Start the trial or fail ([`SubscriptionError::NoTrial`], [`SubscriptionError::TrialUsed`]).
    Require,
}

/// A payment received outside the package (a webhook, a cash desk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PaymentDetails {
    /// The provider's unique reference: paying twice with it changes nothing (invariant I7).
    pub reference: String,
    /// The amount received; `None` is the invoice total.
    pub amount: Option<i64>,
    /// The method, for the ledger.
    pub method: Option<String>,
    /// When it was paid; `None` is now.
    pub paid_at: Option<Timestamp>,
}

impl PaymentDetails {
    /// A payment with this reference for the invoice total.
    #[must_use]
    pub fn new(reference: impl Into<String>) -> Self {
        Self {
            reference: reference.into(),
            amount: None,
            method: None,
            paid_at: None,
        }
    }

    /// The method.
    #[must_use]
    pub fn method(mut self, method: impl Into<String>) -> Self {
        self.method = Some(method.into());
        self
    }

    /// The amount received.
    #[must_use]
    pub fn amount(mut self, amount: i64) -> Self {
        self.amount = Some(amount);
        self
    }
}

/// Options of [`Subscriptions::subscribe`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SubscribeOptions {
    /// The slot (default `default`).
    pub slot: Option<String>,
    /// The price; `None` is the plan's default price (in `currency` when given).
    pub price_id: Option<i64>,
    /// The currency to pick the default price in.
    pub currency: Option<String>,
    /// Seats or units (default 1).
    pub quantity: Option<i64>,
    /// The trial.
    pub trial: TrialChoice,
    /// Granted without payment by an operator.
    pub comped: bool,
    /// Already paid: activates at once; idempotent on the reference.
    pub payment: Option<PaymentDetails>,
    /// Charge the first invoice through the payment gateway.
    pub charge: bool,
    /// An operator assignment: skips the listing rules (unlisted, other audiences) — the plan must
    /// still be active and a base plan.
    pub assign: bool,
    /// Who did it, for the audit trail.
    pub actor: Option<String>,
    /// Data stored on the subscription.
    pub metadata: Json,
}

impl SubscribeOptions {
    /// Default options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The slot.
    #[must_use]
    pub fn slot(mut self, slot: impl Into<String>) -> Self {
        self.slot = Some(slot.into());
        self
    }

    /// The price.
    #[must_use]
    pub fn price(mut self, price_id: i64) -> Self {
        self.price_id = Some(price_id);
        self
    }

    /// The currency of the default price.
    #[must_use]
    pub fn currency(mut self, currency: impl Into<String>) -> Self {
        self.currency = Some(currency.into().to_ascii_uppercase());
        self
    }

    /// Seats or units.
    #[must_use]
    pub fn quantity(mut self, quantity: i64) -> Self {
        self.quantity = Some(quantity);
        self
    }

    /// The trial choice.
    #[must_use]
    pub fn trial(mut self, choice: TrialChoice) -> Self {
        self.trial = choice;
        self
    }

    /// Granted without payment.
    #[must_use]
    pub fn comped(mut self) -> Self {
        self.comped = true;
        self
    }

    /// Already paid.
    #[must_use]
    pub fn paid(mut self, payment: PaymentDetails) -> Self {
        self.payment = Some(payment);
        self
    }

    /// Charge through the gateway.
    #[must_use]
    pub fn charge(mut self) -> Self {
        self.charge = true;
        self
    }

    /// An operator assignment.
    #[must_use]
    pub fn assign(mut self) -> Self {
        self.assign = true;
        self
    }

    /// Who did it.
    #[must_use]
    pub fn actor(mut self, actor: impl Into<String>) -> Self {
        self.actor = Some(actor.into());
        self
    }

    /// Data stored on the subscription.
    #[must_use]
    pub fn metadata(mut self, metadata: Json) -> Self {
        self.metadata = metadata;
        self
    }
}

/// A subscription with its plan, price, add-ons and derived state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SubscriptionView {
    /// The row.
    pub subscription: Subscription,
    /// Its plan version.
    pub plan: Plan,
    /// Its price.
    pub price: Option<Price>,
    /// Its add-ons with their plans.
    pub addons: Vec<(SubscriptionAddon, Plan)>,
    /// The state now.
    pub state: Derived,
}

impl SubscriptionView {
    /// The derived status.
    #[must_use]
    pub fn status(&self) -> Status {
        self.state.status
    }

    /// The row id.
    #[must_use]
    pub fn id(&self) -> i64 {
        self.subscription.id
    }
}

/// The result of [`Subscriptions::subscribe`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Subscribed {
    /// The subscription.
    pub subscription: SubscriptionView,
    /// The first invoice, when one is owed.
    pub invoice: Option<crate::model::Invoice>,
    /// What charging it did.
    pub charge: Option<ChargeOutcome>,
}

/// When a plan change applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ChangeTiming {
    /// Now, with proration.
    #[default]
    Now,
    /// At the period end (a typical downgrade).
    PeriodEnd,
}

/// Options of [`Subscriptions::change_plan`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ChangeOptions {
    /// The new price; `None` is the new plan's default in the current currency.
    pub price_id: Option<i64>,
    /// When it applies.
    pub timing: ChangeTiming,
    /// Skip proration (no credit, no charge).
    pub no_proration: bool,
    /// Charge a positive proration through the gateway.
    pub charge: bool,
    /// The new quantity.
    pub quantity: Option<i64>,
    /// An operator change: skips the listing rules.
    pub assign: bool,
    /// Who did it.
    pub actor: Option<String>,
}

impl ChangeOptions {
    /// Change now, prorated.
    #[must_use]
    pub fn now() -> Self {
        Self::default()
    }

    /// Change at the period end.
    #[must_use]
    pub fn at_period_end() -> Self {
        Self {
            timing: ChangeTiming::PeriodEnd,
            ..Self::default()
        }
    }

    /// The new price.
    #[must_use]
    pub fn price(mut self, price_id: i64) -> Self {
        self.price_id = Some(price_id);
        self
    }

    /// No proration.
    #[must_use]
    pub fn without_proration(mut self) -> Self {
        self.no_proration = true;
        self
    }

    /// Charge the proration.
    #[must_use]
    pub fn charge(mut self) -> Self {
        self.charge = true;
        self
    }

    /// The new quantity.
    #[must_use]
    pub fn quantity(mut self, quantity: i64) -> Self {
        self.quantity = Some(quantity);
        self
    }

    /// An operator change.
    #[must_use]
    pub fn assign(mut self) -> Self {
        self.assign = true;
        self
    }

    /// Who did it.
    #[must_use]
    pub fn actor(mut self, actor: impl Into<String>) -> Self {
        self.actor = Some(actor.into());
        self
    }
}

/// The result of [`Subscriptions::change_plan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlanChange {
    /// The subscription after the change.
    pub subscription: SubscriptionView,
    /// The credit for the unused time of the old price (refund or credit it in your provider).
    pub credit: i64,
    /// The charge for the remaining time at the new price.
    pub charge: i64,
    /// The proration invoice when `charge − credit` is owed.
    pub invoice: Option<crate::model::Invoice>,
    /// What charging it did.
    pub charge_outcome: Option<ChargeOutcome>,
}

impl Subscriptions {
    pub(crate) fn state(subscription: &Subscription) -> Derived {
        derive(subscription, Self::now())
    }

    pub(crate) async fn load_subscription(
        &self,
        connection: &Connection,
        id: i64,
    ) -> Result<Subscription> {
        self.store()
            .subscription(connection, id)
            .await?
            .ok_or_else(|| SubscriptionError::SubscriptionNotFound(id).into())
    }

    pub(crate) async fn view_of(
        &self,
        connection: &Connection,
        catalog: &Catalog,
        subscription: Subscription,
    ) -> Result<SubscriptionView> {
        let plan = catalog
            .plan_by_id(subscription.plan_id)
            .cloned()
            .ok_or_else(|| SubscriptionError::PlanNotFound(subscription.plan_id.to_string()))?;
        let price = subscription
            .price_id
            .and_then(|id| catalog.price(id))
            .cloned();
        let addons = self
            .store()
            .addons(connection, &[subscription.id])
            .await?
            .into_iter()
            .filter_map(|addon| {
                catalog
                    .plan_by_id(addon.plan_id)
                    .cloned()
                    .map(|plan| (addon, plan))
            })
            .collect();
        Ok(SubscriptionView {
            state: Self::state(&subscription),
            subscription,
            plan,
            price,
            addons,
        })
    }

    /// A subscription with its plan and derived state.
    ///
    /// # Errors
    ///
    /// Fails when it doesn't exist.
    pub async fn subscription(&self, id: i64) -> Result<SubscriptionView> {
        self.enter(async move {
            let connection = self.connection().await?;
            let catalog = self.catalog().await?;
            let subscription = self.load_subscription(&connection, id).await?;
            self.view_of(&connection, &catalog, subscription).await
        })
        .await
    }

    /// The subscriber's current subscriptions (one per slot), with derived state.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn subscriptions_of(&self, subscriber: &Subscriber) -> Result<Vec<SubscriptionView>> {
        self.enter(async move {
            let connection = self.connection().await?;
            let catalog = self.catalog().await?;
            let mut views = Vec::new();
            for subscription in self
                .store()
                .current_subscriptions(&connection, subscriber)
                .await?
            {
                views.push(self.view_of(&connection, &catalog, subscription).await?);
            }
            Ok(views)
        })
        .await
    }

    /// The subscriber's current subscription in a slot.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn subscription_in(
        &self,
        subscriber: &Subscriber,
        slot: &str,
    ) -> Result<Option<SubscriptionView>> {
        self.enter(async move {
            let connection = self.connection().await?;
            let catalog = self.catalog().await?;
            match self
                .store()
                .subscription_in_slot(&connection, subscriber, slot)
                .await?
            {
                Some(subscription) => Ok(Some(
                    self.view_of(&connection, &catalog, subscription).await?,
                )),
                None => Ok(None),
            }
        })
        .await
    }

    /// Every subscription the subscriber ever had, newest first.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn history(&self, subscriber: &Subscriber) -> Result<Vec<SubscriptionView>> {
        self.enter(async move {
            let connection = self.connection().await?;
            let catalog = self.catalog().await?;
            let mut views = Vec::new();
            for subscription in self
                .store()
                .subscriptions_of(&connection, subscriber)
                .await?
            {
                views.push(self.view_of(&connection, &catalog, subscription).await?);
            }
            Ok(views)
        })
        .await
    }

    /// The audit trail of a subscriber, oldest first.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn audit(&self, subscriber: &Subscriber) -> Result<Vec<crate::model::AuditEntry>> {
        self.enter(async move {
            let connection = self.connection().await?;
            self.store().audit(&connection, subscriber).await
        })
        .await
    }

    fn resolve_price<'a>(
        catalog: &'a Catalog,
        plan: &Plan,
        price_id: Option<i64>,
        currency: Option<&str>,
        assign: bool,
    ) -> Result<Option<&'a Price>> {
        match price_id {
            Some(id) => {
                let price = catalog
                    .price(id)
                    .filter(|price| price.plan_id == plan.id && (price.active || assign))
                    .ok_or_else(|| SubscriptionError::PriceNotFound(id.to_string()))?;
                Ok(Some(price))
            }
            None => Ok(catalog.default_price(plan.id, currency)),
        }
    }

    pub(crate) async fn ensure_offered(
        &self,
        catalog: &Catalog,
        plan: &Plan,
        subscriber: &Subscriber,
        held: &[i64],
        kind: PlanKind,
        assign: bool,
    ) -> Result<()> {
        let available = if assign {
            plan.is_active
                && plan.kind == kind
                && plan.owner.as_ref().is_none_or(|owner| owner == subscriber)
        } else {
            let audiences = self.audiences_of(subscriber).await;
            // Not `listing`: an unlisted plan can be bought through a direct link.
            Self::offered(plan, subscriber, &audiences, held, kind, false)
        };
        let _ = catalog;
        if available {
            Ok(())
        } else {
            Err(SubscriptionError::PlanNotAvailable(plan.key.clone()).into())
        }
    }

    /// Subscribe to a plan (by version key or family — the newest version).
    ///
    /// Without a payment the plan's trial starts when it has one and the subscriber hasn't used
    /// it (requirement R18, R19); a free or comped plan starts active; otherwise the subscription
    /// starts unpaid, in grace, with an open invoice (R22). With [`SubscribeOptions::paid`] it is
    /// active at once, and repeating the call with the same reference changes nothing (I7).
    /// Paying for the plan the subscriber is trialing converts the trial in place (R21).
    ///
    /// # Errors
    ///
    /// Fails when the plan isn't offered to the subscriber, the slot holds a current subscription,
    /// or a required trial isn't available.
    pub async fn subscribe(
        &self,
        subscriber: &Subscriber,
        plan: &str,
        options: SubscribeOptions,
    ) -> Result<Subscribed> {
        self.enter(async move {
        let catalog = self.load_catalog().await?;
        // A family name (or the key of its first version) means its newest version; an
        // operator assigning a plan may name an exact older version.
        let plan = if options.assign {
            catalog.plan(plan).or_else(|| catalog.latest(plan))
        } else {
            catalog.latest(plan)
        }
        .cloned()
        .ok_or_else(|| SubscriptionError::PlanNotFound(plan.to_owned()))?;
        self.ensure_offered(
            &catalog,
            &plan,
            subscriber,
            &[],
            PlanKind::Plan,
            options.assign,
        )
        .await?;
        let price = Self::resolve_price(
            &catalog,
            &plan,
            options.price_id,
            options.currency.as_deref(),
            options.assign,
        )?
        .cloned();
        let slot = options
            .slot
            .clone()
            .unwrap_or_else(|| DEFAULT_SLOT.to_owned());
        let quantity = options.quantity.unwrap_or(1).max(1);

        let (subscribed, charge_invoice) = self
            .write(async |connection, outbox| {
                let store = self.store();
                let now = Self::now();
                if let Some(payment) = &options.payment
                    && let Some(existing) = store.payment_by_reference(connection, &payment.reference).await?
                {
                    let invoice = store
                        .invoice(connection, existing.invoice_id)
                        .await?
                        .ok_or(SubscriptionError::InvoiceNotFound(existing.invoice_id))?;
                    let id = invoice
                        .subscription_id
                        .ok_or_else(|| SubscriptionError::Invalid("the payment belongs to another invoice".into()))?;
                    let subscription = self.load_subscription(connection, id).await?;
                    return Ok((
                        Subscribed {
                            subscription: self.view_of(connection, &catalog, subscription).await?,
                            invoice: Some(invoice),
                            charge: None,
                        },
                        None,
                    ));
                }

                if let Some(mut existing) = store.subscription_in_slot(connection, subscriber, &slot).await? {
                    let state = Self::state(&existing);
                    let same_family = catalog.plan_by_id(existing.plan_id).is_some_and(|p| p.family == plan.family);
                    if state.status == Status::Trialing && same_family && let Some(payment) = &options.payment {
                        // Paying for the trialed plan converts the trial in place (R21).
                        if let Some(price) = &price {
                            existing.price_id = Some(price.id);
                        }
                        existing.quantity = quantity;
                        store.save_subscription(connection, &mut existing, now).await?;
                        let invoice = self
                            .first_invoice(connection, outbox, &existing, &plan, price.as_ref(), "subscription")
                            .await?;
                        let invoice = self.apply_payment(connection, outbox, &catalog, invoice, payment.clone()).await?.0;
                        let subscription = self.load_subscription(connection, existing.id).await?;
                        return Ok((
                            Subscribed {
                                subscription: self.view_of(connection, &catalog, subscription).await?,
                                invoice: Some(invoice),
                                charge: None,
                            },
                            None,
                        ));
                    }
                    if state.status != Status::Expired {
                        return Err(SubscriptionError::AlreadySubscribed { slot: slot.clone(), existing: existing.id }.into());
                    }
                    self.close(connection, outbox, &mut existing, state.status, now).await?;
                }

                let amount = price.as_ref().map_or(0, |p| p.amount);
                let trial_days = self.trial_days_for(&plan);
                let wants_trial = options.payment.is_none() && !options.comped && options.trial != TrialChoice::Skip;
                if options.trial == TrialChoice::Require && trial_days.is_none() {
                    return Err(SubscriptionError::NoTrial(plan.key.clone()).into());
                }

                let mut subscription = Subscription {
                    id: 0,
                    subscriber: subscriber.clone(),
                    slot: slot.clone(),
                    plan_id: plan.id,
                    price_id: price.as_ref().map(|p| p.id),
                    quantity,
                    status: Status::Active,
                    trial_ends_at: None,
                    trial_end_behavior: plan.trial_end_behavior,
                    started_at: now,
                    period_start: now,
                    period_end: None,
                    grace_days: plan.grace_days.unwrap_or(self.effective_config().grace_days),
                    suspend_days: self.effective_config().suspend_days,
                    recurring: price.as_ref().is_some_and(|p| p.recurring),
                    cancel_at_period_end: false,
                    canceled_at: None,
                    ended_at: None,
                    paused_at: None,
                    resumes_at: None,
                    suspended_at: None,
                    scheduled_plan_id: None,
                    scheduled_price_id: None,
                    dunning_stage: 0,
                    reminder_stage: 0,
                    ever_paid: false,
                    comped: options.comped,
                    auto_renew: self.effective_config().auto_renew,
                    lock_version: 0,
                    metadata: if options.metadata.is_null() { json!({}) } else { options.metadata.clone() },
                };

                let mut trial_started = false;
                let mut unpaid = false;
                if options.comped || (amount == 0 && options.payment.is_none()) {
                    subscription.period_end = self.period_end_for(price.as_ref(), now, 1)?;
                } else if wants_trial && let Some(days) = trial_days {
                    let ends = add_days(now, days)?;
                    if store
                        .insert_trial(connection, subscriber, plan.trial_scope(), plan.id, now, Some(ends))
                        .await?
                    {
                        subscription.status = Status::Trialing;
                        subscription.trial_ends_at = Some(ends);
                        subscription.period_end = Some(ends);
                        trial_started = true;
                    } else if options.trial == TrialChoice::Require {
                        return Err(SubscriptionError::TrialUsed(plan.trial_scope().to_owned()).into());
                    } else {
                        unpaid = true;
                    }
                } else {
                    unpaid = true;
                }
                if unpaid {
                    // Unpaid start: the period has ended already, so grace runs from now (R22).
                    subscription.status = Status::PastDue;
                    subscription.period_end = Some(now);
                    subscription.recurring = true;
                }

                subscription.id = store.insert_subscription(connection, &subscription, now).await?;
                let actor = options.actor.as_deref();
                self.emit(
                    connection,
                    outbox,
                    EventKind::SubscriptionCreated,
                    subscriber,
                    Some(subscription.id),
                    None,
                    Some(subscription.status),
                    json!({"plan": plan.key, "price_id": subscription.price_id, "comped": subscription.comped, "slot": slot}),
                    actor,
                )
                .await?;
                if trial_started {
                    store.attach_trial(connection, subscriber, plan.trial_scope(), subscription.id).await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::TrialStarted,
                        subscriber,
                        Some(subscription.id),
                        None,
                        Some(Status::Trialing),
                        json!({"plan": plan.key, "ends_at": subscription.trial_ends_at}),
                        actor,
                    )
                    .await?;
                }
                if !unpaid {
                    self.run_actions(connection, outbox, &catalog, &mut subscription).await?;
                }

                let mut invoice = None;
                let mut to_charge = None;
                if unpaid {
                    let open = self
                        .first_invoice(connection, outbox, &subscription, &plan, price.as_ref(), "subscription")
                        .await?;
                    if let Some(payment) = &options.payment {
                        invoice = Some(self.apply_payment(connection, outbox, &catalog, open, payment.clone()).await?.0);
                    } else {
                        if options.charge {
                            to_charge = Some(open.id);
                        }
                        invoice = Some(open);
                    }
                }
                let subscription = self.load_subscription(connection, subscription.id).await?;
                Ok((
                    Subscribed {
                        subscription: self.view_of(connection, &catalog, subscription).await?,
                        invoice,
                        charge: None,
                    },
                    to_charge,
                ))
            })
            .await?;

        let mut subscribed = subscribed;
        if let Some(invoice_id) = charge_invoice {
            let outcome = self.charge_invoice(invoice_id).await?;
            subscribed.subscription = self.subscription(subscribed.subscription.id()).await?;
            subscribed.invoice = Some(self.invoice(invoice_id).await?);
            subscribed.charge = outcome;
        }
        Ok(subscribed)
    })
        .await
    }

    /// The end of `periods` periods of `price` from `start`; `None` for lifetime or no price.
    pub(crate) fn period_end_for(
        &self,
        price: Option<&Price>,
        start: Timestamp,
        periods: u32,
    ) -> Result<Option<Timestamp>> {
        match price {
            Some(price) => {
                Ok(price
                    .interval()
                    .add_to(start, periods, &self.effective_config().timezone)?)
            }
            None => Ok(None),
        }
    }

    /// The open invoice of a new subscription's first period.
    async fn first_invoice(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        subscription: &Subscription,
        plan: &Plan,
        price: Option<&Price>,
        reason: &str,
    ) -> Result<crate::model::Invoice> {
        let amount = price.map_or(0, |p| p.amount);
        let currency = price.map_or_else(|| "USD".to_owned(), |p| p.currency.clone());
        let lines = vec![InvoiceLine::new(
            LineKind::Plan,
            plan.display_name(&self.effective_config().locale),
            Some(plan.key.clone()),
            subscription.quantity,
            amount,
        )];
        let key = format!(
            "{reason}:{}:{}",
            subscription.id,
            subscription.started_at.as_second()
        );
        self.create_invoice(
            connection,
            outbox,
            subscription,
            lines,
            &currency,
            reason,
            1,
            Some(key),
            json!({"plan_id": plan.id, "price_id": price.map(|p| p.id), "quantity": subscription.quantity}),
        )
        .await
    }

    /// End a subscription that is over (frees its slot).
    pub(crate) async fn close(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        subscription: &mut Subscription,
        from: Status,
        now: Timestamp,
    ) -> Result<()> {
        if subscription.ended_at.is_none() {
            subscription.ended_at = Some(now);
        }
        let previous = subscription.status;
        subscription.status = Status::Expired;
        self.store()
            .save_subscription(connection, subscription, now)
            .await?;
        if previous != Status::Expired {
            let plan_key = json!({"plan_id": subscription.plan_id});
            self.emit(
                connection,
                outbox,
                EventKind::SubscriptionExpired,
                &subscription.subscriber.clone(),
                Some(subscription.id),
                Some(from),
                Some(Status::Expired),
                plan_key,
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// Run the plan's actions once per plan (requirement R52, invariant I13).
    pub(crate) async fn run_actions(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        catalog: &Catalog,
        subscription: &mut Subscription,
    ) -> Result<()> {
        let Some(plan) = catalog.plan_by_id(subscription.plan_id) else {
            return Ok(());
        };
        let ran = subscription
            .metadata
            .get("actions_ran_for")
            .and_then(Json::as_i64);
        if ran == Some(plan.id) || plan.actions.is_empty() {
            return Ok(());
        }
        let now = Self::now();
        let store = self.store();
        let source = format!("plan:{}", plan.key);
        for action in &plan.actions {
            match action {
                PlanAction::GrantFeature {
                    feature,
                    mode,
                    value,
                    days,
                } => {
                    let Some(feature) = catalog.feature(feature) else {
                        tracing::warn!(
                            feature,
                            plan = plan.key,
                            "a plan action names an unknown feature"
                        );
                        continue;
                    };
                    let ends_at = days.map(|days| add_days(now, days)).transpose()?;
                    store
                        .insert_override(
                            connection,
                            &FeatureOverride {
                                id: 0,
                                subscriber: subscription.subscriber.clone(),
                                feature_id: feature.id,
                                mode: *mode,
                                value: *value,
                                display: None,
                                starts_at: Some(now),
                                ends_at,
                                reason: Some(format!("plan action of {}", plan.key)),
                                source: source.clone(),
                            },
                            now,
                        )
                        .await?;
                }
                PlanAction::GrantItem {
                    item_type,
                    item_id,
                    days,
                } => {
                    let ends_at = days.map(|days| add_days(now, days)).transpose()?;
                    store
                        .insert_item_override(
                            connection,
                            &ItemOverride {
                                id: 0,
                                subscriber: subscription.subscriber.clone(),
                                item_type: item_type.clone(),
                                item_id: item_id.clone(),
                                effect: ItemEffect::Grant,
                                ends_at,
                                reason: Some(source.clone()),
                            },
                            now,
                        )
                        .await?;
                }
                PlanAction::Dispatch { name, payload } => {
                    self.emit(
                        connection,
                        outbox,
                        EventKind::PlanActionDispatched,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        None,
                        None,
                        json!({"name": name, "payload": payload, "plan": plan.key}),
                        None,
                    )
                    .await?;
                }
            }
        }
        if !subscription.metadata.is_object() {
            subscription.metadata = json!({});
        }
        subscription.metadata["actions_ran_for"] = json!(plan.id);
        store
            .save_subscription(connection, subscription, now)
            .await?;
        outbox.touch(&subscription.subscriber);
        Ok(())
    }

    /// Change the plan now (prorated) or at the period end (requirement R26).
    ///
    /// # Errors
    ///
    /// Fails when the subscription doesn't exist or has ended, or the plan isn't offered.
    pub async fn change_plan(
        &self,
        subscription_id: i64,
        plan: &str,
        options: ChangeOptions,
    ) -> Result<PlanChange> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            let new_plan = if options.assign {
                catalog.plan(plan).or_else(|| catalog.latest(plan))
            } else {
                catalog.latest(plan)
            }
            .cloned()
            .ok_or_else(|| SubscriptionError::PlanNotFound(plan.to_owned()))?;
            let (change, to_charge) = self
                .write(async |connection, outbox| {
                    let store = self.store();
                    let now = Self::now();
                    let mut subscription =
                        self.load_subscription(connection, subscription_id).await?;
                    let state = Self::state(&subscription);
                    if state.status == Status::Expired {
                        return Err(SubscriptionError::InvalidState {
                            action: "change",
                            status: state.status.to_string(),
                        }
                        .into());
                    }
                    self.ensure_offered(
                        &catalog,
                        &new_plan,
                        &subscription.subscriber,
                        &[subscription.plan_id],
                        PlanKind::Plan,
                        options.assign,
                    )
                    .await?;
                    let old_plan = catalog
                        .plan_by_id(subscription.plan_id)
                        .cloned()
                        .ok_or_else(|| {
                            SubscriptionError::PlanNotFound(subscription.plan_id.to_string())
                        })?;
                    let old_price = subscription
                        .price_id
                        .and_then(|id| catalog.price(id))
                        .cloned();
                    let currency = old_price.as_ref().map(|p| p.currency.clone());
                    let new_price = Self::resolve_price(
                        &catalog,
                        &new_plan,
                        options.price_id,
                        currency.as_deref(),
                        options.assign,
                    )?
                    .cloned();
                    let quantity = options.quantity.unwrap_or(subscription.quantity).max(1);
                    if new_plan.id == subscription.plan_id
                        && new_price.as_ref().map(|p| p.id) == subscription.price_id
                        && quantity == subscription.quantity
                    {
                        return Err(SubscriptionError::Invalid(
                            "the subscription is already on this plan and price".into(),
                        )
                        .into());
                    }
                    let actor = options.actor.as_deref();

                    if options.timing == ChangeTiming::PeriodEnd {
                        let at = state.period_end.ok_or_else(|| {
                            SubscriptionError::Invalid(
                                "a lifetime subscription has no period end; change it now".into(),
                            )
                        })?;
                        subscription.scheduled_plan_id = Some(new_plan.id);
                        subscription.scheduled_price_id = new_price.as_ref().map(|p| p.id);
                        store
                            .save_subscription(connection, &mut subscription, now)
                            .await?;
                        self.emit(
                            connection,
                            outbox,
                            EventKind::PlanChangeScheduled,
                            &subscription.subscriber.clone(),
                            Some(subscription.id),
                            Some(state.status),
                            Some(state.status),
                            json!({"from_plan": old_plan.key, "to_plan": new_plan.key, "at": at}),
                            actor,
                        )
                        .await?;
                        let view = self.view_of(connection, &catalog, subscription).await?;
                        return Ok((
                            PlanChange {
                                subscription: view,
                                credit: 0,
                                charge: 0,
                                invoice: None,
                                charge_outcome: None,
                            },
                            None,
                        ));
                    }

                    let mut credit = 0;
                    let mut charge = 0;
                    let mut invoice = None;
                    let prorates = !options.no_proration
                        && subscription.ever_paid
                        && !state.on_trial
                        && state.entitled;
                    if prorates
                        && let (Some(old), Some(new), Some(end)) =
                            (&old_price, &new_price, state.period_end)
                        && old.currency == new.currency
                        && now < end
                    {
                        let proration = prorate(
                            old.amount.saturating_mul(subscription.quantity),
                            new.amount.saturating_mul(quantity),
                            subscription.period_start,
                            end,
                            now,
                        );
                        credit = proration.credit;
                        charge = proration.charge;
                        if proration.net() > 0 {
                            let lines = proration.lines(
                                &old_plan.display_name(&self.effective_config().locale),
                                &new_plan.display_name(&self.effective_config().locale),
                            );
                            let key = format!(
                                "proration:{}:{}:{}",
                                subscription.id,
                                new_plan.id,
                                now.as_second()
                            );
                            invoice = Some(
                                self.create_invoice(
                                    connection,
                                    outbox,
                                    &subscription,
                                    lines,
                                    &new.currency,
                                    "proration",
                                    1,
                                    Some(key),
                                    json!({"plan_id": new_plan.id, "price_id": new.id}),
                                )
                                .await?,
                            );
                        }
                    }

                    subscription.plan_id = new_plan.id;
                    subscription.price_id = new_price.as_ref().map(|p| p.id);
                    subscription.quantity = quantity;
                    subscription.scheduled_plan_id = None;
                    subscription.scheduled_price_id = None;
                    if subscription.ever_paid
                        && let Some(price) = &new_price
                    {
                        subscription.recurring = price.recurring;
                        if price.interval().is_lifetime() {
                            subscription.period_end = None;
                        }
                    }
                    subscription.grace_days = new_plan
                        .grace_days
                        .unwrap_or(self.effective_config().grace_days);
                    store
                        .save_subscription(connection, &mut subscription, now)
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::PlanChanged,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(Self::state(&subscription).status),
                        json!({
                            "from_plan": old_plan.key,
                            "to_plan": new_plan.key,
                            "credit": credit,
                            "charge": charge,
                            "invoice_id": invoice.as_ref().map(|i: &crate::model::Invoice| i.id),
                        }),
                        actor,
                    )
                    .await?;
                    if Self::state(&subscription).entitled {
                        self.run_actions(connection, outbox, &catalog, &mut subscription)
                            .await?;
                    }
                    let to_charge = invoice.as_ref().filter(|_| options.charge).map(|i| i.id);
                    let view = self.view_of(connection, &catalog, subscription).await?;
                    Ok((
                        PlanChange {
                            subscription: view,
                            credit,
                            charge,
                            invoice,
                            charge_outcome: None,
                        },
                        to_charge,
                    ))
                })
                .await?;
            let mut change = change;
            if let Some(invoice_id) = to_charge {
                change.charge_outcome = self.charge_invoice(invoice_id).await?;
                change.invoice = Some(self.invoice(invoice_id).await?);
                change.subscription = self.subscription(subscription_id).await?;
            }
            Ok(change)
        })
        .await
    }

    async fn mutate<F>(
        &self,
        subscription_id: i64,
        action: &'static str,
        body: F,
    ) -> Result<SubscriptionView>
    where
        F: AsyncFnOnce(&Connection, &mut Outbox, &mut Subscription, Derived) -> Result<()>,
    {
        let catalog = self.load_catalog().await?;
        self.write(async |connection, outbox| {
            let mut subscription = self.load_subscription(connection, subscription_id).await?;
            let state = Self::state(&subscription);
            if subscription.ended_at.is_some() && action != "extend" {
                return Err(SubscriptionError::InvalidState {
                    action,
                    status: state.status.to_string(),
                }
                .into());
            }
            body(connection, outbox, &mut subscription, state).await?;
            outbox.touch(&subscription.subscriber);
            let subscription = self.load_subscription(connection, subscription_id).await?;
            self.view_of(connection, &catalog, subscription).await
        })
        .await
    }

    /// Cancel at the period end (still entitled until then), or now.
    ///
    /// # Errors
    ///
    /// Fails when the subscription has ended, or (at period end) is a lifetime subscription.
    pub async fn cancel(
        &self,
        subscription_id: i64,
        immediately: bool,
        reason: Option<&str>,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
        self.mutate(subscription_id, "cancel", async |connection, outbox, subscription, state| {
            let now = Self::now();
            subscription.canceled_at = Some(now);
            if immediately {
                subscription.ended_at = Some(now);
                subscription.status = Status::Expired;
                self.store().save_subscription(connection, subscription, now).await?;
            } else {
                let Some(end) = state.period_end else {
                    return Err(SubscriptionError::Invalid(
                        "a lifetime subscription can only be canceled immediately".into(),
                    )
                    .into());
                };
                if now >= end {
                    return Err(SubscriptionError::InvalidState { action: "cancel at period end", status: state.status.to_string() }.into());
                }
                subscription.cancel_at_period_end = true;
                if state.on_trial {
                    subscription.trial_end_behavior = TrialEndBehavior::Expire;
                }
                subscription.status = Self::state(subscription).status;
                self.store().save_subscription(connection, subscription, now).await?;
            }
            let to = Self::state(subscription).status;
            self.emit(
                connection,
                outbox,
                EventKind::SubscriptionCanceled,
                &subscription.subscriber.clone(),
                Some(subscription.id),
                Some(state.status),
                Some(to),
                json!({"immediately": immediately, "reason": reason, "ends_at": if immediately { Some(now) } else { state.period_end }}),
                None,
            )
            .await?;
            if immediately {
                self.emit(
                    connection,
                    outbox,
                    EventKind::SubscriptionExpired,
                    &subscription.subscriber.clone(),
                    Some(subscription.id),
                    Some(state.status),
                    Some(Status::Expired),
                    json!({"plan_id": subscription.plan_id, "canceled": true}),
                    None,
                )
                .await?;
            }
            Ok(())
        })
        .await
    })
        .await
    }

    /// Undo a cancellation at the period end, before it ends.
    ///
    /// # Errors
    ///
    /// Fails when the subscription isn't canceled or already ended.
    pub async fn resume(&self, subscription_id: i64) -> Result<SubscriptionView> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            self.mutate(
                subscription_id,
                "resume",
                async |connection, outbox, subscription, state| {
                    if !subscription.cancel_at_period_end || !state.entitled {
                        return Err(SubscriptionError::InvalidState {
                            action: "resume",
                            status: state.status.to_string(),
                        }
                        .into());
                    }
                    let now = Self::now();
                    subscription.cancel_at_period_end = false;
                    subscription.canceled_at = None;
                    if let Some(plan) = catalog.plan_by_id(subscription.plan_id) {
                        subscription.trial_end_behavior = plan.trial_end_behavior;
                    }
                    subscription.status = Self::state(subscription).status;
                    self.store()
                        .save_subscription(connection, subscription, now)
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionResumed,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(subscription.status),
                        json!({}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// Pause an active subscription: not entitled while paused; the period end moves by the paused
    /// time when it resumes (by itself at `resumes_at`, or with [`unpause`](Self::unpause)).
    ///
    /// # Errors
    ///
    /// Fails unless the subscription is active.
    pub async fn pause(
        &self,
        subscription_id: i64,
        resumes_at: Option<Timestamp>,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
            self.mutate(
                subscription_id,
                "pause",
                async |connection, outbox, subscription, state| {
                    let now = Self::now();
                    if state.status != Status::Active || resumes_at.is_some_and(|at| at <= now) {
                        return Err(SubscriptionError::InvalidState {
                            action: "pause",
                            status: state.status.to_string(),
                        }
                        .into());
                    }
                    subscription.paused_at = Some(now);
                    subscription.resumes_at = resumes_at;
                    subscription.status = Status::Paused;
                    self.store()
                        .save_subscription(connection, subscription, now)
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionPaused,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(Status::Paused),
                        json!({"resumes_at": resumes_at}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// End a pause now.
    ///
    /// # Errors
    ///
    /// Fails unless the subscription is paused.
    pub async fn unpause(&self, subscription_id: i64) -> Result<SubscriptionView> {
        self.enter(async move {
            self.mutate(
                subscription_id,
                "unpause",
                async |connection, outbox, subscription, state| {
                    if subscription.paused_at.is_none() {
                        return Err(SubscriptionError::InvalidState {
                            action: "unpause",
                            status: state.status.to_string(),
                        }
                        .into());
                    }
                    self.finish_pause(connection, outbox, subscription, state.status)
                        .await
                },
            )
            .await
        })
        .await
    }

    /// Persist the end of a pause: shift the period end by the paused time.
    pub(crate) async fn finish_pause(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        subscription: &mut Subscription,
        from: Status,
    ) -> Result<()> {
        let now = Self::now();
        let Some(paused) = subscription.paused_at else {
            return Ok(());
        };
        let until = subscription
            .resumes_at
            .filter(|at| *at <= now)
            .unwrap_or(now);
        let shift = (until.as_second() - paused.as_second()).max(0);
        if let Some(end) = subscription.period_end {
            subscription.period_end = Some(add_seconds(end, shift)?);
        }
        subscription.paused_at = None;
        subscription.resumes_at = None;
        subscription.status = Self::state(subscription).status;
        self.store()
            .save_subscription(connection, subscription, now)
            .await?;
        self.emit(
            connection,
            outbox,
            EventKind::SubscriptionUnpaused,
            &subscription.subscriber.clone(),
            Some(subscription.id),
            Some(from),
            Some(subscription.status),
            json!({"period_end": subscription.period_end}),
            None,
        )
        .await
    }

    /// Suspend by an operator (not entitled until [`unsuspend`](Self::unsuspend)).
    ///
    /// # Errors
    ///
    /// Fails when the subscription has ended or is already suspended by an operator.
    pub async fn suspend(
        &self,
        subscription_id: i64,
        reason: Option<&str>,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
            self.mutate(
                subscription_id,
                "suspend",
                async |connection, outbox, subscription, state| {
                    if subscription.suspended_at.is_some() {
                        return Err(SubscriptionError::InvalidState {
                            action: "suspend",
                            status: state.status.to_string(),
                        }
                        .into());
                    }
                    let now = Self::now();
                    subscription.suspended_at = Some(now);
                    subscription.status = Status::Suspended;
                    self.store()
                        .save_subscription(connection, subscription, now)
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionSuspended,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(Status::Suspended),
                        json!({"manual": true, "reason": reason}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// Lift an operator suspension.
    ///
    /// # Errors
    ///
    /// Fails when the subscription isn't suspended by an operator.
    pub async fn unsuspend(&self, subscription_id: i64) -> Result<SubscriptionView> {
        self.enter(async move {
            self.mutate(
                subscription_id,
                "unsuspend",
                async |connection, outbox, subscription, state| {
                    if subscription.suspended_at.is_none() {
                        return Err(SubscriptionError::InvalidState {
                            action: "unsuspend",
                            status: state.status.to_string(),
                        }
                        .into());
                    }
                    let now = Self::now();
                    subscription.suspended_at = None;
                    subscription.status = Self::state(subscription).status;
                    self.store()
                        .save_subscription(connection, subscription, now)
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionReactivated,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(subscription.status),
                        json!({"reason": "unsuspended"}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// Extend by `days` from the current end (requirement R17): a trial's end, or the period end.
    /// An expired subscription comes back when the new end is in the future (if its slot is free).
    ///
    /// # Errors
    ///
    /// Fails for a lifetime subscription, or when reviving it would give the slot two current
    /// subscriptions.
    pub async fn extend(
        &self,
        subscription_id: i64,
        days: u32,
        reason: Option<&str>,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
            self.mutate(
                subscription_id,
                "extend",
                async |connection, outbox, subscription, state| {
                    let now = Self::now();
                    if state.on_trial {
                        let ends = add_days(subscription.trial_ends_at.unwrap_or(now), days)?;
                        subscription.trial_ends_at = Some(ends);
                        subscription.period_end = Some(ends);
                    } else {
                        let Some(end) = state.period_end else {
                            return Err(SubscriptionError::Invalid(
                                "a lifetime subscription can't be extended".into(),
                            )
                            .into());
                        };
                        let new_end = add_days(end, days)?;
                        subscription.trial_ends_at = None;
                        subscription.period_end = Some(new_end);
                        if subscription.paused_at.is_some()
                            && subscription.resumes_at.is_some_and(|at| at <= now)
                        {
                            subscription.paused_at = None;
                            subscription.resumes_at = None;
                        }
                        if subscription.ended_at.is_some() && new_end > now {
                            subscription.ended_at = None;
                            subscription.canceled_at = None;
                            subscription.cancel_at_period_end = false;
                        }
                        subscription.dunning_stage = 0;
                        subscription.reminder_stage = 0;
                    }
                    subscription.status = Self::state(subscription).status;
                    self.store()
                        .save_subscription(connection, subscription, now)
                        .await?;
                    self.emit(
                    connection,
                    outbox,
                    EventKind::SubscriptionExtended,
                    &subscription.subscriber.clone(),
                    Some(subscription.id),
                    Some(state.status),
                    Some(subscription.status),
                    json!({"days": days, "period_end": subscription.period_end, "reason": reason}),
                    None,
                )
                .await?;
                    if !state.entitled && Self::state(subscription).entitled {
                        self.emit(
                            connection,
                            outbox,
                            EventKind::SubscriptionReactivated,
                            &subscription.subscriber.clone(),
                            Some(subscription.id),
                            Some(state.status),
                            Some(subscription.status),
                            json!({"reason": "extended"}),
                            None,
                        )
                        .await?;
                    }
                    Ok(())
                },
            )
            .await
        })
        .await
    }

    /// Give the subscription a standing percentage discount on its renewals (`None` removes it).
    /// Renewal invoices then carry a `discount` line (requirement R41); invoices already written
    /// keep their totals.
    ///
    /// # Errors
    ///
    /// Fails for a percentage over 100 or an unknown subscription.
    pub async fn set_discount(
        &self,
        subscription_id: i64,
        percent: Option<u32>,
        label: Option<&str>,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
            if percent.is_some_and(|percent| percent > 100) {
                return Err(
                    SubscriptionError::Invalid("a discount is at most 100 percent".into()).into(),
                );
            }
            let label = label.unwrap_or("Discount").to_owned();
            self.mutate(
                subscription_id,
                "update",
                async |connection, outbox, subscription, state| {
                    if !subscription.metadata.is_object() {
                        subscription.metadata = json!({});
                    }
                    let map = subscription
                        .metadata
                        .as_object_mut()
                        .expect("the metadata is an object");
                    match percent {
                        Some(percent) if percent > 0 => {
                            map.insert(
                                DISCOUNT_KEY.into(),
                                json!({"percent": percent, "label": label}),
                            );
                        }
                        _ => {
                            map.remove(DISCOUNT_KEY);
                        }
                    }
                    self.store()
                        .save_subscription(connection, subscription, Self::now())
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionUpdated,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(state.status),
                        json!({"discount_percent": percent}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// Change the quantity (seats). Limits multiply by add-on quantities, not the base quantity;
    /// the base quantity multiplies the price.
    ///
    /// # Errors
    ///
    /// Fails when the subscription has ended or `quantity < 1`.
    pub async fn set_quantity(
        &self,
        subscription_id: i64,
        quantity: i64,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
            if quantity < 1 {
                return Err(
                    SubscriptionError::Invalid("the quantity must be at least 1".into()).into(),
                );
            }
            self.mutate(
                subscription_id,
                "update",
                async |connection, outbox, subscription, state| {
                    subscription.quantity = quantity;
                    self.store()
                        .save_subscription(connection, subscription, Self::now())
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionUpdated,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(state.status),
                        json!({"quantity": quantity}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// Attach an add-on (or change its quantity); its limits add to the plan's, times `quantity`.
    ///
    /// # Errors
    ///
    /// Fails when the add-on isn't an active add-on plan offered to the subscriber.
    pub async fn add_addon(
        &self,
        subscription_id: i64,
        addon: &str,
        quantity: i64,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            let plan = catalog
                .latest(addon)
                .cloned()
                .ok_or_else(|| SubscriptionError::PlanNotFound(addon.to_owned()))?;
            let quantity = quantity.max(1);
            self.mutate(
                subscription_id,
                "update",
                async |connection, outbox, subscription, state| {
                    self.ensure_offered(
                        &catalog,
                        &plan,
                        &subscription.subscriber,
                        &[],
                        PlanKind::Addon,
                        false,
                    )
                    .await
                    .or_else(|error| {
                        // An add-on the subscription already has stays adjustable.
                        if catalog
                            .plan_by_id(plan.id)
                            .is_some_and(|p| p.is_active && p.kind == PlanKind::Addon)
                        {
                            Ok(())
                        } else {
                            Err(error)
                        }
                    })?;
                    let currency = subscription
                        .price_id
                        .and_then(|id| catalog.price(id))
                        .map(|p| p.currency.clone());
                    let price = catalog
                        .default_price(plan.id, currency.as_deref())
                        .map(|p| p.id);
                    self.store()
                        .upsert_addon(
                            connection,
                            &SubscriptionAddon {
                                id: 0,
                                subscription_id: subscription.id,
                                plan_id: plan.id,
                                price_id: price,
                                quantity,
                            },
                            Self::now(),
                        )
                        .await?;
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionUpdated,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(state.status),
                        json!({"addon": plan.key, "addon_quantity": quantity}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// Detach an add-on.
    ///
    /// # Errors
    ///
    /// Fails when the subscription doesn't have it.
    pub async fn remove_addon(
        &self,
        subscription_id: i64,
        addon: &str,
    ) -> Result<SubscriptionView> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            let plans: Vec<i64> = catalog
                .plans
                .iter()
                .filter(|plan| plan.key == addon || plan.family == addon)
                .map(|plan| plan.id)
                .collect();
            self.mutate(
                subscription_id,
                "update",
                async |connection, outbox, subscription, state| {
                    let mut removed = 0;
                    for plan in &plans {
                        removed += self
                            .store()
                            .remove_addon(connection, subscription.id, *plan)
                            .await?;
                    }
                    if removed == 0 {
                        return Err(SubscriptionError::PlanNotFound(addon.to_owned()).into());
                    }
                    self.emit(
                        connection,
                        outbox,
                        EventKind::SubscriptionUpdated,
                        &subscription.subscriber.clone(),
                        Some(subscription.id),
                        Some(state.status),
                        Some(state.status),
                        json!({"addon": addon, "addon_quantity": 0}),
                        None,
                    )
                    .await
                },
            )
            .await
        })
        .await
    }

    /// Give a subscriber with no current subscription in the default slot the fallback plan of its
    /// type (requirement R29): the plan's trial if it has one, else free, else unpaid. Call it
    /// from every path that creates subscribers. Returns `None` when its type has no fallback.
    ///
    /// # Errors
    ///
    /// Fails on a database error, or when the fallback plan doesn't exist.
    pub async fn ensure_subscription(
        &self,
        subscriber: &Subscriber,
    ) -> Result<Option<SubscriptionView>> {
        self.enter(async move {
            if let Some(current) = self.subscription_in(subscriber, DEFAULT_SLOT).await?
                && current.status() != Status::Expired
            {
                return Ok(Some(current));
            }
            let Some(family) = self
                .effective_config()
                .fallback_plans
                .get(&subscriber.kind)
                .cloned()
            else {
                return Ok(None);
            };
            match self
                .subscribe(
                    subscriber,
                    &family,
                    SubscribeOptions::new().assign().actor("fallback"),
                )
                .await
            {
                Ok(subscribed) => Ok(Some(subscribed.subscription)),
                Err(error) => match crate::error::as_subscription_error(&error) {
                    // Two concurrent first requests: the other one created it.
                    Some(SubscriptionError::AlreadySubscribed { .. }) => {
                        self.subscription_in(subscriber, DEFAULT_SLOT).await
                    }
                    _ => Err(error),
                },
            }
        })
        .await
    }
}
