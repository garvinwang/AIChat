use sqlx::postgres::{PgPool, PgPoolOptions};

/// Build a lazy PG pool (does not require the database to be reachable at startup,
/// matching the Node `pg.Pool` behavior so `/api/health` can report `degraded`).
pub fn create_pool(database_url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(15)
        .connect_lazy(database_url)
}

pub async fn ping(pool: &PgPool) -> bool {
    match sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(pool).await {
        Ok(v) => v == 1,
        Err(_) => false,
    }
}
