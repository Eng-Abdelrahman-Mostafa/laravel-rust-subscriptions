//! Exact money (`money` feature, the `laravel-rust-moneyable` package).
//!
//! Amounts in this package are integer minor units with an ISO currency code, the same
//! representation as `money::Money`, so the conversion is lossless. With the feature on, prices
//! are refused unless their currency is registered with the money package (custom currencies
//! included), and a price can be shown in another currency through a `money::Converter`.

use money::format::Locale;
use money::fx::Conversion;
use money::{Converter, Currency, Money};

use crate::error::{Result, SubscriptionError};
use crate::model::{Invoice, InvoiceLine, Price};

fn currency(code: &str) -> Result<Currency> {
    Currency::of(code)
        .map_err(|error| SubscriptionError::Invalid(format!("currency `{code}`: {error}")).into())
}

/// Whether `code` is a currency the money package knows.
///
/// # Errors
///
/// Fails for an unknown currency.
pub fn validate_currency(code: &str) -> Result<()> {
    currency(code).map(|_| ())
}

impl Price {
    /// The price as `Money`.
    ///
    /// # Errors
    ///
    /// Fails when the currency isn't registered with the money package.
    pub fn money(&self) -> Result<Money> {
        Ok(Money::from_minor(self.amount, currency(&self.currency)?))
    }

    /// The compare-at (struck-through) price as `Money`.
    ///
    /// # Errors
    ///
    /// Fails when the currency isn't registered with the money package.
    pub fn compare_at_money(&self) -> Result<Option<Money>> {
        let currency = currency(&self.currency)?;
        Ok(self
            .compare_at
            .map(|amount| Money::from_minor(amount, currency)))
    }

    /// The price converted into `to` with `converter` (for showing an approximate local price;
    /// invoices are always in the price's own currency).
    ///
    /// # Errors
    ///
    /// Fails for an unknown currency or a missing rate.
    pub async fn convert(&self, converter: &Converter, to: &str) -> Result<Conversion> {
        let to = currency(to)?;
        Ok(converter.convert(&self.money()?, to, None).await?)
    }

    /// The price formatted for a locale (`"1,000.00 EGP"`, Arabic with `Locale::Ar`).
    ///
    /// # Errors
    ///
    /// Fails for an unknown currency.
    pub fn format(&self, locale: Locale) -> Result<String> {
        Ok(self.money()?.format(locale))
    }
}

impl Invoice {
    fn amount(&self, minor: i64) -> Result<Money> {
        Ok(Money::from_minor(minor, currency(&self.currency)?))
    }

    /// The subtotal as `Money`.
    ///
    /// # Errors
    ///
    /// Fails for an unknown currency.
    pub fn subtotal_money(&self) -> Result<Money> {
        self.amount(self.subtotal)
    }

    /// The discount as `Money`.
    ///
    /// # Errors
    ///
    /// Fails for an unknown currency.
    pub fn discount_money(&self) -> Result<Money> {
        self.amount(self.discount)
    }

    /// The total as `Money`.
    ///
    /// # Errors
    ///
    /// Fails for an unknown currency.
    pub fn total_money(&self) -> Result<Money> {
        self.amount(self.total)
    }

    /// Each line's amount as `Money`, in order.
    ///
    /// # Errors
    ///
    /// Fails for an unknown currency.
    pub fn line_money(&self) -> Result<Vec<(InvoiceLine, Money)>> {
        let currency = currency(&self.currency)?;
        Ok(self
            .lines
            .iter()
            .map(|line| (line.clone(), Money::from_minor(line.amount, currency)))
            .collect())
    }

    /// Whether the totals match the lines (subtotal = the positive lines, discount = the negative
    /// ones, total = subtotal − discount, never below zero), recomputed with the money package's
    /// currency-checked arithmetic.
    ///
    /// # Errors
    ///
    /// Fails for an unknown currency or an overflow.
    pub fn verify_totals(&self) -> Result<bool> {
        let currency = currency(&self.currency)?;
        let positive: Vec<Money> = self
            .lines
            .iter()
            .filter(|l| l.amount > 0)
            .map(|l| Money::from_minor(l.amount, currency))
            .collect();
        let negative: Vec<Money> = self
            .lines
            .iter()
            .filter(|l| l.amount < 0)
            .map(|l| Money::from_minor(-l.amount, currency))
            .collect();
        let subtotal = Money::sum(&positive, currency)?;
        let discount = Money::sum(&negative, currency)?;
        let total = subtotal.saturating_sub_to_zero(&discount)?;
        Ok(subtotal == self.subtotal_money()?
            && discount == self.discount_money()?
            && total == self.total_money()?)
    }
}
