use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // The 0.1.2 migration, with the default table prefix.
    let t = |name: &str| format!("subs_{name}");

    let items = t("gated_items");
    tx.schema()
        .create(items.clone(), |table| {
            table.id();
            table.string("item_type");
            table.string("item_id");
            table.json("requirement");
            table.integer("drip_days").nullable();
            table.timestamp("unlock_at").nullable();
            table.integer("access_days").nullable();
            table.boolean("free_preview").default(false);
            table.json("conditions");
            table.timestamps();
            table
                .unique(["item_type", "item_id"])
                .name(format!("{items}_unique"));
        })
        .await?;

    let overrides = t("item_overrides");
    tx.schema()
        .create(overrides.clone(), |table| {
            table.id();
            // The four lookup columns share one index: MySQL caps an index at 3072 bytes (768
            // utf8mb4 characters), so the two type columns are shorter than the default 255.
            table.string("subscriber_type").length(100);
            table.string("subscriber_id");
            table.string("item_type").length(100);
            table.string("item_id");
            table.string("effect");
            table.timestamp("ends_at").nullable();
            table.text("reason").nullable();
            table.timestamps();
            table
                .index(["subscriber_type", "subscriber_id", "item_type", "item_id"])
                .name(format!("{overrides}_lookup_index"));
        })
        .await
}
