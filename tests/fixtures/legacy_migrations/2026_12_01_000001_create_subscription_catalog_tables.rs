use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // The 0.1.2 migration, with the default table prefix.
    let t = |name: &str| format!("subs_{name}");

    tx.schema()
        .create(t("plan_categories"), |table| {
            table.id();
            table.string("slug").unique();
            table.json("name");
            table.string("icon").nullable();
            table.integer("sort_order").default(0);
            table.boolean("is_active").default(true);
            table.timestamps();
        })
        .await?;

    let plans = t("plans");
    tx.schema()
        .create(plans.clone(), |table| {
            table.id();
            table.string("key").unique();
            table.string("family").index();
            table.integer("version").default(1);
            table.boolean("is_latest").default(true);
            table.string("kind").default("plan");
            table.big_integer("category_id").nullable().index();
            table.json("name");
            table.json("description").nullable();
            table.boolean("is_active").default(true);
            table.boolean("is_public").default(true);
            table.boolean("is_featured").default(false);
            table.integer("sort_order").default(0);
            table.json("subscriber_types");
            table.boolean("all_audiences").default(false);
            table.json("audiences");
            table.string("owner_type").nullable();
            table.string("owner_id").nullable();
            table.integer("trial_days").nullable();
            table.string("trial_scope").nullable();
            table.string("trial_end_behavior").default("grace");
            table.integer("grace_days").nullable();
            table.json("actions");
            table.json("metadata").nullable();
            table.timestamps();
            table
                .index(["owner_type", "owner_id"])
                .name(format!("{plans}_owner_index"));
        })
        .await?;

    tx.schema()
        .create(t("prices"), |table| {
            table.id();
            table.big_integer("plan_id").index();
            table.string("interval_unit");
            table.integer("interval_count").default(1);
            table.boolean("recurring").default(true);
            table.string("currency");
            table.big_integer("amount");
            table.big_integer("compare_at").nullable();
            table.json("label").nullable();
            table.boolean("is_default").default(false);
            table.boolean("active").default(true);
            table.integer("sort_order").default(0);
            table.timestamps();
        })
        .await?;

    tx.schema()
        .create(t("features"), |table| {
            table.id();
            table.string("key").unique();
            table.json("name");
            table.json("description").nullable();
            table.string("kind");
            table.string("unit").nullable();
            table.string("reset_period").default("never");
            table.string("overage").default("block");
            table.json("thresholds");
            table.string("display").default("hidden");
            table.string("upsell_plan").nullable();
            table.boolean("always_available").default(false);
            table.boolean("every_plan").default(false);
            table.integer("trial_days").nullable();
            table.big_integer("trial_uses").nullable();
            table.integer("sort_order").default(0);
            table.json("metadata").nullable();
            table.timestamps();
        })
        .await?;

    let plan_features = t("plan_features");
    tx.schema()
        .create(plan_features.clone(), |table| {
            table.id();
            table.big_integer("plan_id").index();
            table.big_integer("feature_id").index();
            table.boolean("enabled").default(true);
            table.big_integer("limit_value").nullable();
            table.string("reset_period").nullable();
            table.string("overage").nullable();
            table.string("display").nullable();
            table.big_integer("unit_price").nullable();
            table.timestamps();
            table
                .unique(["plan_id", "feature_id"])
                .name(format!("{plan_features}_unique"));
        })
        .await
}
