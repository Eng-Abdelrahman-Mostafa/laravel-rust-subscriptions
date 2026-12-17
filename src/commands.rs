//! The `subscriptions:*` console commands.
//!
//! - `subscriptions:process [--dry-run]` — the scheduled job (schedule it hourly). With the
//!   `tenancy` feature, `--tenants [--type <type>]` runs it inside every tenant.
//! - `subscriptions:show <type> <id>` — a subscriber's subscriptions and features.
//! - `subscriptions:plans` — the catalog.
//! - `subscriptions:prune-usage [--days N]` — delete old usage counters.
//!
//! Every command takes `--scope central|current|tenant:<id>` (default: the service's scope) to
//! work on the central application's or one tenant's records; `subscriptions:process` also
//! takes `--scope all-tenants` (the same as `--tenants`).

use laravel::console::{Console, clap};
use laravel::container::Registrar;

use crate::error::Result;
use crate::process::ProcessReport;
use crate::scope::Scope;
use crate::service::Subscriptions;
use crate::subscriber::Subscriber;

/// Register every command.
pub fn register(app: &mut Registrar) {
    let commands = app.commands();
    commands.add::<ProcessSubscriptions>();
    commands.add::<ShowSubscriber>();
    commands.add::<ListPlans>();
    commands.add::<PruneUsage>();
}

/// The service, in `scope` when one is given.
async fn service_in(scope: Option<&str>) -> Result<Subscriptions> {
    let service = Subscriptions::current().await?;
    Ok(match scope {
        Some(scope) => service.scoped(Scope::parse(scope)?),
        None => service,
    })
}

fn print_report(console: &mut Console, report: &ProcessReport) {
    let rows: Vec<[String; 4]> = report
        .actions
        .iter()
        .map(|a| {
            [
                a.subscription_id.to_string(),
                a.subscriber.to_string(),
                a.action.clone(),
                a.detail.to_string(),
            ]
        })
        .collect();
    if !rows.is_empty() {
        console.table(["Subscription", "Subscriber", "Action", "Detail"], rows);
    }
    for (id, error) in &report.errors {
        console.error(format!("subscription #{id}: {error}"));
    }
    let verb = if report.dry_run { "would run" } else { "ran" };
    console.info(format!(
        "{} subscriptions examined, {} actions {verb}, {} errors",
        report.examined,
        report.actions.len(),
        report.errors.len()
    ));
}

/// Run the scheduled job: resume pauses, apply scheduled changes, renew, persist the status and
/// send reminders.
#[derive(Debug, clap::Parser)]
#[command(name = "subscriptions:process")]
pub struct ProcessSubscriptions {
    /// Show what would happen without changing anything.
    #[arg(long)]
    dry_run: bool,
    /// Run inside every tenant (subscriptions kept in the tenants' databases).
    #[cfg(feature = "tenancy")]
    #[arg(long)]
    tenants: bool,
    /// With `--tenants`, only tenants of this type.
    #[cfg(feature = "tenancy")]
    #[arg(long = "type", value_name = "TYPE")]
    tenant_type: Option<String>,
    /// `central`, `current`, `tenant:<id>` or (with `tenancy`) `all-tenants`.
    #[arg(long)]
    scope: Option<String>,
}

#[laravel::console::command]
impl ProcessSubscriptions {
    async fn handle(self, console: &mut Console) -> Result<u8> {
        let all_tenants = self.scope.as_deref() == Some("all-tenants");
        #[cfg(feature = "tenancy")]
        if self.tenants || all_tenants {
            let service = Subscriptions::current().await?;
            let runs = service
                .process_tenants(self.tenant_type.as_deref(), self.dry_run)
                .await?;
            let mut failed = 0;
            for run in runs {
                match run.report {
                    Ok(report) => {
                        console.line(format!("tenant {}:", run.tenant));
                        print_report(console, &report);
                        if !report.errors.is_empty() {
                            failed += 1;
                        }
                    }
                    Err(error) => {
                        failed += 1;
                        console.error(format!("tenant {}: {error}", run.tenant));
                    }
                }
            }
            return Ok(u8::from(failed > 0));
        }
        #[cfg(not(feature = "tenancy"))]
        if all_tenants {
            console.error("--scope all-tenants needs the tenancy feature");
            return Ok(1);
        }
        let service = service_in(self.scope.as_deref()).await?;
        let report = service.process(self.dry_run).await?;
        print_report(console, &report);
        Ok(u8::from(!report.errors.is_empty()))
    }
}

/// Show a subscriber's subscriptions and features.
#[derive(Debug, clap::Parser)]
#[command(name = "subscriptions:show")]
pub struct ShowSubscriber {
    /// The subscriber type (`tenant`, `user`, …).
    kind: String,
    /// The subscriber id.
    id: String,
    /// Print the snapshot as JSON.
    #[arg(long)]
    json: bool,
    /// `central`, `current` or `tenant:<id>`.
    #[arg(long)]
    scope: Option<String>,
}

#[laravel::console::command]
impl ShowSubscriber {
    async fn handle(self, console: &mut Console) -> Result<u8> {
        let service = service_in(self.scope.as_deref()).await?;
        let subscriber = Subscriber::new(self.kind, self.id);
        let snapshot = service.snapshot(&subscriber).await?;
        if self.json {
            console.line(serde_json::to_string_pretty(&snapshot)?);
            return Ok(0);
        }
        let rows: Vec<[String; 5]> = snapshot
            .subscriptions
            .iter()
            .map(|s| {
                [
                    s.id.to_string(),
                    s.slot.clone(),
                    s.plan.clone(),
                    s.lifecycle.status.to_string(),
                    s.lifecycle
                        .period_end
                        .map(|end| end.to_string())
                        .unwrap_or_else(|| "never".into()),
                ]
            })
            .collect();
        if rows.is_empty() {
            console.warn(format!("{subscriber} has no subscription"));
        } else {
            console.table(["ID", "Slot", "Plan", "Status", "Period end"], rows);
        }
        let rows: Vec<[String; 5]> = snapshot
            .features
            .values()
            .map(|d| {
                let limit = if d.unlimited {
                    "unlimited".to_owned()
                } else {
                    d.limit.map(|l| l.to_string()).unwrap_or_default()
                };
                [
                    d.feature.clone(),
                    if d.source.is_some() { "yes" } else { "no" }.to_owned(),
                    limit,
                    d.used.map(|u| u.to_string()).unwrap_or_default(),
                    d.reason.map(|r| r.to_string()).unwrap_or_default(),
                ]
            })
            .collect();
        console.table(["Feature", "Granted", "Limit", "Used", "Reason"], rows);
        Ok(0)
    }
}

/// List the plans and their prices.
#[derive(Debug, clap::Parser)]
#[command(name = "subscriptions:plans")]
pub struct ListPlans {
    /// Include superseded versions and inactive plans.
    #[arg(long)]
    all: bool,
    /// `central`, `current` or `tenant:<id>`.
    #[arg(long)]
    scope: Option<String>,
}

#[laravel::console::command]
impl ListPlans {
    async fn handle(self, console: &mut Console) -> Result<u8> {
        let service = service_in(self.scope.as_deref()).await?;
        let catalog = service.catalog().await?;
        let locale = service.settings().await?.locale.clone();
        let rows: Vec<[String; 6]> = catalog
            .plans
            .iter()
            .filter(|p| self.all || p.is_latest && p.is_active)
            .map(|p| {
                let prices = catalog
                    .prices_of(p.id)
                    .iter()
                    .filter(|price| self.all || price.active)
                    .map(|price| {
                        format!(
                            "{} {} / {} {}",
                            price.amount, price.currency, price.interval_count, price.interval_unit
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                [
                    p.key.clone(),
                    p.display_name(&locale),
                    p.kind.to_string(),
                    p.version.to_string(),
                    if p.is_active { "yes" } else { "no" }.to_owned(),
                    prices,
                ]
            })
            .collect();
        console.table(
            [
                "Key",
                "Name",
                "Kind",
                "Version",
                "Active",
                "Prices (minor units)",
            ],
            rows,
        );
        Ok(0)
    }
}

/// Delete usage counters of old periods.
#[derive(Debug, clap::Parser)]
#[command(name = "subscriptions:prune-usage")]
pub struct PruneUsage {
    /// Keep counters of periods that ended in the last N days.
    #[arg(long, default_value_t = 400)]
    days: u32,
    /// `central`, `current` or `tenant:<id>`.
    #[arg(long)]
    scope: Option<String>,
}

#[laravel::console::command]
impl PruneUsage {
    async fn handle(self, console: &mut Console) -> Result<u8> {
        let service = service_in(self.scope.as_deref()).await?;
        let deleted = service.prune_usage(self.days).await?;
        console.info(format!("{deleted} usage counters deleted"));
        Ok(0)
    }
}
