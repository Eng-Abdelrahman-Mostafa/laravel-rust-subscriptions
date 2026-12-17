//! HTTP middleware and handlers (requirements R34, R35).
//!
//! ```no_run
//! use subscriptions::http::{ConsumeFeature, RequireFeature, RequireSubscription, snapshot_handler};
//! # async fn grade() -> &'static str { "" }
//! # async fn ask() -> &'static str { "" }
//!
//! # laravel::Application::configure().with_routing(|routing, _| { routing.routes(|route| {
//! route.middleware(RequireSubscription::new()).group(|route| {
//!     route.middleware(RequireFeature::new("ai_grading")).group(|route| {
//!         route.post("/grade", grade);
//!     });
//!     route.middleware(ConsumeFeature::new("ai_credits", 1)).group(|route| {
//!         route.post("/ask", ask);
//!     });
//!     route.get("/entitlements", snapshot_handler);
//! });
//! # }); });
//! ```
//!
//! A denial is always JSON:
//!
//! ```json
//! {"success": false, "message": "…",
//!  "data": {"code": "QUOTA_EXCEEDED", "reason": "quota_exceeded", "feature": "ai_credits",
//!           "display": "locked_teaser", "limit": 100, "used": 100, "remaining": 0,
//!           "resets_at": "…", "upsell": {…}, "trial": {…}, "lifecycle": {…}}}
//! ```
//!
//! with the status from [`HttpConfig`](crate::config::HttpConfig) (403 / 429 / 403 / 423 by
//! default, never 402).

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use laravel::http::{IntoResponse as _, Json, Middleware, Next, Request, Response};
use serde_json::{Value as Json_, json};

use crate::entitlement::{Decision, Reason};
use crate::error::{Result, SubscriptionError};
use crate::lifecycle::Derived;
use crate::scope::Scope;
use crate::service::Subscriptions;
use crate::subscriber::Subscriber;
use crate::subscribing::DEFAULT_SLOT;

/// The stable denial codes.
pub mod codes {
    /// The plan doesn't include the feature (or an override turned it off).
    pub const FEATURE_LOCKED: &str = "FEATURE_LOCKED";
    /// The feature's limit is used up.
    pub const QUOTA_EXCEEDED: &str = "QUOTA_EXCEEDED";
    /// The subscriber has no subscription.
    pub const SUBSCRIPTION_REQUIRED: &str = "SUBSCRIPTION_REQUIRED";
    /// The subscription is suspended, paused or expired.
    pub const SUBSCRIPTION_INACTIVE: &str = "SUBSCRIPTION_INACTIVE";
    /// The request has no subscriber (not signed in).
    pub const SUBSCRIBER_UNKNOWN: &str = "SUBSCRIBER_UNKNOWN";
}

/// Finds the subscriber of a request.
#[async_trait]
pub trait SubscriberResolver: Send + Sync {
    /// The subscriber, `None` for a guest.
    async fn resolve(&self, request: &Request) -> Result<Option<Subscriber>>;
}

/// The signed-in user, as the subscriber `(kind, user id)`.
#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    kind: String,
}

impl AuthenticatedUser {
    /// Users are subscribers of type `kind` (`"user"`, `"student"`).
    #[must_use]
    pub fn new(kind: impl Into<String>) -> Self {
        Self { kind: kind.into() }
    }
}

impl Default for AuthenticatedUser {
    fn default() -> Self {
        Self::new("user")
    }
}

#[async_trait]
impl SubscriberResolver for AuthenticatedUser {
    async fn resolve(&self, request: &Request) -> Result<Option<Subscriber>> {
        let Some((id, _)) = laravel_http::auth::user_id(request).await? else {
            return Ok(None);
        };
        let id = match id {
            Json_::String(text) => text,
            other => other.to_string(),
        };
        Ok(Some(Subscriber::new(self.kind.clone(), id)))
    }
}

/// A closure that reads the subscriber from the request (a team header checked by an earlier
/// middleware, a route parameter, …).
pub struct FromRequest<F>(pub F);

#[async_trait]
impl<F> SubscriberResolver for FromRequest<F>
where
    F: Fn(&Request) -> Option<Subscriber> + Send + Sync,
{
    async fn resolve(&self, request: &Request) -> Result<Option<Subscriber>> {
        Ok((self.0)(request))
    }
}

/// The tenant the request runs in (`tenancy` feature): place the middleware after
/// `InitializeTenancy`.
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone, Copy, Default)]
pub struct CurrentTenant;

#[cfg(feature = "tenancy")]
#[async_trait]
impl SubscriberResolver for CurrentTenant {
    async fn resolve(&self, _request: &Request) -> Result<Option<Subscriber>> {
        Ok(crate::integrations::tenancy::current_tenant())
    }
}

/// Shared middleware settings: the service and the resolver.
#[derive(Clone)]
struct Setup {
    service: Option<Subscriptions>,
    resolver: Arc<dyn SubscriberResolver>,
    scope: Option<Scope>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            service: None,
            resolver: Arc::new(AuthenticatedUser::default()),
            scope: None,
        }
    }
}

impl Setup {
    async fn service(&self) -> Result<Subscriptions> {
        let service = match &self.service {
            Some(service) => service.clone(),
            None => Subscriptions::current().await?,
        };
        Ok(match &self.scope {
            Some(scope) => service.scoped(scope.clone()),
            None => service,
        })
    }

    /// The subscriber: one an earlier middleware stored in the request, else the resolver's.
    async fn subscriber(&self, request: &Request) -> Result<Option<Subscriber>> {
        if let Some(subscriber) = request.extension::<Subscriber>() {
            return Ok(Some(subscriber.clone()));
        }
        self.resolver.resolve(request).await
    }
}

macro_rules! setup_methods {
    () => {
        /// Use this service instead of the application's.
        #[must_use]
        pub fn service(mut self, service: Subscriptions) -> Self {
            self.setup.service = Some(service);
            self
        }

        /// Find the subscriber with `resolver` (default: the signed-in user as `"user"`).
        #[must_use]
        pub fn resolver(mut self, resolver: impl SubscriberResolver + 'static) -> Self {
            self.setup.resolver = Arc::new(resolver);
            self
        }

        /// The signed-in user as a subscriber of type `kind`.
        #[must_use]
        pub fn users(self, kind: impl Into<String>) -> Self {
            self.resolver(AuthenticatedUser::new(kind))
        }

        /// Check against this scope's plans and subscriptions instead of the service's: with
        /// `Scope::Central` and the [`CurrentTenant`] resolver, a tenant's route is gated on the
        /// plan the tenant bought from the platform.
        #[must_use]
        pub fn scope(mut self, scope: Scope) -> Self {
            self.setup.scope = Some(scope);
            self
        }
    };
}

/// A JSON denial in the package envelope.
pub fn denial(status: u16, code: &str, message: &str, data: Json_) -> Response {
    let mut data = match data {
        Json_::Object(map) => Json_::Object(map),
        _ => json!({}),
    };
    data["code"] = json!(code);
    Json(json!({"success": false, "message": message, "data": data}))
        .into_response()
        .with_status(status)
}

/// The denial response for a denied decision.
pub fn decision_denial(
    service: &Subscriptions,
    decision: &Decision,
    requested: i64,
    lifecycle: Option<&Derived>,
) -> Response {
    let http = service.effective_config().http.clone();
    let (status, code, message) = match decision.reason {
        Some(Reason::QuotaExceeded) => (
            http.quota_exceeded,
            codes::QUOTA_EXCEEDED,
            "The limit of this feature is used up.",
        ),
        Some(Reason::NoSubscription) => (
            http.subscription_required,
            codes::SUBSCRIPTION_REQUIRED,
            "A subscription is required for this feature.",
        ),
        Some(Reason::SubscriptionInactive) => (
            http.subscription_inactive,
            codes::SUBSCRIPTION_INACTIVE,
            "The subscription is not active.",
        ),
        _ => (
            http.feature_locked,
            codes::FEATURE_LOCKED,
            "This feature is not included in the plan.",
        ),
    };
    denial(
        status,
        code,
        message,
        json!({
            "reason": decision.reason.map(Reason::as_str),
            "feature": decision.feature,
            "display": decision.display,
            "visible": decision.visible,
            "limit": decision.limit,
            "used": decision.used,
            "remaining": decision.remaining,
            "requested": requested,
            "resets_at": decision.resets_at,
            "upsell": decision.upsell,
            "trial": decision.trial,
            "lifecycle": lifecycle,
        }),
    )
}

/// The envelope for an error returned by this package (`QuotaExceeded`, `NotEntitled`, …), or
/// `None` for any other error. Use it in an exception handler or a handler's `map_err`.
#[must_use]
pub fn error_response(service: &Subscriptions, error: &laravel::Error) -> Option<Response> {
    let error = crate::error::as_subscription_error(error)?;
    let http = service.effective_config().http.clone();
    let response = match error {
        SubscriptionError::QuotaExceeded {
            feature,
            limit,
            used,
            requested,
        } => denial(
            http.quota_exceeded,
            codes::QUOTA_EXCEEDED,
            &error.to_string(),
            json!({"reason": "quota_exceeded", "feature": feature, "limit": limit, "used": used, "requested": requested, "remaining": (limit - used).max(0)}),
        ),
        SubscriptionError::NotEntitled { feature, reason } => {
            let (status, code) = match reason.as_str() {
                "no_subscription" => (http.subscription_required, codes::SUBSCRIPTION_REQUIRED),
                "subscription_inactive" => {
                    (http.subscription_inactive, codes::SUBSCRIPTION_INACTIVE)
                }
                _ => (http.feature_locked, codes::FEATURE_LOCKED),
            };
            denial(
                status,
                code,
                &error.to_string(),
                json!({"reason": reason, "feature": feature}),
            )
        }
        other => {
            let status = match other {
                SubscriptionError::PlanNotFound(_)
                | SubscriptionError::PriceNotFound(_)
                | SubscriptionError::FeatureNotFound(_)
                | SubscriptionError::SubscriptionNotFound(_)
                | SubscriptionError::InvoiceNotFound(_) => 404,
                SubscriptionError::AlreadyExists(_)
                | SubscriptionError::AlreadySubscribed { .. }
                | SubscriptionError::InvalidState { .. }
                | SubscriptionError::TrialUsed(_)
                | SubscriptionError::Conflict(_) => 409,
                SubscriptionError::Payment(_) => 502,
                SubscriptionError::Config(_) => 500,
                _ => 422,
            };
            Json(json!({"success": false, "message": other.to_string(), "data": {"code": other.code()}}))
                .into_response()
                .with_status(status)
        }
    };
    Some(response)
}

async fn default_lifecycle(service: &Subscriptions, subscriber: &Subscriber) -> Option<Derived> {
    match service.subscription_in(subscriber, DEFAULT_SLOT).await {
        Ok(view) => view.map(|v| v.state),
        Err(_) => None,
    }
}

fn unknown_subscriber(service: &Subscriptions) -> Response {
    denial(
        service.effective_config().http.subscriber_unknown,
        codes::SUBSCRIBER_UNKNOWN,
        "Sign in to use this feature.",
        json!({}),
    )
}

/// Lets the request through only when the subscriber may use a feature (one unit by default,
/// nothing consumed). The decision is stored in the request for the handler
/// (`request.extension::<Decision>()`), with the [`Subscriber`].
#[derive(Clone)]
pub struct RequireFeature {
    feature: String,
    amount: i64,
    setup: Setup,
}

impl RequireFeature {
    /// Require `feature`.
    #[must_use]
    pub fn new(feature: impl Into<String>) -> Self {
        Self {
            feature: feature.into(),
            amount: 1,
            setup: Setup::default(),
        }
    }

    /// Require room for `amount` units (0: only that the feature is granted).
    #[must_use]
    pub fn amount(mut self, amount: i64) -> Self {
        self.amount = amount.max(0);
        self
    }

    setup_methods!();

    async fn run(self, mut request: Request, next: Next) -> Result<Response> {
        let service = self.setup.service().await?;
        let Some(subscriber) = self.setup.subscriber(&request).await? else {
            return service
                .enter(async { Ok(unknown_subscriber(&service)) })
                .await;
        };
        let decision = service
            .check_amount(&subscriber, &self.feature, self.amount)
            .await?;
        if !decision.allowed {
            let lifecycle = default_lifecycle(&service, &subscriber).await;
            return service
                .enter(async {
                    Ok(decision_denial(
                        &service,
                        &decision,
                        self.amount,
                        lifecycle.as_ref(),
                    ))
                })
                .await;
        }
        request.extensions_mut().insert(subscriber);
        request.extensions_mut().insert(decision);
        Ok(next.run(request).await)
    }
}

impl Middleware for RequireFeature {
    fn handle(
        &self,
        request: Request,
        next: Next,
    ) -> impl Future<Output = Result<Response>> + Send {
        let this = self.clone();
        async move { this.run(request, next).await }
    }
}

/// Uses `amount` units of a feature atomically before the handler runs, and gives them back when
/// the handler answers with an error status (by default 400 and up). The `Idempotency-Key` header,
/// when present, makes a retried request count once.
#[derive(Clone)]
pub struct ConsumeFeature {
    feature: String,
    amount: i64,
    release_from: Option<u16>,
    idempotency_header: Option<String>,
    setup: Setup,
}

impl ConsumeFeature {
    /// Consume `amount` units of `feature` per request.
    #[must_use]
    pub fn new(feature: impl Into<String>, amount: i64) -> Self {
        Self {
            feature: feature.into(),
            amount: amount.max(1),
            release_from: Some(400),
            idempotency_header: Some("idempotency-key".into()),
            setup: Setup::default(),
        }
    }

    /// Give the units back for responses with a status of `status` or more (`None`: never).
    #[must_use]
    pub fn release_from(mut self, status: Option<u16>) -> Self {
        self.release_from = status;
        self
    }

    /// Read the idempotency key from `header` (`None`: no idempotency).
    #[must_use]
    pub fn idempotency_header(mut self, header: Option<&str>) -> Self {
        self.idempotency_header = header.map(str::to_ascii_lowercase);
        self
    }

    setup_methods!();

    async fn run(self, mut request: Request, next: Next) -> Result<Response> {
        let service = self.setup.service().await?;
        let Some(subscriber) = self.setup.subscriber(&request).await? else {
            return service
                .enter(async { Ok(unknown_subscriber(&service)) })
                .await;
        };
        let key = self
            .idempotency_header
            .as_deref()
            .and_then(|name| request.header(name))
            .map(|value| format!("http:{value}"));
        let decision = service
            .try_consume(&subscriber, &self.feature, self.amount, key.as_deref())
            .await?;
        if !decision.allowed {
            let lifecycle = default_lifecycle(&service, &subscriber).await;
            return service
                .enter(async {
                    Ok(decision_denial(
                        &service,
                        &decision,
                        self.amount,
                        lifecycle.as_ref(),
                    ))
                })
                .await;
        }
        request.extensions_mut().insert(subscriber.clone());
        request.extensions_mut().insert(decision);
        let response = next.run(request).await;
        if let Some(from) = self.release_from
            && response.status().as_u16() >= from
            && key.is_none()
            && let Err(error) = service
                .release(&subscriber, &self.feature, self.amount)
                .await
        {
            laravel::report(error);
        }
        Ok(response)
    }
}

impl Middleware for ConsumeFeature {
    fn handle(
        &self,
        request: Request,
        next: Next,
    ) -> impl Future<Output = Result<Response>> + Send {
        let this = self.clone();
        async move { this.run(request, next).await }
    }
}

/// Lets the request through only with an entitled subscription (in a slot, or of some plan
/// families).
#[derive(Clone)]
pub struct RequireSubscription {
    slot: Option<String>,
    plans: Vec<String>,
    setup: Setup,
}

impl Default for RequireSubscription {
    fn default() -> Self {
        Self::new()
    }
}

impl RequireSubscription {
    /// Any entitled subscription, in any slot.
    #[must_use]
    pub fn new() -> Self {
        Self {
            slot: None,
            plans: Vec::new(),
            setup: Setup::default(),
        }
    }

    /// Only a subscription in `slot`.
    #[must_use]
    pub fn slot(mut self, slot: impl Into<String>) -> Self {
        self.slot = Some(slot.into());
        self
    }

    /// Only a subscription to one of these plan families (or version keys).
    #[must_use]
    pub fn plans<I, S>(mut self, plans: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.plans = plans.into_iter().map(Into::into).collect();
        self
    }

    setup_methods!();

    async fn run(self, mut request: Request, next: Next) -> Result<Response> {
        let service = self.setup.service().await?;
        let Some(subscriber) = self.setup.subscriber(&request).await? else {
            return service
                .enter(async { Ok(unknown_subscriber(&service)) })
                .await;
        };
        let views = service.subscriptions_of(&subscriber).await?;
        let matching: Vec<_> = views
            .into_iter()
            .filter(|v| {
                self.slot
                    .as_ref()
                    .is_none_or(|slot| v.subscription.slot == *slot)
            })
            .filter(|v| {
                self.plans.is_empty()
                    || self
                        .plans
                        .iter()
                        .any(|p| *p == v.plan.family || *p == v.plan.key)
            })
            .collect();
        let http = service.settings().await?.http.clone();
        if let Some(view) = matching.iter().find(|v| v.state.entitled) {
            request.extensions_mut().insert(subscriber);
            request.extensions_mut().insert(view.state.clone());
            return Ok(next.run(request).await);
        }
        if let Some(view) = matching.first() {
            return Ok(denial(
                http.subscription_inactive,
                codes::SUBSCRIPTION_INACTIVE,
                "The subscription is not active.",
                json!({"reason": "subscription_inactive", "plan": view.plan.key, "lifecycle": view.state}),
            ));
        }
        Ok(denial(
            http.subscription_required,
            codes::SUBSCRIPTION_REQUIRED,
            "A subscription is required.",
            json!({"reason": "no_subscription", "plans": self.plans, "slot": self.slot}),
        ))
    }
}

impl Middleware for RequireSubscription {
    fn handle(
        &self,
        request: Request,
        next: Next,
    ) -> impl Future<Output = Result<Response>> + Send {
        let this = self.clone();
        async move { this.run(request, next).await }
    }
}

/// Stores the request's subscriber in the request (for handlers and later middleware) without
/// checking anything; guests pass through without one.
#[derive(Clone, Default)]
pub struct ResolveSubscriber {
    setup: Setup,
}

impl ResolveSubscriber {
    /// The signed-in user as `"user"` by default.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    setup_methods!();
}

impl Middleware for ResolveSubscriber {
    fn handle(
        &self,
        mut request: Request,
        next: Next,
    ) -> impl Future<Output = Result<Response>> + Send {
        let this = self.clone();
        async move {
            if let Some(subscriber) = this.setup.subscriber(&request).await? {
                request.extensions_mut().insert(subscriber);
            }
            Ok(next.run(request).await)
        }
    }
}

/// `GET` handler: the entitlement [`Snapshot`](crate::entitlements::Snapshot) of the request's
/// subscriber (stored by [`ResolveSubscriber`] or another middleware of this module, else the
/// signed-in user as `"user"`), as `{"success": true, "data": {…}}`.
///
/// # Errors
///
/// Fails when the service isn't registered or the database can't be read.
pub async fn snapshot_handler(request: Request) -> Result<Response> {
    let service = Subscriptions::current().await?;
    let subscriber = match request.extension::<Subscriber>() {
        Some(subscriber) => Some(subscriber.clone()),
        None => AuthenticatedUser::default().resolve(&request).await?,
    };
    let Some(subscriber) = subscriber else {
        return Ok(unknown_subscriber(&service));
    };
    let snapshot = service.snapshot(&subscriber).await?;
    Ok(Json(json!({"success": true, "data": snapshot})).into_response())
}
