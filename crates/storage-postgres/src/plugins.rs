use serde_json::Value;
use sqlx::Row;
use storage_contract::{InstalledPluginRow, PersistError, PluginPort};
use uuid::Uuid;

use crate::error_map::map_sqlx;
use crate::tx::PgTx;

impl PluginPort for PgTx {
    async fn insert_installed_plugin(
        &mut self,
        row: &InstalledPluginRow,
    ) -> Result<bool, PersistError> {
        let caps_json = Value::Array(
            row.granted_capabilities
                .iter()
                .map(|c| Value::String(c.clone()))
                .collect(),
        );
        let tx = self.tx_mut()?;
        let res = sqlx::query(
            "INSERT INTO installed_plugins \
             (id, name, version, kind, abi_version, checksum_sha256, entrypoint, granted_capabilities, consented_by, artifact_bytes) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&row.id)
        .bind(&row.name)
        .bind(&row.version)
        .bind(&row.kind)
        .bind(&row.abi_version)
        .bind(&row.checksum_sha256)
        .bind(&row.entrypoint)
        .bind(caps_json)
        .bind(row.consented_by)
        .bind(&row.artifact_bytes)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(res.rows_affected() > 0)
    }

    async fn list_installed_plugins(&mut self) -> Result<Vec<InstalledPluginRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, name, version, kind, abi_version, checksum_sha256, entrypoint, granted_capabilities, consented_by, artifact_bytes \
             FROM installed_plugins ORDER BY id ASC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(decode_plugin_row(&row)?);
        }
        Ok(out)
    }

    async fn find_installed_plugin(
        &mut self,
        id: &str,
    ) -> Result<Option<InstalledPluginRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, name, version, kind, abi_version, checksum_sha256, entrypoint, granted_capabilities, consented_by, artifact_bytes \
             FROM installed_plugins WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;

        match row {
            Some(r) => Ok(Some(decode_plugin_row(&r)?)),
            None => Ok(None),
        }
    }

    async fn delete_installed_plugin(&mut self, id: &str) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let res = sqlx::query("DELETE FROM installed_plugins WHERE id = $1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(res.rows_affected() > 0)
    }

    async fn get_plugin_config(&mut self, id: &str) -> Result<Option<Value>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query("SELECT config FROM installed_plugins WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        match row {
            Some(r) => Ok(Some(r.try_get::<Value, _>("config").map_err(map_sqlx)?)),
            None => Ok(None),
        }
    }

    async fn set_plugin_config(&mut self, id: &str, config: &Value) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let res = sqlx::query("UPDATE installed_plugins SET config = $2 WHERE id = $1")
            .bind(id)
            .bind(config)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(res.rows_affected() > 0)
    }
}

fn decode_plugin_row(row: &sqlx::postgres::PgRow) -> Result<InstalledPluginRow, PersistError> {
    let caps_val: Value = row.try_get("granted_capabilities").map_err(map_sqlx)?;
    let granted_capabilities = caps_val
        .as_array()
        .ok_or_else(|| PersistError::other(std::io::Error::other("invalid capabilities json")))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| PersistError::other(std::io::Error::other("non-string capability")))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(InstalledPluginRow {
        id: row.try_get("id").map_err(map_sqlx)?,
        name: row.try_get("name").map_err(map_sqlx)?,
        version: row.try_get("version").map_err(map_sqlx)?,
        kind: row.try_get("kind").map_err(map_sqlx)?,
        abi_version: row.try_get("abi_version").map_err(map_sqlx)?,
        checksum_sha256: row.try_get("checksum_sha256").map_err(map_sqlx)?,
        entrypoint: row.try_get("entrypoint").map_err(map_sqlx)?,
        granted_capabilities,
        consented_by: row.try_get::<Uuid, _>("consented_by").map_err(map_sqlx)?,
        artifact_bytes: row.try_get("artifact_bytes").map_err(map_sqlx)?,
    })
}
