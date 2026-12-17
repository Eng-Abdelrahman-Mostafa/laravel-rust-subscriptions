use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // The 0.1.2 migration, with the default table prefix.
    let t = |name: &str| format!("subs_{name}");

    let subscriptions = t("subscriptions");
    tx.schema()
        .create(subscriptions.clone(), |table| {
            table.id();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.string("slot").default("default");
            // The slot while the subscription is current, NULL once it ended: unique per
            // subscriber, so a subscriber never holds two current subscriptions in one slot.
            table.string("current_slot").nullable();
            table.big_integer("plan_id").index();
            table.big_integer("price_id").nullable();
            table.big_integer("quantity").default(1);
            table.string("status").index();
            table.timestamp("trial_ends_at").nullable();
            table.string("trial_end_behavior").default("grace");
            table.timestamp("started_at");
            table.timestamp("period_start");
            table.timestamp("period_end").nullable().index();
            table.integer("grace_days").default(0);
            table.integer("suspend_days").default(0);
            table.boolean("recurring").default(true);
            table.boolean("cancel_at_period_end").default(false);
            table.timestamp("canceled_at").nullable();
            table.timestamp("ended_at").nullable();
            table.timestamp("paused_at").nullable();
            table.timestamp("resumes_at").nullable();
            table.timestamp("suspended_at").nullable();
            table.big_integer("scheduled_plan_id").nullable();
            table.big_integer("scheduled_price_id").nullable();
            table.integer("dunning_stage").default(0);
            table.integer("reminder_stage").default(0);
            table.boolean("ever_paid").default(false);
            table.boolean("comped").default(false);
            table.boolean("auto_renew").default(true);
            table.big_integer("lock_version").default(0);
            table.json("metadata").nullable();
            table.timestamps();
            table
                .index(["subscriber_type", "subscriber_id"])
                .name(format!("{subscriptions}_subscriber_index"));
            table
                .unique(["subscriber_type", "subscriber_id", "current_slot"])
                .name(format!("{subscriptions}_current_unique"));
        })
        .await?;

    let addons = t("subscription_addons");
    tx.schema()
        .create(addons.clone(), |table| {
            table.id();
            table.big_integer("subscription_id").index();
            table.big_integer("plan_id");
            table.big_integer("price_id").nullable();
            table.big_integer("quantity").default(1);
            table.timestamps();
            table
                .unique(["subscription_id", "plan_id"])
                .name(format!("{addons}_unique"));
        })
        .await?;

    let overrides = t("overrides");
    tx.schema()
        .create(overrides.clone(), |table| {
            table.id();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.big_integer("feature_id");
            table.string("mode");
            table.big_integer("value").nullable();
            table.string("display").nullable();
            table.timestamp("starts_at").nullable();
            table.timestamp("ends_at").nullable();
            table.text("reason").nullable();
            table.string("source").default("manual");
            table.timestamps();
            table
                .index(["subscriber_type", "subscriber_id"])
                .name(format!("{overrides}_subscriber_index"));
        })
        .await?;

    let trials = t("trials");
    tx.schema()
        .create(trials.clone(), |table| {
            table.id();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.string("scope");
            table.big_integer("plan_id").nullable();
            table.big_integer("subscription_id").nullable();
            table.timestamp("started_at");
            table.timestamp("ends_at").nullable();
            table.timestamp("converted_at").nullable();
            table
                .unique(["subscriber_type", "subscriber_id", "scope"])
                .name(format!("{trials}_unique"));
        })
        .await?;

    let feature_trials = t("feature_trials");
    tx.schema()
        .create(feature_trials.clone(), |table| {
            table.id();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.big_integer("feature_id");
            table.timestamp("started_at");
            table.timestamp("ends_at").nullable();
            table.big_integer("uses_limit").nullable();
            table.big_integer("uses").default(0);
            table
                .unique(["subscriber_type", "subscriber_id", "feature_id"])
                .name(format!("{feature_trials}_unique"));
        })
        .await
}
