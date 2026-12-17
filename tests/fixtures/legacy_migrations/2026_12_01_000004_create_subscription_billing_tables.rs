use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // The 0.1.2 migration, with the default table prefix.
    let t = |name: &str| format!("subs_{name}");

    let invoices = t("invoices");
    tx.schema()
        .create(invoices.clone(), |table| {
            table.id();
            table.string("number").nullable();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.big_integer("subscription_id").nullable().index();
            table.string("status");
            table.string("currency");
            table.big_integer("subtotal").default(0);
            table.big_integer("discount").default(0);
            table.big_integer("total").default(0);
            table.timestamp("period_start").nullable();
            table.timestamp("period_end").nullable();
            table.string("reason");
            table.integer("periods").default(1);
            table.string("idempotency_key").nullable().unique();
            table.timestamp("due_at").nullable();
            table.timestamp("paid_at").nullable();
            table.string("payment_reference").nullable();
            table.text("payment_url").nullable();
            table.json("metadata").nullable();
            table.timestamps();
            table
                .index(["subscriber_type", "subscriber_id"])
                .name(format!("{invoices}_subscriber_index"));
        })
        .await?;

    tx.schema()
        .create(t("invoice_lines"), |table| {
            table.id();
            table.big_integer("invoice_id").index();
            table.integer("position").default(0);
            table.string("kind");
            table.text("description");
            table.string("reference").nullable();
            table.big_integer("quantity");
            table.big_integer("unit_amount");
            table.big_integer("amount");
        })
        .await?;

    tx.schema()
        .create(t("payments"), |table| {
            table.id();
            table.big_integer("invoice_id").index();
            table.string("reference").unique();
            table.big_integer("amount");
            table.string("currency");
            table.string("method").nullable();
            table.timestamp("paid_at");
            table.json("metadata").nullable();
        })
        .await?;

    let events = t("events");
    tx.schema()
        .create(events.clone(), |table| {
            table.id();
            table.string("subscriber_type");
            table.string("subscriber_id");
            table.big_integer("subscription_id").nullable().index();
            table.string("event");
            table.string("from_status").nullable();
            table.string("to_status").nullable();
            table.string("actor").nullable();
            table.json("data").nullable();
            table.timestamp("created_at");
            table
                .index(["subscriber_type", "subscriber_id"])
                .name(format!("{events}_subscriber_index"));
        })
        .await
}
