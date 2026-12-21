//! Postgres connection pool construction from `DATABASE_URL`.

use sqlx::postgres::{PgPool, PgPoolOptions};
use storage_contract::PersistError;

use crate::error_map::map_sqlx;

/// Builds a [`PgPool`] for the given Postgres URL.
///
/// The URL itself is never stored in returned errors or log fields.
pub async fn connect(url: &str) -> Result<PgPool, PersistError> {
    if url.trim().is_empty() {
        return Err(PersistError::other(std::io::Error::other(
            "DATABASE_URL is empty",
        )));
    }

    PgPoolOptions::new()
        .max_connections(5)
        .connect(url)
        .await
        .map_err(map_sqlx)
}

/// Builds a [`PgPool`] that sets `search_path` to `schema` on every new connection.
///
/// `schema` must already be a sanitized identifier (`[a-z0-9_]+`). Used by tests
/// for `p1_` schema isolation.
pub async fn connect_with_search_path(
    url: &str,
    schema: &str,
) -> Result<PgPool, PersistError> {
    validate_schema_name(schema)?;
    if url.trim().is_empty() {
        return Err(PersistError::other(std::io::Error::other(
            "DATABASE_URL is empty",
        )));
    }

    let schema_owned = schema.to_owned();
    PgPoolOptions::new()
        .max_connections(5)
        .after_connect(move |conn, _meta| {
            let schema = schema_owned.clone();
            Box::pin(async move {
                // SAFETY: schema is validated to `[a-z0-9_]+` before pool construction.
                let sql = format!("SET search_path TO \"{schema}\"");
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .map_err(map_sqlx)
}

/// Rejects schema names that are unsafe to interpolate into `SET search_path`.
pub(crate) fn validate_schema_name(schema: &str) -> Result<(), PersistError> {
    if schema.is_empty()
        || !schema
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(PersistError::other(std::io::Error::other(
            "invalid schema name",
        )));
    }
    Ok(())
}
