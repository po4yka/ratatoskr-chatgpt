//! The inbox of `schema.sql` is the table that `ratatoskr-service-runtime` reads and writes. The
//! crate never applies its definition, so a new revision of it must be copied.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures report through panics"
)]

mod common;

use ratatoskr_service_runtime::SchemaName;
use sqlx::AssertSqlSafe;

/// The columns, the constraints and the indexes of the inbox in `schema`, without its name.
async fn inbox(pool: &sqlx::PgPool, schema: &str) -> Vec<String> {
    let lines: Vec<String> = sqlx::query_scalar(
        "SELECT format('column %s %s null=%s default=%s', column_name, data_type, is_nullable,
                       column_default)
           FROM information_schema.columns WHERE table_schema = $1 AND table_name = 'inbox'
         UNION ALL
         SELECT format('constraint %s %s', c.conname, pg_get_constraintdef(c.oid))
           FROM pg_constraint c JOIN pg_class r ON r.oid = c.conrelid
          WHERE r.relnamespace = $1::regnamespace AND r.relname = 'inbox'
         UNION ALL
         SELECT indexdef FROM pg_indexes WHERE schemaname = $1 AND tablename = 'inbox'
         ORDER BY 1",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .expect("the catalogue is readable");
    lines
        .into_iter()
        .map(|line| line.replace(&format!("{schema}."), ""))
        .collect()
}

#[tokio::test]
async fn the_schema_holds_the_inbox_of_the_runtime_crate() {
    let database = common::DisposableDatabase::create().await;
    let reference = SchemaName::parse("reference").expect("the name is plain");
    // `reference` is the checked name above, and the definition is a constant of the crate.
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE SCHEMA {reference}; {}",
        reference.table_definitions()
    )))
    .execute(database.pool())
    .await
    .expect("the definition of the crate applies");
    let stored = inbox(database.pool(), "chatgpt_archive").await;
    let wanted = inbox(database.pool(), "reference").await;
    database.discard().await;

    assert!(wanted.len() > 5, "the reference table exists: {wanted:?}");
    assert_eq!(stored, wanted);
}
