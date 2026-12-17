//! Content gating (requirements R36–R40): any `(item_type, item_id)` — a course, a section, a
//! lesson, an exam — can require a subscription, one of a set of plans, or a feature, unlock on a
//! drip schedule, last a number of days, offer a free preview, and depend on named conditions.
//!
//! The answer is an action a course page can render directly:
//! `access`, `preview`, `enroll`, `renew`, `locked`, `coming_soon`.

use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::entitlement::{Resolution, Upsell, resolve};
use crate::error::{Result, SubscriptionError};
use crate::events::EventKind;
use crate::model::{GatedItem, ItemEffect, ItemOverride, PlanKind, Requirement, Subscription};
use crate::period::add_days;
use crate::service::{Catalog, Subscriptions};
use crate::subscriber::Subscriber;

/// What the subscriber can do with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AccessAction {
    /// Open it.
    Access,
    /// Open its free preview only.
    Preview,
    /// Subscribe to get it (no subscription grants it).
    Enroll,
    /// Renew: a subscription grants it but isn't entitled now (grace ran out, suspended, access
    /// days over).
    Renew,
    /// Locked by an operator or a condition.
    Locked,
    /// Not unlocked yet (drip, scheduled release).
    ComingSoon,
}

impl AccessAction {
    fn rank(self) -> u8 {
        match self {
            Self::Access => 6,
            Self::ComingSoon => 5,
            Self::Locked => 4,
            Self::Renew => 3,
            Self::Preview => 2,
            Self::Enroll => 1,
        }
    }
}

/// The answer to "can this subscriber open this item".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Access {
    /// What to show.
    pub action: AccessAction,
    /// Whether the full item can be opened now.
    pub allowed: bool,
    /// Why not (`not_subscribed`, `subscription_inactive`, `locked`, `drip`, `scheduled`,
    /// `access_expired`, a condition's reason).
    pub reason: Option<String>,
    /// When it unlocks (`coming_soon`).
    pub unlocks_at: Option<Timestamp>,
    /// When access ends (follows the subscription's current period, invariant I12).
    pub expires_at: Option<Timestamp>,
    /// The plan families that grant it.
    pub required_plans: Vec<String>,
    /// The cheapest plan offered to the subscriber that grants it.
    pub upsell: Option<Upsell>,
    /// The subscription that grants it.
    pub subscription_id: Option<i64>,
    /// Whether a free preview exists.
    pub preview: bool,
}

impl Access {
    fn new(action: AccessAction, reason: Option<&str>) -> Self {
        Self {
            action,
            allowed: action == AccessAction::Access,
            reason: reason.map(str::to_owned),
            unlocks_at: None,
            expires_at: None,
            required_plans: Vec::new(),
            upsell: None,
            subscription_id: None,
            preview: false,
        }
    }
}

impl Subscriptions {
    /// Gate an item (create or replace its rule).
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn gate(&self, item: GatedItem) -> Result<GatedItem> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                self.store()
                    .upsert_gated_item(connection, &item, Self::now())
                    .await?;
                outbox.catalog = true;
                self.store()
                    .gated_item(connection, &item.item_type, &item.item_id)
                    .await?
                    .ok_or_else(|| {
                        SubscriptionError::Invalid("the gated item vanished".into()).into()
                    })
            })
            .await
        })
        .await
    }

    /// Remove an item's gate (it becomes open).
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn ungate(&self, item_type: &str, item_id: &str) -> Result<()> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                self.store()
                    .remove_gated_item(connection, item_type, item_id)
                    .await?;
                outbox.catalog = true;
                Ok(())
            })
            .await
        })
        .await
    }

    /// An item's gate.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn gated_item(&self, item_type: &str, item_id: &str) -> Result<Option<GatedItem>> {
        self.enter(async move {
            let connection = self.connection().await?;
            self.store()
                .gated_item(&connection, item_type, item_id)
                .await
        })
        .await
    }

    /// Open an item for one subscriber (until `ends_at`, or forever), whatever its gate says.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn grant_item(
        &self,
        subscriber: &Subscriber,
        item_type: &str,
        item_id: &str,
        ends_at: Option<Timestamp>,
        reason: Option<&str>,
    ) -> Result<ItemOverride> {
        self.enter(async move {
            self.item_override(
                subscriber,
                item_type,
                item_id,
                ItemEffect::Grant,
                ends_at,
                reason,
            )
            .await
        })
        .await
    }

    /// Lock an item for one subscriber (until `ends_at`, or until cleared), whatever its plan
    /// grants.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn lock_item(
        &self,
        subscriber: &Subscriber,
        item_type: &str,
        item_id: &str,
        ends_at: Option<Timestamp>,
        reason: Option<&str>,
    ) -> Result<ItemOverride> {
        self.enter(async move {
            self.item_override(
                subscriber,
                item_type,
                item_id,
                ItemEffect::Deny,
                ends_at,
                reason,
            )
            .await
        })
        .await
    }

    async fn item_override(
        &self,
        subscriber: &Subscriber,
        item_type: &str,
        item_id: &str,
        effect: ItemEffect,
        ends_at: Option<Timestamp>,
        reason: Option<&str>,
    ) -> Result<ItemOverride> {
        self.write(async |connection, outbox| {
            let mut row = ItemOverride {
                id: 0,
                subscriber: subscriber.clone(),
                item_type: item_type.to_owned(),
                item_id: item_id.to_owned(),
                effect,
                ends_at,
                reason: reason.map(str::to_owned),
            };
            row.id = self.store().insert_item_override(connection, &row, Self::now()).await?;
            self.emit(
                connection,
                outbox,
                EventKind::OverrideChanged,
                subscriber,
                None,
                None,
                None,
                json!({"item_type": item_type, "item_id": item_id, "effect": effect, "ends_at": ends_at, "reason": reason, "removed": false}),
                None,
            )
            .await?;
            Ok(row)
        })
        .await
    }

    /// Remove every override of an item for a subscriber.
    ///
    /// # Errors
    ///
    /// Fails on a database error.
    pub async fn clear_item_overrides(
        &self,
        subscriber: &Subscriber,
        item_type: &str,
        item_id: &str,
    ) -> Result<u64> {
        self.enter(async move {
            self.write(async |connection, outbox| {
                let removed = self
                    .store()
                    .delete_item_overrides(connection, subscriber, item_type, item_id)
                    .await?;
                if removed > 0 {
                    self.emit(
                        connection,
                        outbox,
                        EventKind::OverrideChanged,
                        subscriber,
                        None,
                        None,
                        None,
                        json!({"item_type": item_type, "item_id": item_id, "removed": true}),
                        None,
                    )
                    .await?;
                }
                Ok(removed)
            })
            .await
        })
        .await
    }

    /// Whether and how a subscriber can open an item. Order: an operator lock, an operator grant,
    /// an ungated or free item, the requirement (through the one entitlement resolver, I6), the
    /// drip and release schedule, the access length, then the named conditions.
    ///
    /// An item without a gate is open.
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read; callers deny on error.
    pub async fn access(
        &self,
        subscriber: &Subscriber,
        item_type: &str,
        item_id: &str,
    ) -> Result<Access> {
        self.enter(async move {
            let connection = self.connection().await?;
            let now = Self::now();
            let overrides: Vec<ItemOverride> = self
                .store()
                .item_overrides(&connection, subscriber, item_type, item_id)
                .await?
                .into_iter()
                .filter(|o| o.is_active(now))
                .collect();
            if overrides.iter().any(|o| o.effect == ItemEffect::Deny) {
                return Ok(Access::new(AccessAction::Locked, Some("locked")));
            }
            if let Some(grant) = overrides.iter().find(|o| o.effect == ItemEffect::Grant) {
                let mut access = Access::new(AccessAction::Access, None);
                access.expires_at = grant.ends_at;
                return Ok(access);
            }
            let Some(item) = self
                .store()
                .gated_item(&connection, item_type, item_id)
                .await?
            else {
                return Ok(Access::new(AccessAction::Access, None));
            };
            if let Some(unlock) = item.unlock_at
                && now < unlock
            {
                let mut access = Access::new(AccessAction::ComingSoon, Some("scheduled"));
                access.unlocks_at = Some(unlock);
                access.preview = item.free_preview;
                return Ok(access);
            }
            if item.requirement == Requirement::Free {
                return self
                    .conditions(subscriber, &item, Access::new(AccessAction::Access, None))
                    .await;
            }

            let (catalog, rows, facts) = self.facts_for(subscriber).await?;
            let required_plans = required_families(&catalog, &item.requirement);
            let candidates: Vec<&Subscription> = match &item.requirement {
                Requirement::Free => Vec::new(),
                Requirement::AnySubscription { slot } => rows
                    .subscriptions
                    .iter()
                    .filter(|s| slot.as_ref().is_none_or(|slot| *slot == s.slot))
                    .collect(),
                Requirement::Plans { plans } => rows
                    .subscriptions
                    .iter()
                    .filter(|s| {
                        catalog.plan_by_id(s.plan_id).is_some_and(|plan| {
                            plans.iter().any(|p| *p == plan.family || *p == plan.key)
                        })
                    })
                    .collect(),
                Requirement::Feature { feature } => {
                    match resolve(&catalog.registry(), &facts, feature, now) {
                        Resolution::Granted(grant) => match grant.subscription_id {
                            Some(id) => rows.subscriptions.iter().filter(|s| s.id == id).collect(),
                            // Granted by an override or a trial: no subscription schedule applies.
                            None => {
                                return self
                                    .conditions(
                                        subscriber,
                                        &item,
                                        Access::new(AccessAction::Access, None),
                                    )
                                    .await;
                            }
                        },
                        Resolution::Denied(_) => {
                            // A current subscription that would grant it when entitled → renew.
                            rows.subscriptions
                                .iter()
                                .filter(|s| {
                                    catalog.plan_by_id(s.plan_id).is_some_and(|plan| {
                                        catalog.feature(feature).is_some_and(|f| {
                                            f.every_plan
                                                || catalog
                                                    .plan_facts(plan)
                                                    .feature(f.id)
                                                    .is_some_and(|settings| settings.enabled)
                                        })
                                    })
                                })
                                .collect()
                        }
                    }
                }
            };

            let mut best: Option<Access> = None;
            for subscription in candidates {
                let access = self.with_subscription(&item, subscription, now)?;
                let access = if access.allowed {
                    self.conditions(subscriber, &item, access).await?
                } else {
                    access
                };
                if access.allowed {
                    best = Some(access);
                    break;
                }
                if best
                    .as_ref()
                    .is_none_or(|b| access.action.rank() > b.action.rank())
                {
                    best = Some(access);
                }
            }
            let mut access = best.unwrap_or_else(|| {
                if item.free_preview {
                    Access::new(AccessAction::Preview, Some("not_subscribed"))
                } else {
                    Access::new(AccessAction::Enroll, Some("not_subscribed"))
                }
            });
            access.preview = item.free_preview;
            if !access.allowed {
                access.required_plans = required_plans;
                if matches!(
                    access.action,
                    AccessAction::Enroll | AccessAction::Preview | AccessAction::Renew
                ) {
                    access.upsell = self
                        .item_upsell(&catalog, subscriber, &access.required_plans, &facts)
                        .await;
                }
            }
            Ok(access)
        })
        .await
    }

    /// The access one subscription gives to an item: entitlement, drip, access length.
    fn with_subscription(
        &self,
        item: &GatedItem,
        subscription: &Subscription,
        now: Timestamp,
    ) -> Result<Access> {
        let state = Self::state(subscription);
        let mut access = if state.entitled {
            Access::new(AccessAction::Access, None)
        } else {
            Access::new(AccessAction::Renew, Some("subscription_inactive"))
        };
        access.subscription_id = Some(subscription.id);
        if !state.entitled {
            return Ok(access);
        }
        if let Some(days) = item.drip_days {
            let unlock = add_days(subscription.started_at, days)?;
            if now < unlock {
                let mut soon = Access::new(AccessAction::ComingSoon, Some("drip"));
                soon.unlocks_at = Some(unlock);
                soon.subscription_id = Some(subscription.id);
                return Ok(soon);
            }
        }
        let mut expires = state.period_end;
        if let Some(days) = item.access_days {
            // Counted from the current period's start, so a renewal extends it (I12).
            let start = if state.on_trial {
                subscription.started_at
            } else {
                subscription.period_start
            };
            let until = add_days(start, days)?;
            expires = Some(expires.map_or(until, |end| end.min(until)));
            if now >= until {
                let mut over = Access::new(AccessAction::Renew, Some("access_expired"));
                over.subscription_id = Some(subscription.id);
                over.expires_at = Some(until);
                return Ok(over);
            }
        }
        access.expires_at = expires;
        Ok(access)
    }

    /// Apply the item's named conditions to an allowed access (fail closed: an unregistered or
    /// failing condition locks it).
    async fn conditions(
        &self,
        subscriber: &Subscriber,
        item: &GatedItem,
        access: Access,
    ) -> Result<Access> {
        for name in &item.conditions {
            let outcome = match self.condition(name) {
                Some(condition) => condition.check(subscriber, item).await.unwrap_or_else(|error| {
                    tracing::warn!(%error, condition = name, "a gate condition failed; locking");
                    Some("condition_failed".into())
                }),
                None => Some(format!("unknown_condition:{name}")),
            };
            if let Some(reason) = outcome {
                let mut locked = Access::new(AccessAction::Locked, Some(&reason));
                locked.subscription_id = access.subscription_id;
                locked.preview = item.free_preview;
                return Ok(locked);
            }
        }
        Ok(access)
    }

    async fn item_upsell(
        &self,
        catalog: &Catalog,
        subscriber: &Subscriber,
        families: &[String],
        facts: &crate::entitlement::Facts,
    ) -> Option<Upsell> {
        let audiences = self.audiences_of(subscriber).await;
        catalog
            .plans
            .iter()
            .filter(|plan| {
                families.contains(&plan.family)
                    && Self::offered(plan, subscriber, &audiences, &[], PlanKind::Plan, true)
            })
            .map(|plan| {
                let price = catalog
                    .prices_of(plan.id)
                    .into_iter()
                    .filter(|p| p.active)
                    .min_by_key(|p| p.amount);
                (plan, price)
            })
            .min_by_key(|(plan, price)| (price.map_or(i64::MAX, |p| p.amount), plan.sort_order))
            .map(|(plan, price)| {
                let trial_days = self.trial_days_for(plan);
                Upsell {
                    plan: plan.key.clone(),
                    family: plan.family.clone(),
                    name: plan.name.clone(),
                    amount: price.map(|p| p.amount),
                    currency: price.map(|p| p.currency.clone()),
                    trial_available: trial_days.is_some()
                        && !facts
                            .used_trial_scopes
                            .iter()
                            .any(|scope| scope == plan.trial_scope()),
                    trial_days,
                }
            })
    }
}

/// The plan families that satisfy a requirement.
fn required_families(catalog: &Catalog, requirement: &Requirement) -> Vec<String> {
    let mut families: Vec<String> = match requirement {
        Requirement::Free => Vec::new(),
        Requirement::AnySubscription { .. } => catalog
            .plans
            .iter()
            .filter(|p| p.is_latest && p.is_active && p.kind == PlanKind::Plan)
            .map(|p| p.family.clone())
            .collect(),
        Requirement::Plans { plans } => plans
            .iter()
            .map(|p| {
                catalog
                    .plan(p)
                    .map_or_else(|| p.clone(), |plan| plan.family.clone())
            })
            .collect(),
        Requirement::Feature { feature } => match catalog.feature(feature) {
            Some(f) => catalog
                .plans
                .iter()
                .filter(|p| p.is_latest && p.is_active)
                .filter(|p| {
                    f.every_plan && p.kind == PlanKind::Plan
                        || catalog
                            .plan_facts(p)
                            .feature(f.id)
                            .is_some_and(|s| s.enabled && s.limit != Some(0))
                })
                .map(|p| p.family.clone())
                .collect(),
            None => Vec::new(),
        },
    };
    families.sort();
    families.dedup();
    families
}
