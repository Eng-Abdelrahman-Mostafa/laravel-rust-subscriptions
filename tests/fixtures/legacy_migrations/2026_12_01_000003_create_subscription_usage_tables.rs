use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // The 0.1.2 migration, with the default table prefix.
    let t = |name: &str| format!("subs_{name}");

    let usage = t("usage");
    tx.schema()
        .create(usage.clone(), |table| {
            table.id();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.big_integer("feature_id");
            table.string("period_key");
            table.timestamp("period_start").nullable();
            table.timestamp("period_end").nullable();
            table.big_integer("used").default(0);
            table.big_integer("notified").default(0);
            table.timestamp("updated_at").nullable();
            table
                .unique(["subscriber_type", "subscriber_id", "feature_id", "period_key"])
                .name(format!("{usage}_unique"));
        })
        .await?;

    let records = t("usage_records");
    tx.schema()
        .create(records.clone(), |table| {
            table.id();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.big_integer("feature_id");
            table.string("idempotency_key").nullable();
            table.big_integer("amount");
            table.string("period_key");
            table.big_integer("subscription_id").nullable();
            table.timestamp("created_at");
            table
                .unique(["subscriber_type", "subscriber_id", "feature_id", "idempotency_key"])
                .name(format!("{records}_idempotency_unique"));
            table
                .index(["subscriber_type", "subscriber_id", "feature_id", "period_key"])
                .name(format!("{records}_period_index"));
        })
        .await
}
