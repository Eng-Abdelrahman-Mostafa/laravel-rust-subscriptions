//! Amounts, proration and invoice lines. Pure functions in integer minor units.
//!
//! Every amount is an `i64` of minor units (cents, piastres) in one currency. Division rounds half
//! away from zero, once, at the end of each line, so the lines of an invoice always add up to its
//! total exactly. With the `money` feature, [`crate::money`] converts these to the money crate's
//! types.

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::model::{InvoiceLine, LineKind};

/// `amount × numerator / denominator`, rounded half away from zero. A zero denominator gives 0.
#[must_use]
pub fn mul_div_round(amount: i64, numerator: i64, denominator: i64) -> i64 {
    if denominator == 0 {
        return 0;
    }
    let product = i128::from(amount) * i128::from(numerator);
    let denominator = i128::from(denominator);
    let quotient = product / denominator;
    let remainder = product % denominator;
    let rounded = if 2 * remainder.abs() >= denominator.abs() {
        quotient
            + if (product < 0) == (denominator < 0) {
                1
            } else {
                -1
            }
    } else {
        quotient
    };
    i64::try_from(rounded).unwrap_or(if rounded < 0 { i64::MIN } else { i64::MAX })
}

/// The part of `amount` that covers the time from `now` to the period end.
#[must_use]
pub fn unused_share(
    amount: i64,
    period_start: Timestamp,
    period_end: Timestamp,
    now: Timestamp,
) -> i64 {
    let length = period_end.as_second() - period_start.as_second();
    if length <= 0 {
        return 0;
    }
    let remaining = (period_end.as_second() - now.as_second()).clamp(0, length);
    mul_div_round(amount, remaining, length)
}

/// What an immediate plan change costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proration {
    /// The credit for the unused time of the old price (positive).
    pub credit: i64,
    /// The charge for the remaining time at the new price.
    pub charge: i64,
}

impl Proration {
    /// `charge − credit`: positive is owed, negative is a credit balance.
    #[must_use]
    pub fn net(self) -> i64 {
        self.charge - self.credit
    }

    /// The invoice lines (a credit and a charge, each only when non-zero).
    #[must_use]
    pub fn lines(self, old_plan: &str, new_plan: &str) -> Vec<InvoiceLine> {
        let mut lines = Vec::new();
        if self.charge != 0 {
            lines.push(InvoiceLine::amount(
                LineKind::Proration,
                format!("Remaining time on {new_plan}"),
                Some(new_plan.to_owned()),
                self.charge,
            ));
        }
        if self.credit != 0 {
            lines.push(InvoiceLine::amount(
                LineKind::Proration,
                format!("Unused time on {old_plan}"),
                Some(old_plan.to_owned()),
                -self.credit,
            ));
        }
        lines
    }
}

/// The proration of switching from `old_amount` to `new_amount` (both per period) at `now`, in
/// the period `period_start..period_end`.
#[must_use]
pub fn prorate(
    old_amount: i64,
    new_amount: i64,
    period_start: Timestamp,
    period_end: Timestamp,
    now: Timestamp,
) -> Proration {
    Proration {
        credit: unused_share(old_amount, period_start, period_end, now),
        charge: unused_share(new_amount, period_start, period_end, now),
    }
}

/// Usage beyond the included quantity, billed per unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverageItem {
    /// The feature key.
    pub feature: String,
    /// A description (the feature's name).
    pub description: String,
    /// The usage measured for the period.
    pub used: i64,
    /// The included quantity; `None` bills every unit (metered).
    pub included: Option<i64>,
    /// The price per unit.
    pub unit_price: i64,
}

impl OverageItem {
    /// The billable quantity: `max(0, used − included)`.
    #[must_use]
    pub fn billable(&self) -> i64 {
        (self.used - self.included.unwrap_or(0)).max(0)
    }
}

/// One priced component of a renewal (the plan or an add-on).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PricedItem {
    /// `plan` or `addon`.
    pub kind: LineKind,
    /// The plan key.
    pub key: String,
    /// The display name.
    pub name: String,
    /// The amount per period.
    pub amount: i64,
    /// The quantity.
    pub quantity: i64,
}

/// The lines of an invoice for `periods` periods of `items`, plus `overages` for the period that
/// just ended (charged once, not per period).
#[must_use]
pub fn renewal_lines(
    items: &[PricedItem],
    periods: i64,
    overages: &[OverageItem],
) -> Vec<InvoiceLine> {
    let periods = periods.max(1);
    let mut lines = Vec::new();
    for item in items {
        let quantity = item.quantity.max(0).saturating_mul(periods);
        let description = if periods > 1 {
            format!("{} × {periods} periods", item.name)
        } else {
            item.name.clone()
        };
        lines.push(InvoiceLine::new(
            item.kind,
            description,
            Some(item.key.clone()),
            quantity,
            item.amount,
        ));
    }
    for overage in overages {
        let billable = overage.billable();
        if billable > 0 && overage.unit_price > 0 {
            let kind = if overage.included.is_some() {
                LineKind::Overage
            } else {
                LineKind::Metered
            };
            lines.push(InvoiceLine::new(
                kind,
                overage.description.clone(),
                Some(overage.feature.clone()),
                billable,
                overage.unit_price,
            ));
        }
    }
    lines
}

/// `(subtotal, discount, total)` of `lines`: the positive lines, the credits as a positive number,
/// and what is owed (never below zero).
#[must_use]
pub fn totals(lines: &[InvoiceLine]) -> (i64, i64, i64) {
    let subtotal: i64 = lines
        .iter()
        .filter(|l| l.amount > 0)
        .map(|l| l.amount)
        .sum();
    let discount: i64 = lines
        .iter()
        .filter(|l| l.amount < 0)
        .map(|l| -l.amount)
        .sum();
    (subtotal, discount, (subtotal - discount).max(0))
}

/// A percentage discount line on `subtotal` (half away from zero).
#[must_use]
pub fn percent_discount(subtotal: i64, percent: u32, description: &str) -> InvoiceLine {
    let amount = mul_div_round(subtotal, i64::from(percent.min(100)), 100);
    InvoiceLine::amount(LineKind::Discount, description, None, -amount)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn rounding_is_half_away_from_zero() {
        assert_eq!(mul_div_round(100, 1, 3), 33);
        assert_eq!(mul_div_round(100, 2, 3), 67);
        assert_eq!(mul_div_round(5, 1, 2), 3);
        assert_eq!(mul_div_round(-5, 1, 2), -3);
        assert_eq!(mul_div_round(7, 1, 0), 0);
        assert_eq!(mul_div_round(i64::MAX, 2, 1), i64::MAX);
    }

    #[test]
    fn proration_credits_unused_time() {
        let start = at("2026-04-01T00:00:00Z");
        let end = at("2026-05-01T00:00:00Z"); // 30 days
        let now = at("2026-04-16T00:00:00Z"); // half-way
        let quote = prorate(3_000, 9_000, start, end, now);
        assert_eq!(
            quote,
            Proration {
                credit: 1_500,
                charge: 4_500
            }
        );
        assert_eq!(quote.net(), 3_000);
        let lines = quote.lines("basic", "pro");
        assert_eq!(lines.iter().map(|l| l.amount).sum::<i64>(), 3_000);
        // A downgrade is a credit.
        assert_eq!(prorate(9_000, 3_000, start, end, now).net(), -3_000);
        // Before the period or after its end.
        assert_eq!(
            unused_share(3_000, start, end, at("2026-03-01T00:00:00Z")),
            3_000
        );
        assert_eq!(
            unused_share(3_000, start, end, at("2026-06-01T00:00:00Z")),
            0
        );
        assert_eq!(unused_share(3_000, end, start, now), 0);
    }

    #[test]
    fn renewal_lines_add_up() {
        let items = vec![
            PricedItem {
                kind: LineKind::Plan,
                key: "pro".into(),
                name: "Pro".into(),
                amount: 50_000,
                quantity: 1,
            },
            PricedItem {
                kind: LineKind::Addon,
                key: "seats".into(),
                name: "Seats".into(),
                amount: 1_000,
                quantity: 3,
            },
        ];
        // Extra-student billing: 620 active on a plan including 500, at 100 per student.
        let overages = vec![
            OverageItem {
                feature: "students".into(),
                description: "Extra students".into(),
                used: 620,
                included: Some(500),
                unit_price: 100,
            },
            OverageItem {
                feature: "sms".into(),
                description: "SMS".into(),
                used: 40,
                included: None,
                unit_price: 5,
            },
            OverageItem {
                feature: "under".into(),
                description: "Under".into(),
                used: 10,
                included: Some(500),
                unit_price: 100,
            },
        ];
        let lines = renewal_lines(&items, 2, &overages);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].amount, 100_000);
        assert_eq!(lines[0].description, "Pro × 2 periods");
        assert_eq!(lines[1].amount, 6_000);
        assert_eq!(
            (lines[2].kind, lines[2].quantity, lines[2].amount),
            (LineKind::Overage, 120, 12_000)
        );
        assert_eq!((lines[3].kind, lines[3].amount), (LineKind::Metered, 200));
        let (subtotal, discount, total) = totals(&lines);
        assert_eq!((subtotal, discount, total), (118_200, 0, 118_200));

        let mut with_discount = lines.clone();
        with_discount.push(percent_discount(subtotal, 10, "Promo"));
        assert_eq!(totals(&with_discount), (118_200, 11_820, 106_380));
        // Credits never make a negative total.
        let credit = vec![InvoiceLine::amount(
            LineKind::Proration,
            "credit",
            None,
            -500,
        )];
        assert_eq!(totals(&credit), (0, 500, 0));
    }
}
