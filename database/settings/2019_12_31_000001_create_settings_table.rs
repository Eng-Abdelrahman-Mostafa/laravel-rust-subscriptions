use laravel::db::Transaction;

/// The `spatie/laravel-settings` table, for applications that don't have one yet.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("settings", |table| {
            table.id();
            table.string("group");
            table.string("name");
            table.boolean("locked").default(false);
            table.json("payload");
            table.timestamps();
            table.unique(["group", "name"]);
        })
        .await
}
