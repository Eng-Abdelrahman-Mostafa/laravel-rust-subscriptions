//! Whose records a call works on: the central application's, a tenant's, or whoever is current.
//!
//! Every table of the crate has a `tenant_id` column: `''` for records the central application
//! owns, the tenant's id for a tenant's records. A [`Scope`] picks both the owner and the database
//! connection:
//!
//! | Scope | Owner (`tenant_id`) | Connection |
//! |---|---|---|
//! | [`Scope::Current`] | the current tenant, `''` outside one | whatever is current |
//! | [`Scope::Central`] | `''` | the central connection, even inside a tenant scope |
//! | [`Scope::Tenant(id)`](Scope::Tenant) | `id` | the tenant's connection (its own database with database-per-tenant isolation, the shared one otherwise) |
//!
//! With the `tenancy` feature and a registered `laravel-rust-tenants` service,
//! [`Scope::Central`] runs the work through `Tenancy::central` and [`Scope::Tenant`] through
//! `Tenancy::run` (re-using the current scope when it is already that tenant), so the tables are
//! always read on the connection they were migrated on. Without the feature (or without the
//! service) there is one database: every scope uses the default connection and the `tenant_id`
//! column alone keeps owners apart.
//!
//! Not to be confused with `tenancy::Scope`, the bag tenancy bootstrappers fill.

use std::fmt;
use std::future::Future;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SubscriptionError};

/// Whose records a call works on. See the [module docs](self).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Scope {
    /// The tenant of the surrounding tenancy scope, or the central application outside one.
    #[default]
    Current,
    /// The central application's records, from anywhere (also inside a tenant scope).
    Central,
    /// The records of the tenant with this id, from anywhere.
    Tenant(String),
}

impl Scope {
    /// The records of tenant `id`.
    #[must_use]
    pub fn tenant(id: impl fmt::Display) -> Scope {
        Scope::Tenant(id.to_string())
    }

    /// Parse `central`, `current` or `tenant:<id>` (what [`Display`](fmt::Display) prints).
    ///
    /// # Errors
    ///
    /// [`SubscriptionError::Invalid`] for anything else.
    pub fn parse(value: &str) -> Result<Scope> {
        match value.trim() {
            "central" => Ok(Scope::Central),
            "current" | "" => Ok(Scope::Current),
            other => match other.strip_prefix("tenant:") {
                Some(id) if !id.trim().is_empty() => Ok(Scope::Tenant(id.trim().to_owned())),
                _ => Err(SubscriptionError::Invalid(format!(
                    "unknown scope `{other}` (central, current or tenant:<id>)"
                ))
                .into()),
            },
        }
    }

    /// The owner this scope stands for now: [`Scope::Current`] is resolved against the current
    /// tenant.
    #[must_use]
    pub fn owner(&self) -> Owner {
        match self {
            Scope::Central => Owner::Central,
            Scope::Tenant(id) => Owner::Tenant(id.clone()),
            Scope::Current => Owner::current(),
        }
    }

    /// Run `future` on this scope's connection: through `Tenancy::central` for
    /// [`Scope::Central`], inside the tenant's tenancy scope for [`Scope::Tenant`], as is for
    /// [`Scope::Current`]. See the [module docs](self).
    ///
    /// # Errors
    ///
    /// [`SubscriptionError::Invalid`] when the tenant doesn't exist, or tenancy's errors entering it.
    pub async fn run<F: Future>(&self, future: F) -> Result<F::Output> {
        match self {
            Scope::Current => Ok(future.await),
            Scope::Central => enter_central(future).await,
            Scope::Tenant(id) => enter_tenant(id, future).await,
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scope::Current => f.write_str("current"),
            Scope::Central => f.write_str("central"),
            Scope::Tenant(id) => write!(f, "tenant:{id}"),
        }
    }
}

impl From<Owner> for Scope {
    fn from(owner: Owner) -> Self {
        match owner {
            Owner::Central => Scope::Central,
            Owner::Tenant(id) => Scope::Tenant(id),
        }
    }
}

/// A resolved owner of records: the central application or one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Owner {
    /// The central application (`tenant_id = ''`).
    Central,
    /// A tenant (`tenant_id = <id>`).
    Tenant(String),
}

impl Owner {
    /// The current tenant, or [`Owner::Central`] outside a tenant scope (always without the
    /// `tenancy` feature).
    #[must_use]
    pub fn current() -> Owner {
        #[cfg(feature = "tenancy")]
        if let Some(id) = tenancy::current_id() {
            return Owner::Tenant(id.to_string());
        }
        Owner::Central
    }

    /// The value of the `tenant_id` column: `''` for central.
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Owner::Central => "",
            Owner::Tenant(id) => id,
        }
    }

    /// The owner of a `tenant_id` column value.
    #[must_use]
    pub fn from_key(key: &str) -> Owner {
        if key.is_empty() {
            Owner::Central
        } else {
            Owner::Tenant(key.to_owned())
        }
    }

    /// Whether this is the central application.
    #[must_use]
    pub fn is_central(&self) -> bool {
        matches!(self, Owner::Central)
    }

    /// The tenant id, `None` for central.
    #[must_use]
    pub fn tenant_id(&self) -> Option<&str> {
        match self {
            Owner::Central => None,
            Owner::Tenant(id) => Some(id),
        }
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Owner::Central => f.write_str("central"),
            Owner::Tenant(id) => write!(f, "tenant:{id}"),
        }
    }
}

#[cfg(feature = "tenancy")]
async fn tenancy_instance() -> Option<tenancy::Tenancy> {
    tenancy::Tenancy::current_instance().await.ok()
}

#[cfg(feature = "tenancy")]
async fn enter_central<F: Future>(future: F) -> Result<F::Output> {
    match tenancy_instance().await {
        Some(tenancy) => Ok(tenancy.central(future).await),
        None => Ok(future.await),
    }
}

#[cfg(not(feature = "tenancy"))]
async fn enter_central<F: Future>(future: F) -> Result<F::Output> {
    Ok(future.await)
}

#[cfg(feature = "tenancy")]
async fn enter_tenant<F: Future>(id: &str, future: F) -> Result<F::Output> {
    if tenancy::current_id().is_some_and(|current| current.to_string() == id) {
        return Ok(future.await);
    }
    let Some(tenancy) = tenancy_instance().await else {
        // One database, no tenancy service: the `tenant_id` column keeps owners apart.
        return Ok(future.await);
    };
    let tenant_id = tenancy::TenantId::parse(tenancy.config().id_kind, id)
        .map_err(|error| SubscriptionError::Invalid(format!("tenant id `{id}`: {error}")))?;
    let tenant = tenancy
        .store()
        .find(&tenant_id)
        .await?
        .ok_or_else(|| SubscriptionError::Invalid(format!("tenant {id} doesn't exist")))?;
    Ok(tenancy.run(tenant, future).await?)
}

#[cfg(not(feature = "tenancy"))]
async fn enter_tenant<F: Future>(_id: &str, future: F) -> Result<F::Output> {
    Ok(future.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_parse_and_print() {
        for scope in [Scope::Central, Scope::Current, Scope::tenant(7)] {
            assert_eq!(Scope::parse(&scope.to_string()).unwrap(), scope);
        }
        assert!(Scope::parse("tenant:").is_err());
        assert!(Scope::parse("galaxy").is_err());
        assert_eq!(Scope::default(), Scope::Current);
    }

    #[test]
    fn owners_map_to_the_tenant_column() {
        assert_eq!(Owner::Central.key(), "");
        assert_eq!(Owner::Tenant("7".into()).key(), "7");
        assert_eq!(Owner::from_key(""), Owner::Central);
        assert_eq!(Owner::from_key("7"), Owner::Tenant("7".into()));
        assert_eq!(Scope::Current.owner(), Owner::Central, "outside a tenant");
        assert_eq!(Scope::from(Owner::Tenant("a".into())), Scope::tenant("a"));
        assert_eq!(Owner::Tenant("7".into()).to_string(), "tenant:7");
    }
}
