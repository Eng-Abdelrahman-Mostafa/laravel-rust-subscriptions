//! The service provider.
//!
//! ```no_run
//! # use laravel::Application;
//! # use subscriptions::provider::SubscriptionsServiceProvider;
//! # use subscriptions::{ChargeOutcome, Subscriber, model::Invoice, period::Window};
//! # struct MyGateway;
//! # #[async_trait::async_trait]
//! # impl subscriptions::service::PaymentGateway for MyGateway {
//! #     async fn charge(&self, _: &Invoice) -> subscriptions::Result<ChargeOutcome> {
//! #         Ok(ChargeOutcome::Pending { url: None })
//! #     }
//! # }
//! # struct StorageMeter;
//! # #[async_trait::async_trait]
//! # impl subscriptions::service::Meter for StorageMeter {
//! #     async fn measure(&self, _: &Subscriber, _: &Window) -> subscriptions::Result<i64> { Ok(0) }
//! # }
//! Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(SubscriptionsServiceProvider::new().configure(|builder| {
//!             builder.gateway(MyGateway).meter("storage_bytes", StorageMeter)
//!         }));
//!     })
//! # ;
//! ```
//!
//! It reads [`SubscriptionsConfig`] from the environment (unless the application set one),
//! registers [`Subscriptions`] as a singleton, adds the migrations, and registers the
//! `subscriptions:*` commands. Schedule the job in the application:
//!
//! ```no_run
//! # laravel::Application::configure().with_schedule(|schedule, _| {
//! schedule.command("subscriptions:process").hourly();
//! # });
//! ```

use std::sync::Arc;

use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;

use crate::config::SubscriptionsConfig;
use crate::error::Result;
use crate::service::{Subscriptions, SubscriptionsBuilder};

type Configure = Arc<dyn Fn(SubscriptionsBuilder) -> SubscriptionsBuilder + Send + Sync>;

/// Registers the subscriptions service, its migrations and commands.
#[derive(Clone)]
pub struct SubscriptionsServiceProvider {
    configure: Configure,
    migrations: bool,
}

impl std::fmt::Debug for SubscriptionsServiceProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionsServiceProvider")
            .field("migrations", &self.migrations)
            .finish_non_exhaustive()
    }
}

impl Default for SubscriptionsServiceProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl SubscriptionsServiceProvider {
    /// The provider with no gateway, meters, conditions or audience resolver.
    #[must_use]
    pub fn new() -> Self {
        Self {
            configure: Arc::new(|builder| builder),
            migrations: true,
        }
    }

    /// Register the gateway, meters, conditions and audience resolver.
    #[must_use]
    pub fn configure(
        mut self,
        configure: impl Fn(SubscriptionsBuilder) -> SubscriptionsBuilder + Send + Sync + 'static,
    ) -> Self {
        self.configure = Arc::new(configure);
        self
    }

    /// Don't add the migrations to the application's (when the tables live in the tenants'
    /// databases, add [`crate::migrations::all`] to the tenant migrations instead).
    #[must_use]
    pub fn without_migrations(mut self) -> Self {
        self.migrations = false;
        self
    }
}

impl ServiceProvider for SubscriptionsServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        if config.get::<SubscriptionsConfig>().is_none() {
            config.set(SubscriptionsConfig::from_env(env));
        }
    }

    fn register(&self, app: &mut Registrar) {
        let configure = Arc::clone(&self.configure);
        app.singleton(move |container: Container| {
            let configure = Arc::clone(&configure);
            async move {
                let config = container.config().section::<SubscriptionsConfig>().clone();
                Ok(configure(Subscriptions::builder(config)).build())
            }
        });
        if self.migrations {
            app.migrations().add(crate::migrations::all());
        }
        crate::commands::register(app);
    }

    async fn boot(&self, app: &Container) -> Result<()> {
        // Fail at boot, not on the first request, when the configuration is unusable.
        let service = app.resolve::<Subscriptions>().await?;
        crate::migrations::validate(service.config())?;
        Ok(())
    }
}
