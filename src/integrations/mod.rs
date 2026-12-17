//! Optional integrations with the sibling packages.
//!
//! - [`tenancy`] (`tenancy` feature): tenants as subscribers, the tenant type as the default
//!   audience, and running the scheduled job in every tenant.
//! - [`money`] (`money` feature): prices and invoices as exact `money::Money`, currency
//!   validation, conversion of a plan's price into another currency, and formatting.

#[cfg(feature = "money")]
pub mod money;
#[cfg(feature = "tenancy")]
pub mod tenancy;
