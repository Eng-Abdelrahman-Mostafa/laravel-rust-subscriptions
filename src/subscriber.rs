//! Who holds a subscription: any `(type, id)` pair.
//!
//! A subscriber can be a tenant, a user, a student, a team or anything else the application has.
//! Ids are kept as strings because tenant ids may be integers, strings or UUIDs.
//!
//! ```
//! use subscriptions::{AsSubscriber, Subscriber};
//!
//! struct Student { id: i64 }
//!
//! impl AsSubscriber for Student {
//!     fn subscriber(&self) -> Subscriber {
//!         Subscriber::new("student", self.id)
//!     }
//! }
//!
//! assert_eq!(Student { id: 7 }.subscriber().to_string(), "student:7");
//! ```

use std::fmt;

use serde::{Deserialize, Serialize};

/// A polymorphic subscriber.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Subscriber {
    /// The subscriber type: `tenant`, `user`, `student`, `team`, ...
    #[serde(rename = "type")]
    pub kind: String,
    /// The subscriber's id, as text.
    pub id: String,
}

impl Subscriber {
    /// A subscriber of `kind` with `id`.
    #[must_use]
    pub fn new(kind: impl Into<String>, id: impl ToString) -> Self {
        Self {
            kind: kind.into(),
            id: id.to_string(),
        }
    }

    /// A key safe to use in cache keys: `kind:id` with the id's `:` escaped.
    #[must_use]
    pub fn cache_key(&self) -> String {
        format!("{}:{}", self.kind, self.id.replace(':', "%3A"))
    }
}

impl fmt::Display for Subscriber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind, self.id)
    }
}

/// Turns an application type into a [`Subscriber`].
pub trait AsSubscriber {
    /// The subscriber this value stands for.
    fn subscriber(&self) -> Subscriber;
}

impl AsSubscriber for Subscriber {
    fn subscriber(&self) -> Subscriber {
        self.clone()
    }
}

impl<T: AsSubscriber + ?Sized> AsSubscriber for &T {
    fn subscriber(&self) -> Subscriber {
        (**self).subscriber()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_and_escapes() {
        let subscriber = Subscriber::new("tenant", "a:b");
        assert_eq!(subscriber.to_string(), "tenant:a:b");
        assert_eq!(subscriber.cache_key(), "tenant:a%3Ab");
        assert_eq!(Subscriber::new("user", 42).id, "42");
        let json = serde_json::to_value(&subscriber).unwrap();
        assert_eq!(json, serde_json::json!({"type": "tenant", "id": "a:b"}));
    }
}
