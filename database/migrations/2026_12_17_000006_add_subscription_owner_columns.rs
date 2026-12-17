use laravel::db::Transaction;

/// Every table gets `tenant_id` (`''` for the central application), and the keys that were unique
/// across the table become unique per owner. Run inside a tenant's own database (tenants:migrate
/// with database or schema isolation), the rows already there are marked as that tenant's.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let config = crate::migrations::config()?;
    let t = |name: &str| config.table_name(name);

    for name in crate::migrations::TABLES {
        let table_name = t(name);
        tx.schema()
            .alter(table_name.clone(), |table| {
                table.string("tenant_id").length(64).default("");
                table
                    .index(["tenant_id"])
                    .name(format!("{table_name}_tenant_ix"));
            })
            .await?;
    }

    // Single-column unique keys: (table, column).
    for (name, column) in [
        ("plan_categories", "slug"),
        ("plans", "key"),
        ("features", "key"),
        ("invoices", "idempotency_key"),
        ("payments", "reference"),
    ] {
        let table_name = t(name);
        tx.schema()
            .alter(table_name.clone(), |table| {
                table.drop_unique([column]);
            })
            .await?;
        tx.schema()
            .alter(table_name.clone(), |table| {
                table
                    .unique(["tenant_id", column])
                    .name(format!("{table_name}_owner_uq"));
            })
            .await?;
    }

    // Named composite unique keys: (table, old name, columns).
    let composite: [(&str, &str, &[&str]); 6] = [
        (
            "subscriptions",
            "current_unique",
            &["subscriber_type", "subscriber_id", "current_slot"],
        ),
        ("trials", "unique", &["subscriber_type", "subscriber_id", "scope"]),
        (
            "feature_trials",
            "unique",
            &["subscriber_type", "subscriber_id", "feature_id"],
        ),
        (
            "usage",
            "unique",
            &["subscriber_type", "subscriber_id", "feature_id", "period_key"],
        ),
        (
            "usage_records",
            "idempotency_unique",
            &["subscriber_type", "subscriber_id", "feature_id", "idempotency_key"],
        ),
        ("gated_items", "unique", &["item_type", "item_id"]),
    ];
    for (name, old, columns) in composite {
        let table_name = t(name);
        tx.schema()
            .alter(table_name.clone(), |table| {
                table.drop_unique(format!("{table_name}_{old}"));
            })
            .await?;
        let mut owned = vec!["tenant_id".to_owned()];
        owned.extend(columns.iter().map(|column| (*column).to_owned()));
        tx.schema()
            .alter(table_name.clone(), |table| {
                table
                    .unique(owned.clone())
                    .name(format!("{table_name}_owner_uq"));
            })
            .await?;
    }

    crate::migrations::adopt_rows(tx, &config).await
}
