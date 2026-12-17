//! Subscriptions for Laravel Rust.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod billing;
pub mod catalog;
pub mod commands;
pub mod config;
pub mod entitlement;
pub mod entitlements;
pub mod error;
pub mod events;
pub mod gates;
pub mod http;
pub mod integrations;
pub mod lifecycle;
pub mod migrations;
pub mod model;
pub mod overrides;
pub mod period;
pub mod pricing;
pub mod process;
pub mod provider;
pub mod scope;
pub mod service;
pub mod sql;
pub mod store;
pub mod subscriber;
pub mod subscribing;

// Compile every example in the README as a doctest.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

pub use config::{Realm, SubscriptionsConfig, SubscriptionsSettings};
pub use error::{Result, SubscriptionError};
pub use scope::{Owner, Scope};
pub use service::{Catalog, ChargeOutcome, Subscriptions, SubscriptionsBuilder};
pub use subscriber::{AsSubscriber, Subscriber};
