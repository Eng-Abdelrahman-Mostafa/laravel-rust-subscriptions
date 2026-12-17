//! Errors raised by the subscriptions layer.

/// Everything that can go wrong while managing plans, subscriptions, usage and invoices.
///
/// Messages are safe to log and to show to an operator: they name keys and ids, never connection
/// strings or payment secrets.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SubscriptionError {
    /// No plan with this key (or id) exists.
    #[error("plan `{0}` was not found")]
    PlanNotFound(String),
    /// No price with this id exists for the plan.
    #[error("price `{0}` was not found")]
    PriceNotFound(String),
    /// No feature with this key exists.
    #[error("feature `{0}` was not found")]
    FeatureNotFound(String),
    /// No subscription with this id exists.
    #[error("subscription `{0}` was not found")]
    SubscriptionNotFound(i64),
    /// No invoice with this id exists.
    #[error("invoice `{0}` was not found")]
    InvoiceNotFound(i64),
    /// A record with this key already exists (plan key, feature key, category slug).
    #[error("`{0}` already exists")]
    AlreadyExists(String),
    /// The subscriber already has a current subscription in the slot.
    #[error("the subscriber already has a current subscription in slot `{slot}` (#{existing})")]
    AlreadySubscribed {
        /// The slot.
        slot: String,
        /// The current subscription's id.
        existing: i64,
    },
    /// The plan isn't offered to this subscriber (inactive, private, another audience, or an
    /// add-on used as a base plan).
    #[error("plan `{0}` is not available to this subscriber")]
    PlanNotAvailable(String),
    /// The operation doesn't apply in the subscription's current state.
    #[error("cannot {action} a subscription that is {status}")]
    InvalidState {
        /// What was attempted.
        action: &'static str,
        /// The subscription's derived status.
        status: String,
    },
    /// The subscriber already used its trial for this scope.
    #[error("the trial for `{0}` was already used")]
    TrialUsed(String),
    /// The plan or feature offers no trial.
    #[error("`{0}` offers no trial")]
    NoTrial(String),
    /// A feature isn't entitled; the decision explains why.
    #[error("feature `{feature}` is not available: {reason}")]
    NotEntitled {
        /// The feature key.
        feature: String,
        /// The reason code.
        reason: String,
    },
    /// Consuming would go over a hard limit.
    #[error(
        "feature `{feature}` quota exceeded (limit {limit}, used {used}, requested {requested})"
    )]
    QuotaExceeded {
        /// The feature key.
        feature: String,
        /// The limit.
        limit: i64,
        /// Already used this period.
        used: i64,
        /// The amount asked for.
        requested: i64,
    },
    /// Two writers changed the same subscription at once; retry the operation.
    #[error("subscription `{0}` was changed concurrently; retry")]
    Conflict(i64),
    /// Amounts in different currencies were combined.
    #[error("currency mismatch: {0} and {1}")]
    CurrencyMismatch(String, String),
    /// An input failed validation.
    #[error("invalid input: {0}")]
    Invalid(String),
    /// The configuration is missing or inconsistent.
    #[error("subscriptions are misconfigured: {0}")]
    Config(String),
    /// The payment gateway refused or failed the charge.
    #[error("payment failed: {0}")]
    Payment(String),
}

impl SubscriptionError {
    /// A short, stable code for the error, for API payloads and logs.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::PlanNotFound(_) => "plan_not_found",
            Self::PriceNotFound(_) => "price_not_found",
            Self::FeatureNotFound(_) => "feature_not_found",
            Self::SubscriptionNotFound(_) => "subscription_not_found",
            Self::InvoiceNotFound(_) => "invoice_not_found",
            Self::AlreadyExists(_) => "already_exists",
            Self::AlreadySubscribed { .. } => "already_subscribed",
            Self::PlanNotAvailable(_) => "plan_not_available",
            Self::InvalidState { .. } => "invalid_state",
            Self::TrialUsed(_) => "trial_used",
            Self::NoTrial(_) => "no_trial",
            Self::NotEntitled { .. } => "not_entitled",
            Self::QuotaExceeded { .. } => "quota_exceeded",
            Self::Conflict(_) => "conflict",
            Self::CurrencyMismatch(..) => "currency_mismatch",
            Self::Invalid(_) => "invalid",
            Self::Config(_) => "config",
            Self::Payment(_) => "payment_failed",
        }
    }
}

/// The crate's result type, using the framework's error so `?` works in handlers and commands.
pub type Result<T, E = laravel::Error> = std::result::Result<T, E>;

/// Find a [`SubscriptionError`] inside a framework error.
#[must_use]
pub fn as_subscription_error(error: &laravel::Error) -> Option<&SubscriptionError> {
    error.downcast_ref::<SubscriptionError>()
}
