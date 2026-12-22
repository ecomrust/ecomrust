//! Identity SQL for [`IdentityPort`] on an open [`PgTx`].
//!
//! Queries use bind parameters. Session rows store a SHA-256 digest, never the
//! raw token.

use sha2::{Digest, Sha256};
use storage_contract::{ActorScope, IdentityPort, PersistError, StaffUser, UserStatus};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error_map::map_sqlx;
use crate::tx::PgTx;

fn require_text(value: &str, message: &'static str) -> Result<(), PersistError> {
    if value.trim().is_empty() {
        Err(PersistError::other(std::io::Error::other(message)))
    } else {
        Ok(())
    }
}

fn parse_status(raw: &str) -> Result<UserStatus, PersistError> {
    match raw {
        "active" => Ok(UserStatus::Active),
        "disabled" => Ok(UserStatus::Disabled),
        _ => Err(PersistError::other(std::io::Error::other(
            "unknown user status",
        ))),
    }
}

fn session_digest(raw_token: &[u8]) -> Result<[u8; 32], PersistError> {
    if raw_token.is_empty() {
        return Err(PersistError::other(std::io::Error::other(
            "session token is empty",
        )));
    }
    let hashed = Sha256::digest(raw_token);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(hashed.as_slice());
    Ok(digest)
}

impl IdentityPort for PgTx {
    async fn insert_user(
        &mut self,
        id: Uuid,
        email: &str,
        password_phc: &str,
        status: UserStatus,
    ) -> Result<(), PersistError> {
        require_text(email, "email is empty")?;
        require_text(password_phc, "password hash is empty")?;
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO users (id, email, password_phc, status)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(email)
        .bind(password_phc)
        .bind(status.as_str())
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    async fn set_user_status(&mut self, id: Uuid, status: UserStatus) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        let updated = sqlx::query("UPDATE users SET status = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(status.as_str())
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        if updated.rows_affected() == 0 {
            return Err(PersistError::NotFound);
        }
        Ok(())
    }

    async fn find_user_by_email(&mut self, email: &str) -> Result<Option<StaffUser>, PersistError> {
        require_text(email, "email is empty")?;
        let tx = self.tx_mut()?;
        let row: Option<(Uuid, String, String, String)> = sqlx::query_as(
            "SELECT id, email, password_phc, status
             FROM users
             WHERE lower(email) = lower($1)",
        )
        .bind(email)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        match row {
            None => Ok(None),
            Some((id, email, password_phc, status)) => Ok(Some(StaffUser {
                id,
                email,
                password_phc,
                status: parse_status(&status)?,
            })),
        }
    }

    async fn find_user_by_id(&mut self, id: Uuid) -> Result<Option<StaffUser>, PersistError> {
        let tx = self.tx_mut()?;
        let row: Option<(Uuid, String, String, String)> = sqlx::query_as(
            "SELECT id, email, password_phc, status
             FROM users
             WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        match row {
            None => Ok(None),
            Some((id, email, password_phc, status)) => Ok(Some(StaffUser {
                id,
                email,
                password_phc,
                status: parse_status(&status)?,
            })),
        }
    }

    async fn insert_session(
        &mut self,
        id: Uuid,
        raw_token: &[u8],
        user_id: Uuid,
        expires_at: OffsetDateTime,
    ) -> Result<(), PersistError> {
        let digest = session_digest(raw_token)?;
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO sessions (id, token_hash, user_id, expires_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(digest.as_slice())
        .bind(user_id)
        .bind(expires_at)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    async fn revoke_session(&mut self, id: Uuid) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        let updated = sqlx::query(
            "UPDATE sessions SET revoked_at = now()
             WHERE id = $1 AND revoked_at IS NULL",
        )
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        if updated.rows_affected() == 0 {
            return Err(PersistError::NotFound);
        }
        Ok(())
    }

    async fn load_session_by_token_hash(
        &mut self,
        token_hash: &[u8],
    ) -> Result<Option<Uuid>, PersistError> {
        if token_hash.is_empty() {
            return Err(PersistError::other(std::io::Error::other(
                "session digest is empty",
            )));
        }
        let tx = self.tx_mut()?;
        let row: Option<(Uuid,)> = sqlx::query_as(
            "SELECT s.user_id
             FROM sessions AS s
             INNER JOIN users AS u ON u.id = s.user_id
             WHERE s.token_hash = $1
               AND s.revoked_at IS NULL
               AND s.expires_at > now()
               AND u.status = 'active'",
        )
        .bind(token_hash)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.map(|(user_id,)| user_id))
    }

    async fn find_live_session(
        &mut self,
        token_hash: &[u8],
    ) -> Result<Option<(Uuid, Uuid)>, PersistError> {
        if token_hash.is_empty() {
            return Err(PersistError::other(std::io::Error::other(
                "session digest is empty",
            )));
        }
        let tx = self.tx_mut()?;
        let row: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT s.id, s.user_id
             FROM sessions AS s
             INNER JOIN users AS u ON u.id = s.user_id
             WHERE s.token_hash = $1
               AND s.revoked_at IS NULL
               AND s.expires_at > now()
               AND u.status = 'active'",
        )
        .bind(token_hash)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row)
    }

    async fn list_permission_keys(&mut self, user_id: Uuid) -> Result<Vec<String>, PersistError> {
        let tx = self.tx_mut()?;
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT rp.permission_key
             FROM user_roles AS ur
             INNER JOIN role_permissions AS rp ON rp.role_id = ur.role_id
             WHERE ur.user_id = $1
             ORDER BY rp.permission_key",
        )
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.into_iter().map(|(key,)| key).collect())
    }

    async fn insert_role(&mut self, id: Uuid, name: &str) -> Result<(), PersistError> {
        require_text(name, "role name is empty")?;
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO roles (id, name) VALUES ($1, $2)")
            .bind(id)
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn insert_role_permission(
        &mut self,
        role_id: Uuid,
        permission_key: &str,
    ) -> Result<(), PersistError> {
        require_text(permission_key, "permission key is empty")?;
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO role_permissions (role_id, permission_key) VALUES ($1, $2)")
            .bind(role_id)
            .bind(permission_key)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn assign_user_role(&mut self, user_id: Uuid, role_id: Uuid) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO user_roles (user_id, role_id) VALUES ($1, $2)")
            .bind(user_id)
            .bind(role_id)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn clear_user_roles(&mut self, user_id: Uuid) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("DELETE FROM user_roles WHERE user_id = $1")
            .bind(user_id)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn bind_hq(&mut self, user_id: Uuid) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO user_hq_scope (user_id) VALUES ($1)")
            .bind(user_id)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn bind_vendor(&mut self, user_id: Uuid, vendor_id: Uuid) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO user_vendor_scope (user_id, vendor_id) VALUES ($1, $2)")
            .bind(user_id)
            .bind(vendor_id)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn bind_warehouse(
        &mut self,
        user_id: Uuid,
        warehouse_id: Uuid,
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO user_warehouse_scope (user_id, warehouse_id) VALUES ($1, $2)")
            .bind(user_id)
            .bind(warehouse_id)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn insert_brand(&mut self, id: Uuid, name: &str) -> Result<(), PersistError> {
        require_text(name, "name is empty")?;
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO brands (id, name) VALUES ($1, $2)")
            .bind(id)
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn insert_vendor(
        &mut self,
        id: Uuid,
        brand_id: Uuid,
        name: &str,
    ) -> Result<(), PersistError> {
        require_text(name, "name is empty")?;
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO vendors (id, brand_id, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(brand_id)
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn insert_vendor_group(
        &mut self,
        id: Uuid,
        vendor_id: Uuid,
        name: &str,
    ) -> Result<(), PersistError> {
        require_text(name, "name is empty")?;
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO vendor_groups (id, vendor_id, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(vendor_id)
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn insert_warehouse(
        &mut self,
        id: Uuid,
        vendor_id: Uuid,
        name: &str,
    ) -> Result<(), PersistError> {
        require_text(name, "name is empty")?;
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO warehouses (id, vendor_id, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(vendor_id)
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn insert_employee_user(
        &mut self,
        id: Uuid,
        email: &str,
        password_phc: &str,
        vendor_id: Uuid,
    ) -> Result<(), PersistError> {
        self.insert_user(id, email, password_phc, UserStatus::Active)
            .await?;
        self.bind_vendor(id, vendor_id).await?;
        Ok(())
    }

    async fn lock_staff_bootstrap(&mut self) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(STAFF_BOOTSTRAP_LOCK)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    async fn headquarters_exists(&mut self) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_hq_scope")
            .fetch_one(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(count != 0)
    }

    async fn load_actor_scope(&mut self, user_id: Uuid) -> Result<ActorScope, PersistError> {
        let tx = self.tx_mut()?;
        let headquarters: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM user_hq_scope WHERE user_id = $1)")
                .bind(user_id)
                .fetch_one(&mut **tx)
                .await
                .map_err(map_sqlx)?;
        let vendor_ids: Vec<Uuid> =
            sqlx::query_scalar("SELECT vendor_id FROM user_vendor_scope WHERE user_id = $1")
                .bind(user_id)
                .fetch_all(&mut **tx)
                .await
                .map_err(map_sqlx)?;
        let warehouse_ids: Vec<Uuid> =
            sqlx::query_scalar("SELECT warehouse_id FROM user_warehouse_scope WHERE user_id = $1")
                .bind(user_id)
                .fetch_all(&mut **tx)
                .await
                .map_err(map_sqlx)?;
        Ok(ActorScope {
            headquarters,
            vendor_ids,
            warehouse_ids,
        })
    }

    async fn vendor_exists(&mut self, vendor_id: Uuid) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM vendors WHERE id = $1)")
            .bind(vendor_id)
            .fetch_one(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        Ok(exists)
    }

    async fn warehouse_exists(&mut self, warehouse_id: Uuid) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM warehouses WHERE id = $1)")
                .bind(warehouse_id)
                .fetch_one(&mut **tx)
                .await
                .map_err(map_sqlx)?;
        Ok(exists)
    }

    async fn list_vendor_ids(&mut self, only: Option<&[Uuid]>) -> Result<Vec<Uuid>, PersistError> {
        let tx = self.tx_mut()?;
        match only {
            None => sqlx::query_scalar("SELECT id FROM vendors ORDER BY id")
                .fetch_all(&mut **tx)
                .await
                .map_err(map_sqlx),
            Some(ids) => {
                sqlx::query_scalar("SELECT id FROM vendors WHERE id = ANY($1) ORDER BY id")
                    .bind(ids)
                    .fetch_all(&mut **tx)
                    .await
                    .map_err(map_sqlx)
            }
        }
    }
}

/// Advisory lock key for the first headquarters hire.
///
/// The lock is transaction-scoped, so commit or rollback releases it.
const STAFF_BOOTSTRAP_LOCK: i64 = 0x0065_636f_6d62_7374;
