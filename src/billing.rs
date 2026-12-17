//! Invoices, payments and renewals (requirements R41–R46).
//!
//! The gateway is never called inside a database transaction: the invoice is written and
//! committed first, then charged, then the payment is applied in a second transaction.

use laravel::db::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::error::{Result, SubscriptionError};
use crate::events::EventKind;
use crate::lifecycle::renewal_start;
use crate::model::{
    FeatureKind, Invoice, InvoiceLine, InvoiceStatus, LineKind, Overage, Payment, Status,
    Subscription,
};
use crate::period::window;
use crate::pricing::{OverageItem, PricedItem, percent_discount, renewal_lines, totals};
use crate::service::{Catalog, ChargeOutcome, Outbox, Subscriptions};
use crate::subscriber::Subscriber;
use crate::subscribing::{DISCOUNT_KEY, PaymentDetails, SubscriptionView};

/// The result of [`Subscriptions::renew`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Renewal {
    /// The renewal invoice (the same one when renewing the same period again).
    pub invoice: Invoice,
    /// What charging it did (`None` when not charged).
    pub charge: Option<ChargeOutcome>,
    /// The subscription afterwards.
    pub subscription: SubscriptionView,
}

/// The result of [`Subscriptions::pay_invoice`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PaymentApplied {
    /// The invoice.
    pub invoice: Invoice,
    /// `false` when this payment reference was already applied (nothing changed).
    pub applied: bool,
}

impl Subscriptions {
    /// Write an invoice (idempotent on `key`) and emit `InvoiceCreated` when new.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_invoice(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        subscription: &Subscription,
        lines: Vec<InvoiceLine>,
        currency: &str,
        reason: &str,
        periods: i64,
        key: Option<String>,
        metadata: Json,
    ) -> Result<Invoice> {
        let now = Self::now();
        let (subtotal, discount, total) = totals(&lines);
        let draft = Invoice {
            id: 0,
            number: String::new(),
            subscriber: subscription.subscriber.clone(),
            subscription_id: Some(subscription.id),
            status: InvoiceStatus::Open,
            currency: currency.to_owned(),
            subtotal,
            discount,
            total,
            period_start: Some(subscription.period_start),
            period_end: subscription.period_end,
            reason: reason.to_owned(),
            periods,
            idempotency_key: key,
            due_at: Some(now),
            paid_at: None,
            payment_reference: None,
            payment_url: None,
            created_at: now,
            lines,
            metadata,
        };
        let (invoice, created) = self.store().insert_invoice(connection, &draft, now).await?;
        if created {
            self.emit(
                connection,
                outbox,
                EventKind::InvoiceCreated,
                &subscription.subscriber,
                Some(subscription.id),
                None,
                None,
                json!({
                    "invoice_id": invoice.id,
                    "number": invoice.number,
                    "total": invoice.total,
                    "currency": invoice.currency,
                    "reason": invoice.reason,
                }),
                None,
            )
            .await?;
        }
        Ok(invoice)
    }

    /// Mark an invoice paid and apply it (idempotent on the reference, invariant I7). Returns the
    /// invoice and whether this call applied it.
    pub(crate) async fn apply_payment(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        catalog: &Catalog,
        invoice: Invoice,
        payment: PaymentDetails,
    ) -> Result<(Invoice, bool)> {
        let store = self.store();
        let now = Self::now();
        if store
            .payment_by_reference(connection, &payment.reference)
            .await?
            .is_some()
        {
            let current = store
                .invoice(connection, invoice.id)
                .await?
                .unwrap_or(invoice);
            return Ok((current, false));
        }
        if invoice.status != InvoiceStatus::Open {
            return Err(SubscriptionError::InvalidState {
                action: "pay",
                status: invoice.status.to_string(),
            }
            .into());
        }
        let paid_at = payment.paid_at.unwrap_or(now);
        let amount = payment.amount.unwrap_or(invoice.total);
        if amount < invoice.total {
            // A short payment never activates anything; record the full amount once it arrives.
            return Err(SubscriptionError::Invalid(format!(
                "the payment of {amount} is less than the invoice total {}",
                invoice.total
            ))
            .into());
        }
        if !store
            .insert_payment(
                connection,
                &Payment {
                    id: 0,
                    invoice_id: invoice.id,
                    reference: payment.reference.clone(),
                    amount,
                    currency: invoice.currency.clone(),
                    method: payment.method.clone(),
                    paid_at,
                },
            )
            .await?
        {
            let current = store
                .invoice(connection, invoice.id)
                .await?
                .unwrap_or(invoice);
            return Ok((current, false));
        }
        if !store
            .transition_invoice(
                connection,
                invoice.id,
                InvoiceStatus::Open,
                InvoiceStatus::Paid,
                vec![
                    ("paid_at", crate::sql::ts(Some(paid_at))),
                    (
                        "payment_reference",
                        crate::sql::text(Some(&payment.reference)),
                    ),
                ],
                now,
            )
            .await?
        {
            return Err(SubscriptionError::InvalidState {
                action: "pay",
                status: "no longer open".into(),
            }
            .into());
        }
        self.emit(
            connection,
            outbox,
            EventKind::InvoicePaid,
            &invoice.subscriber,
            invoice.subscription_id,
            None,
            None,
            json!({"invoice_id": invoice.id, "reference": payment.reference, "amount": amount}),
            None,
        )
        .await?;
        if let Some(subscription_id) = invoice.subscription_id
            && matches!(invoice.reason.as_str(), "subscription" | "renewal")
        {
            let mut subscription = self.load_subscription(connection, subscription_id).await?;
            self.activate_period(connection, outbox, catalog, &mut subscription, &invoice)
                .await?;
        }
        let paid = store
            .invoice(connection, invoice.id)
            .await?
            .ok_or(SubscriptionError::InvoiceNotFound(invoice.id))?;
        Ok((paid, true))
    }

    /// Give a subscription the periods a paid invoice bought.
    async fn activate_period(
        &self,
        connection: &Connection,
        outbox: &mut Outbox,
        catalog: &Catalog,
        subscription: &mut Subscription,
        invoice: &Invoice,
    ) -> Result<()> {
        let now = Self::now();
        let before = Self::state(subscription);
        if let Some(plan_id) = invoice.metadata.get("plan_id").and_then(Json::as_i64)
            && catalog.plan_by_id(plan_id).is_some()
        {
            if plan_id != subscription.plan_id {
                subscription.plan_id = plan_id;
                if let Some(plan) = catalog.plan_by_id(plan_id) {
                    subscription.grace_days = plan
                        .grace_days
                        .unwrap_or(self.effective_config().grace_days);
                }
            }
            subscription.price_id = invoice.metadata.get("price_id").and_then(Json::as_i64);
        }
        if let Some(quantity) = invoice.metadata.get("quantity").and_then(Json::as_i64) {
            subscription.quantity = quantity.max(1);
        }
        subscription.scheduled_plan_id = None;
        subscription.scheduled_price_id = None;
        let price = subscription
            .price_id
            .and_then(|id| catalog.price(id))
            .cloned();

        let converting = before.on_trial;
        let start = if converting {
            now
        } else {
            renewal_start(
                subscription.period_start,
                before.period_end,
                subscription.ever_paid,
                now,
            )
        };
        let periods = u32::try_from(invoice.periods.max(1)).unwrap_or(1);
        subscription.period_start = start;
        subscription.period_end = self.period_end_for(price.as_ref(), start, periods)?;
        if price.is_none() {
            subscription.period_end = None;
        }
        subscription.trial_ends_at = None;
        subscription.paused_at = None;
        subscription.resumes_at = None;
        subscription.recurring = price.as_ref().is_some_and(|p| p.recurring);
        subscription.ever_paid = true;
        subscription.comped = false;
        subscription.cancel_at_period_end = false;
        subscription.canceled_at = None;
        if subscription.ended_at.is_some() {
            subscription.ended_at = None;
        }
        subscription.dunning_stage = 0;
        subscription.reminder_stage = 0;
        subscription.status = Self::state(subscription).status;
        self.store()
            .save_subscription(connection, subscription, now)
            .await?;
        let subscriber = subscription.subscriber.clone();
        if converting {
            self.store()
                .convert_trials(connection, subscription.id, now)
                .await?;
            self.emit(
                connection,
                outbox,
                EventKind::TrialConverted,
                &subscriber,
                Some(subscription.id),
                Some(before.status),
                Some(subscription.status),
                json!({"plan_id": subscription.plan_id}),
                None,
            )
            .await?;
        }
        self.emit(
            connection,
            outbox,
            EventKind::SubscriptionRenewed,
            &subscriber,
            Some(subscription.id),
            Some(before.status),
            Some(subscription.status),
            json!({
                "invoice_id": invoice.id,
                "periods": periods,
                "period_start": subscription.period_start,
                "period_end": subscription.period_end,
            }),
            None,
        )
        .await?;
        if !before.entitled && before.status != Status::Active {
            self.emit(
                connection,
                outbox,
                EventKind::SubscriptionReactivated,
                &subscriber,
                Some(subscription.id),
                Some(before.status),
                Some(subscription.status),
                json!({"reason": "paid"}),
                None,
            )
            .await?;
        }
        self.run_actions(connection, outbox, catalog, subscription)
            .await
    }

    /// Charge an open invoice through the gateway and apply the result. `None` without a gateway.
    pub(crate) async fn charge_invoice(&self, invoice_id: i64) -> Result<Option<ChargeOutcome>> {
        let Some(gateway) = self.gateway().cloned() else {
            return Ok(None);
        };
        let invoice = self.invoice(invoice_id).await?;
        if invoice.status != InvoiceStatus::Open {
            return Ok(None);
        }
        let outcome = match gateway.charge(&invoice).await {
            Ok(outcome) => outcome,
            Err(error) => ChargeOutcome::Failed {
                message: error.to_string(),
            },
        };
        match &outcome {
            ChargeOutcome::Paid { reference, method } => {
                let mut details = PaymentDetails::new(reference.clone());
                details.method.clone_from(method);
                self.pay_invoice(invoice_id, details).await?;
            }
            ChargeOutcome::Pending { url } => {
                if let Some(url) = url {
                    let connection = self.connection().await?;
                    self.store()
                        .set_payment_url(&connection, invoice_id, url, Self::now())
                        .await?;
                }
            }
            ChargeOutcome::Failed { message } => {
                let message = message.clone();
                self.write(async |connection, outbox| {
                    self.emit(
                        connection,
                        outbox,
                        EventKind::RenewalFailed,
                        &invoice.subscriber,
                        invoice.subscription_id,
                        None,
                        None,
                        json!({"invoice_id": invoice.id, "message": message}),
                        None,
                    )
                    .await
                })
                .await?;
            }
        }
        Ok(Some(outcome))
    }

    /// Record a payment for an invoice and apply it: a subscription or renewal invoice gives the
    /// subscription its periods (R25), converts a trial (R21), revives a lapsed subscription.
    /// Repeating it with the same reference changes nothing (invariant I7) — call it from every
    /// webhook delivery.
    ///
    /// # Errors
    ///
    /// Fails when the invoice doesn't exist or is void, or is already paid with another reference.
    pub async fn pay_invoice(
        &self,
        invoice_id: i64,
        payment: PaymentDetails,
    ) -> Result<PaymentApplied> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            self.write(async |connection, outbox| {
                let invoice = self
                    .store()
                    .invoice(connection, invoice_id)
                    .await?
                    .ok_or(SubscriptionError::InvoiceNotFound(invoice_id))?;
                let (invoice, applied) = self
                    .apply_payment(connection, outbox, &catalog, invoice, payment)
                    .await?;
                outbox.touch(&invoice.subscriber);
                Ok(PaymentApplied { invoice, applied })
            })
            .await
        })
        .await
    }

    /// Void an open invoice (it will never be paid). Its idempotency key is released, so renewing
    /// the same period again writes a new invoice instead of returning the void one.
    ///
    /// # Errors
    ///
    /// Fails unless the invoice is open.
    pub async fn void_invoice(&self, invoice_id: i64) -> Result<Invoice> {
        self.enter(async move {
            self.write(async |connection, _outbox| {
                let existing = self
                    .store()
                    .invoice(connection, invoice_id)
                    .await?
                    .ok_or(SubscriptionError::InvoiceNotFound(invoice_id))?;
                let released = existing
                    .idempotency_key
                    .as_deref()
                    .map(|key| format!("{key}#void:{invoice_id}"));
                if !self
                    .store()
                    .transition_invoice(
                        connection,
                        invoice_id,
                        InvoiceStatus::Open,
                        InvoiceStatus::Void,
                        vec![("idempotency_key", crate::sql::text(released.as_deref()))],
                        Self::now(),
                    )
                    .await?
                {
                    return Err(SubscriptionError::InvalidState {
                        action: "void",
                        status: "not open".into(),
                    }
                    .into());
                }
                self.store()
                    .invoice(connection, invoice_id)
                    .await?
                    .ok_or_else(|| SubscriptionError::InvoiceNotFound(invoice_id).into())
            })
            .await
        })
        .await
    }

    /// An invoice with its lines.
    ///
    /// # Errors
    ///
    /// Fails when it doesn't exist.
    pub async fn invoice(&self, invoice_id: i64) -> Result<Invoice> {
        self.enter(async move {
            let connection = self.connection().await?;
            self.store()
                .invoice(&connection, invoice_id)
                .await?
                .ok_or_else(|| SubscriptionError::InvoiceNotFound(invoice_id).into())
        })
        .await
    }

    /// The subscriber's invoices, newest first.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn invoices(&self, subscriber: &Subscriber) -> Result<Vec<Invoice>> {
        self.enter(async move {
            let connection = self.connection().await?;
            self.store().invoices_of(&connection, subscriber).await
        })
        .await
    }

    /// The payments of an invoice.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn payments(&self, invoice_id: i64) -> Result<Vec<Payment>> {
        self.enter(async move {
            let connection = self.connection().await?;
            self.store()
                .payments_of_invoice(&connection, invoice_id)
                .await
        })
        .await
    }

    /// The renewal invoice of a subscription for `periods` periods, without writing it: the plan
    /// (or the scheduled plan) × quantity × periods, add-ons, and the overage and metered usage of
    /// the current period (requirement R42).
    pub(crate) async fn renewal_draft(
        &self,
        catalog: &Catalog,
        subscription: &Subscription,
        periods: u32,
    ) -> Result<Invoice> {
        let max = self.effective_config().max_periods.max(1);
        if periods == 0 || periods > max {
            return Err(SubscriptionError::Invalid(format!("renew for 1 to {max} periods")).into());
        }
        let state = Self::state(subscription);
        if state.status == Status::Expired && subscription.ended_at.is_some() {
            return Err(SubscriptionError::InvalidState {
                action: "renew",
                status: state.status.to_string(),
            }
            .into());
        }
        let plan_id = subscription
            .scheduled_plan_id
            .unwrap_or(subscription.plan_id);
        let plan = catalog
            .plan_by_id(plan_id)
            .ok_or_else(|| SubscriptionError::PlanNotFound(plan_id.to_string()))?;
        // The same eligibility rule as subscribing: the plan must still be sold (I4); a plan the
        // subscriber holds is renewable even when no longer listed.
        if !plan.is_active {
            return Err(SubscriptionError::PlanNotAvailable(plan.key.clone()).into());
        }
        let price_id =
            subscription
                .scheduled_price_id
                .or(if subscription.scheduled_plan_id.is_some() {
                    None
                } else {
                    subscription.price_id
                });
        let current_currency = subscription
            .price_id
            .and_then(|id| catalog.price(id))
            .map(|p| p.currency.clone());
        let price = price_id
            .and_then(|id| catalog.price(id))
            .or_else(|| catalog.default_price(plan.id, current_currency.as_deref()))
            .ok_or_else(|| {
                SubscriptionError::Invalid(format!("plan `{}` has no price to renew at", plan.key))
            })?;
        if price.interval().is_lifetime() && periods > 1 {
            return Err(SubscriptionError::Invalid("a lifetime price is paid once".into()).into());
        }
        let locale = &self.effective_config().locale;
        let mut items = vec![PricedItem {
            kind: LineKind::Plan,
            key: plan.key.clone(),
            name: plan.display_name(locale),
            amount: price.amount,
            quantity: subscription.quantity,
        }];
        let connection = self.connection().await?;
        for addon in self.store().addons(&connection, &[subscription.id]).await? {
            let Some(addon_plan) = catalog.plan_by_id(addon.plan_id) else {
                continue;
            };
            let addon_price = addon
                .price_id
                .and_then(|id| catalog.price(id))
                .or_else(|| catalog.default_price(addon_plan.id, Some(&price.currency)));
            if let Some(addon_price) = addon_price
                && addon_price.currency == price.currency
            {
                items.push(PricedItem {
                    kind: LineKind::Addon,
                    key: addon_plan.key.clone(),
                    name: addon_plan.display_name(locale),
                    amount: addon_price.amount,
                    quantity: addon.quantity,
                });
            }
        }
        let overages = if subscription.ever_paid {
            self.overages(catalog, subscription).await?
        } else {
            Vec::new()
        };
        let mut lines = renewal_lines(&items, i64::from(periods), &overages);
        if let Some(discount) = subscription.metadata.get(DISCOUNT_KEY)
            && let Some(percent) = discount.get("percent").and_then(Json::as_u64)
            && percent > 0
        {
            let label = discount
                .get("label")
                .and_then(Json::as_str)
                .unwrap_or("Discount");
            let (subtotal, _, _) = totals(&lines);
            lines.push(percent_discount(
                subtotal,
                u32::try_from(percent.min(100)).unwrap_or(100),
                label,
            ));
        }
        let (subtotal, discount, total) = totals(&lines);
        let now = Self::now();
        let key = format!(
            "renewal:{}:{}",
            subscription.id,
            state.period_end.map_or(0, |end| end.as_second())
        );
        Ok(Invoice {
            id: 0,
            number: String::new(),
            subscriber: subscription.subscriber.clone(),
            subscription_id: Some(subscription.id),
            status: InvoiceStatus::Draft,
            currency: price.currency.clone(),
            subtotal,
            discount,
            total,
            period_start: Some(subscription.period_start),
            period_end: state.period_end,
            reason: "renewal".into(),
            periods: i64::from(periods),
            idempotency_key: Some(key),
            due_at: state.period_end,
            paid_at: None,
            payment_reference: None,
            payment_url: None,
            created_at: now,
            lines,
            metadata: json!({"plan_id": plan.id, "price_id": price.id, "quantity": subscription.quantity}),
        })
    }

    /// The billable usage of the current period: `allow_and_bill` features over their limit and
    /// metered features, measured by a registered meter or the usage table.
    async fn overages(
        &self,
        catalog: &Catalog,
        subscription: &Subscription,
    ) -> Result<Vec<OverageItem>> {
        let Some(plan) = catalog.plan_by_id(subscription.plan_id) else {
            return Ok(Vec::new());
        };
        let facts = catalog.plan_facts(plan);
        let state = Self::state(subscription);
        let now = Self::now();
        let at = match state.period_end {
            Some(end) if end <= now => crate::period::add_seconds(end, -1)?,
            _ => now,
        };
        let connection = self.connection().await?;
        let mut items = Vec::new();
        for settings in facts.features.iter().filter(|s| s.enabled) {
            let Some(feature) = catalog
                .features
                .iter()
                .find(|f| f.id == settings.feature_id)
            else {
                continue;
            };
            let overage = settings.overage.unwrap_or(feature.overage);
            let metered = feature.kind == FeatureKind::Metered;
            if !metered && overage != Overage::AllowAndBill {
                continue;
            }
            let Some(unit_price) = settings.unit_price.filter(|price| *price > 0) else {
                continue;
            };
            let reset = settings.reset_period.unwrap_or(feature.reset_period);
            let window = window(
                reset,
                at,
                &self.effective_config().timezone,
                Some((subscription.period_start, state.period_end)),
            )?;
            let used = match self.meter(&feature.key) {
                Some(meter) => meter.measure(&subscription.subscriber, &window).await?,
                None => {
                    self.store()
                        .usage(
                            &connection,
                            &subscription.subscriber,
                            feature.id,
                            &window.key,
                        )
                        .await?
                        .0
                }
            };
            items.push(OverageItem {
                feature: feature.key.clone(),
                description: crate::model::translate(
                    &feature.name,
                    &self.effective_config().locale,
                )
                .unwrap_or(&feature.key)
                .to_owned(),
                used,
                included: if metered {
                    settings.limit
                } else {
                    Some(settings.limit.unwrap_or(0))
                },
                unit_price,
            });
        }
        Ok(items)
    }

    /// What renewing would cost, without writing anything — the same lines and eligibility check
    /// as [`renew`](Self::renew) (requirement R43).
    ///
    /// # Errors
    ///
    /// Fails like `renew`.
    pub async fn preview_renewal(&self, subscription_id: i64, periods: u32) -> Result<Invoice> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            let connection = self.connection().await?;
            let subscription = self.load_subscription(&connection, subscription_id).await?;
            self.renewal_draft(&catalog, &subscription, periods).await
        })
        .await
    }

    /// Write the renewal invoice for the next `periods` periods (idempotent per subscription and
    /// period, invariant I7), pay it at once when it is free, and with `charge` charge it through
    /// the gateway. The subscription gets its periods when the invoice is paid.
    ///
    /// # Errors
    ///
    /// Fails for an ended subscription, a plan no longer sold, or an invalid period count.
    pub async fn renew(&self, subscription_id: i64, periods: u32, charge: bool) -> Result<Renewal> {
        self.enter(async move {
            let catalog = self.load_catalog().await?;
            let invoice = self
                .write(async |connection, outbox| {
                    let subscription = self.load_subscription(connection, subscription_id).await?;
                    let draft = self.renewal_draft(&catalog, &subscription, periods).await?;
                    let invoice = self
                        .create_invoice(
                            connection,
                            outbox,
                            &subscription,
                            draft.lines,
                            &draft.currency,
                            "renewal",
                            draft.periods,
                            draft.idempotency_key,
                            draft.metadata,
                        )
                        .await?;
                    if invoice.status == InvoiceStatus::Open && invoice.total == 0 {
                        let reference = format!("free:{}", invoice.id);
                        return Ok(self
                            .apply_payment(
                                connection,
                                outbox,
                                &catalog,
                                invoice,
                                PaymentDetails::new(reference).method("free"),
                            )
                            .await?
                            .0);
                    }
                    Ok(invoice)
                })
                .await?;
            let outcome = if charge && invoice.status == InvoiceStatus::Open {
                self.charge_invoice(invoice.id).await?
            } else {
                None
            };
            Ok(Renewal {
                invoice: self.invoice(invoice.id).await?,
                charge: outcome,
                subscription: self.subscription(subscription_id).await?,
            })
        })
        .await
    }
}
