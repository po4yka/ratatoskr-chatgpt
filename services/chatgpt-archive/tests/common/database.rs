//! A database of its own for one test.
//!
//! At its start the service resumes every unfinished receipt of its database. Two services that share
//! one database would therefore take over each other's uploads.

/// The `PostgreSQL` the runner exports, or `None` when the variable is unset.
#[allow(
    clippy::disallowed_methods,
    reason = "the harness reads the PostgreSQL URL the runner exports"
)]
pub(crate) fn server_url() -> Option<String> {
    std::env::var("CHATGPT_TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
}

pub(crate) struct DisposableDatabase {
    admin: sqlx::PgPool,
    name: String,
    pub(crate) url: String,
}

impl DisposableDatabase {
    pub(crate) async fn create() -> Self {
        let admin_url =
            server_url().expect("CHATGPT_TEST_DATABASE_URL must name a PostgreSQL for this test");
        let admin = sqlx::PgPool::connect(&admin_url).await.expect("admin pool");
        let name = format!("xr021_svc_{}", uuid::Uuid::now_v7().simple());
        // DDL cannot bind an identifier. `name` is a fixed prefix and a generated UUIDv7 in
        // simple form, so it holds only `[a-z0-9_]`.
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("a disposable database");
        let (server, _) = admin_url.rsplit_once('/').expect("a database URL");
        let url = format!("{server}/{name}");
        Self { admin, name, url }
    }

    pub(crate) async fn remove(self) {
        let name = self.name;
        // `name` is the generated name of the CREATE DATABASE above.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
        )))
        .execute(&self.admin)
        .await
        .expect("the disposable database is dropped");
    }
}
