//! Tenants as subscribers (`tenancy` feature).
//!
//! A tenant is the subscriber `("tenant", <tenant id>)`. Its default audience is its
//! `tenant_type`, so a plan restricted to `audiences(["school"])` is offered only to school
//! tenants (requirement R9) without registering an [`AudienceResolver`](crate::service::AudienceResolver).

use tenancy::{Tenancy, Tenant, TenantId};

use crate::error::Result;
use crate::process::ProcessReport;
use crate::service::Subscriptions;
use crate::subscriber::{AsSubscriber, Subscriber};

/// The subscriber type of tenants.
pub const TENANT: &str = "tenant";

impl AsSubscriber for Tenant {
    fn subscriber(&self) -> Subscriber {
        Subscriber::new(TENANT, &self.id)
    }
}

/// The current tenant as a subscriber, `None` in central context.
#[must_use]
pub fn current_tenant() -> Option<Subscriber> {
    tenancy::current_id().map(|id| Subscriber::new(TENANT, id))
}

/// The default audiences of a subscriber: a tenant's `tenant_type`; for anyone else, the type of
/// the tenant the call runs in (a tenant's users see the plans meant for that kind of tenant).
pub(crate) async fn default_audiences(subscriber: &Subscriber) -> Vec<String> {
    let tenant = if subscriber.kind == TENANT {
        match tenancy::current() {
            Some(current) if current.id.to_string() == subscriber.id => Some((*current).clone()),
            _ => find(&subscriber.id).await,
        }
    } else {
        tenancy::current().map(|current| (*current).clone())
    };
    tenant.and_then(|t| t.tenant_type).into_iter().collect()
}

async fn find(id: &str) -> Option<Tenant> {
    let tenancy = Tenancy::current_instance().await.ok()?;
    let id = TenantId::parse(tenancy.config().id_kind, id).ok()?;
    match tenancy.store().find(&id).await {
        Ok(tenant) => tenant,
        Err(error) => {
            tracing::warn!(%error, "looking up a tenant's type failed");
            None
        }
    }
}

/// The outcome of [`Subscriptions::process_tenants`] for one tenant.
#[derive(Debug)]
#[non_exhaustive]
pub struct TenantRun {
    /// The tenant.
    pub tenant: TenantId,
    /// Its report, or why it failed.
    pub report: std::result::Result<ProcessReport, String>,
}

impl Subscriptions {
    /// Run the scheduled job inside every tenant (or the tenants of `tenant_type`), one at a
    /// time, for a [`Realm::Tenant`](crate::config::Realm::Tenant) configuration where every
    /// tenant keeps its own subscriptions. A failing tenant doesn't stop the others.
    ///
    /// # Errors
    ///
    /// Fails when the tenants can't be listed.
    pub async fn process_tenants(
        &self,
        tenant_type: Option<&str>,
        dry_run: bool,
    ) -> Result<Vec<TenantRun>> {
        let tenancy = Tenancy::current_instance().await?;
        let tenants = tenancy.store().all(tenant_type).await?;
        let mut runs = Vec::with_capacity(tenants.len());
        for tenant in tenants {
            let id = tenant.id.clone();
            let service = self.scoped(crate::Scope::Current);
            let report = match tenancy.run(tenant, service.process(dry_run)).await {
                Ok(Ok(report)) => Ok(report),
                Ok(Err(error)) | Err(error) => Err(error.to_string()),
            };
            runs.push(TenantRun { tenant: id, report });
        }
        Ok(runs)
    }
}
