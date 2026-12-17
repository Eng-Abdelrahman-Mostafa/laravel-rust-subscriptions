//! Subscriptions for Laravel Rust.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod entitlement;
pub mod error;
pub mod lifecycle;
pub mod model;
pub mod period;
pub mod pricing;
pub mod sql;
pub mod subscriber;

pub use config::{Realm, SubscriptionsConfig};
pub use error::{Result, SubscriptionError};
pub use subscriber::{AsSubscriber, Subscriber};
