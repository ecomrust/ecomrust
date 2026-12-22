//! Staff login and logout.
//!
//! A password check returns an email proof only. Roles and scopes are loaded
//! later, on the identity port, and are never written during login. The
//! session row stores a digest of the token. The audit payload stays empty.

use std::sync::LazyLock;

use auth_email::{hash_password, verify_password};
use observability::Redacted;
use sha2::{Digest, Sha256};
use storage_contract::{
    AuditEvent, IdentityPort, PersistError, StoragePort, StorageTx, UserStatus,
};
use time::OffsetDateTime;
use tracing::instrument;
use uuid::Uuid;

use crate::audit::append_audit;
use crate::error::KernelError;

const SESSION_HOURS: i64 = 12;
const DUMMY_PASSWORD: &str = "dummy-staff-password";

/// Opaque session token returned once at login.
///
/// Debug output is redacted. The raw bytes are available only through
/// [`IssuedSession::as_bytes`].
#[must_use = "the session token is shown once and is not stored in the clear"]
pub struct IssuedSession {
    raw: [u8; 32],
    redacted: Redacted,
}

impl IssuedSession {
    fn from_raw(raw: [u8; 32]) -> Self {
        Self {
            redacted: Redacted::new(encode_hex(&raw)),
            raw,
        }
    }

    /// Returns the 32-byte token the caller must present later.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.raw
    }
}

impl std::fmt::Debug for IssuedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedSession")
            .field("token", &self.redacted)
            .finish()
    }
}

/// Staff member behind a live session.
///
/// Permission keys stay on the access check. This view is the account id and
/// email only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSubject {
    /// Account the session belongs to.
    pub user_id: Uuid,
    /// Address stored for that account.
    pub email: String,
}

/// Verifies email and password, then stores a session and `auth.login_ok`.
///
/// Unknown email, a wrong password, and a disabled account all return
/// [`KernelError::InvalidCredentials`] after an `auth.login_failed` row.
/// Unknown email still runs the password verifier against a fixed hash.
/// Login does not assign a role.
///
/// # Errors
///
/// Returns [`KernelError::InvalidCredentials`] when no session is created.
/// Returns [`KernelError::Persist`] when the session or audit row cannot be
/// committed. A failed audit does not return a token.
#[instrument(skip(store, password), fields(email))]
pub async fn login<S>(store: &S, email: &str, password: &str) -> Result<IssuedSession, KernelError>
where
    S: StoragePort,
    S::Tx: IdentityPort,
{
    let mut tx = store.begin().await?;
    let found = tx.find_user_by_email(email).await?;
    let verified_ok = {
        let stored = match &found {
            Some(user) => user.password_phc.as_str(),
            None => dummy_phc()?,
        };
        verify_password(email, password, stored).is_ok()
    };
    if let Some(user) = found {
        if verified_ok && user.status == UserStatus::Active {
            return issue_session(tx, user.id).await;
        }
        let subject = user.id.to_string();
        return Err(record_login_failure(tx, &subject).await);
    }
    Err(record_login_failure(tx, "anonymous").await)
}

/// Loads the active staff account for a live session token.
///
/// The subject is the account id and email. It does not include permission
/// keys or the password verifier. A missing, expired, revoked, empty, or
/// disabled session is not found.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] with [`PersistError::NotFound`] when no
/// live session matches. Other persist failures come from the storage port.
#[instrument(skip(store, raw_token))]
pub async fn load_session<S>(store: &S, raw_token: &[u8]) -> Result<SessionSubject, KernelError>
where
    S: StoragePort,
    S::Tx: IdentityPort,
{
    let digest = token_digest(raw_token)?;
    let mut tx = store.begin().await?;
    let Some(user_id) = IdentityPort::load_session_by_token_hash(&mut tx, &digest).await? else {
        tx.rollback().await?;
        return Err(KernelError::Persist {
            source: PersistError::NotFound,
        });
    };
    let Some(user) = IdentityPort::find_user_by_id(&mut tx, user_id).await? else {
        tx.rollback().await?;
        return Err(KernelError::Persist {
            source: PersistError::NotFound,
        });
    };
    if user.status != UserStatus::Active {
        tx.rollback().await?;
        return Err(KernelError::Persist {
            source: PersistError::NotFound,
        });
    }
    tx.rollback().await?;
    Ok(SessionSubject {
        user_id: user.id,
        email: user.email,
    })
}

/// Revokes the live session for `raw_token` and writes `auth.logout`.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the token is empty, no live session
/// matches, or the revoke and audit cannot be committed together.
#[instrument(skip(store, raw_token))]
pub async fn logout<S>(store: &S, raw_token: &[u8]) -> Result<(), KernelError>
where
    S: StoragePort,
    S::Tx: IdentityPort,
{
    let digest = token_digest(raw_token)?;
    let mut tx = store.begin().await?;
    let Some((session_id, user_id)) = tx.find_live_session(&digest).await? else {
        tx.rollback().await?;
        return Err(KernelError::Persist {
            source: PersistError::NotFound,
        });
    };
    tx.revoke_session(session_id).await?;
    let subject = user_id.to_string();
    let event = AuditEvent {
        actor: &subject,
        action: "auth.logout",
        subject: Some(&subject),
        payload: None,
    };
    append_audit(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(())
}

async fn issue_session<T>(mut tx: T, user_id: Uuid) -> Result<IssuedSession, KernelError>
where
    T: StorageTx + IdentityPort,
{
    let raw = random_token()?;
    let session_id = Uuid::now_v7();
    let expires_at = OffsetDateTime::now_utc() + time::Duration::hours(SESSION_HOURS);
    tx.insert_session(session_id, &raw, user_id, expires_at)
        .await?;
    let subject = user_id.to_string();
    let event = AuditEvent {
        actor: &subject,
        action: "auth.login_ok",
        subject: Some(&subject),
        payload: None,
    };
    append_audit(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(IssuedSession::from_raw(raw))
}

async fn record_login_failure<T: StorageTx>(mut tx: T, subject: &str) -> KernelError {
    let event = AuditEvent {
        actor: subject,
        action: "auth.login_failed",
        subject: Some(subject),
        payload: None,
    };
    if let Err(source) = append_audit(&mut tx, &event).await {
        return KernelError::Persist { source };
    }
    if let Err(source) = tx.commit().await {
        return KernelError::Persist { source };
    }
    KernelError::InvalidCredentials
}

fn dummy_phc() -> Result<&'static str, KernelError> {
    static DUMMY: LazyLock<Result<String, PersistError>> = LazyLock::new(|| {
        hash_password(DUMMY_PASSWORD).map_err(|_| {
            PersistError::other(std::io::Error::other(
                "fixed password hash could not be prepared",
            ))
        })
    });
    match DUMMY.as_ref() {
        Ok(phc) => Ok(phc.as_str()),
        Err(source) => Err(KernelError::Persist {
            source: PersistError::other(std::io::Error::other(source.to_string())),
        }),
    }
}

fn random_token() -> Result<[u8; 32], KernelError> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|err| KernelError::Persist {
        source: PersistError::other(std::io::Error::other(err)),
    })?;
    Ok(raw)
}

fn token_digest(raw: &[u8]) -> Result<[u8; 32], KernelError> {
    if raw.is_empty() {
        return Err(KernelError::Persist {
            source: PersistError::other(std::io::Error::other("session token is empty")),
        });
    }
    let hashed = Sha256::digest(raw);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(hashed.as_slice());
    Ok(digest)
}

fn encode_hex(raw: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// In-memory identity port used by kernel unit tests.
#[cfg(test)]
pub(crate) mod memory {
    use std::sync::{Arc, Mutex};

    use storage_contract::{
        AuditEvent, IdentityPort, PersistError, StaffUser, StorageTx, UserStatus,
    };
    use time::OffsetDateTime;
    use uuid::Uuid;

    use super::token_digest;
    use crate::error::KernelError;

    #[derive(Clone)]
    pub(crate) struct MemUser {
        pub(crate) id: Uuid,
        pub(crate) email: String,
        pub(crate) password_phc: String,
        pub(crate) status: UserStatus,
    }

    #[derive(Clone)]
    pub(crate) struct MemSession {
        pub(crate) id: Uuid,
        pub(crate) token_hash: [u8; 32],
        pub(crate) user_id: Uuid,
        pub(crate) expires_at: OffsetDateTime,
        pub(crate) revoked: bool,
    }

    #[derive(Clone)]
    pub(crate) struct MemAudit {
        pub(crate) actor: String,
        pub(crate) action: String,
        pub(crate) subject: Option<String>,
        pub(crate) payload: Option<Vec<u8>>,
    }

    #[derive(Clone, Default)]
    struct MemState {
        users: Vec<MemUser>,
        sessions: Vec<MemSession>,
        roles: Vec<(Uuid, String)>,
        role_perms: Vec<(Uuid, String)>,
        user_roles: Vec<(Uuid, Uuid)>,
        hq: Vec<Uuid>,
        vendor_bindings: Vec<(Uuid, Uuid)>,
        warehouse_bindings: Vec<(Uuid, Uuid)>,
        brands: Vec<(Uuid, String)>,
        vendors: Vec<(Uuid, Uuid, String)>,
        groups: Vec<(Uuid, Uuid, String)>,
        warehouses: Vec<(Uuid, Uuid, String)>,
        audits: Vec<MemAudit>,
        assign_calls: u32,
        fail_audit: bool,
        metadata: Vec<(String, Vec<u8>)>,
    }

    /// Shared identity state for one test.
    pub(crate) struct MemStore {
        state: Arc<Mutex<MemState>>,
    }

    impl MemStore {
        pub(crate) fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(MemState::default())),
            }
        }

        pub(crate) fn seed_user(&self, user: MemUser) {
            self.lock().users.push(user);
        }

        pub(crate) fn set_fail_audit(&self, fail: bool) {
            self.lock().fail_audit = fail;
        }

        pub(crate) fn sessions(&self) -> Vec<MemSession> {
            self.lock().sessions.clone()
        }

        pub(crate) fn audits(&self) -> Vec<MemAudit> {
            self.lock().audits.clone()
        }

        pub(crate) fn assign_calls(&self) -> u32 {
            self.lock().assign_calls
        }

        pub(crate) fn user_roles(&self) -> Vec<(Uuid, Uuid)> {
            self.lock().user_roles.clone()
        }

        pub(crate) fn hq_users(&self) -> Vec<Uuid> {
            self.lock().hq.clone()
        }

        pub(crate) fn vendor_bindings(&self) -> Vec<(Uuid, Uuid)> {
            self.lock().vendor_bindings.clone()
        }

        /// Drops role bindings so the next grant read sees the removal.
        pub(crate) fn clear_user_roles(&self, user_id: Uuid) {
            self.lock().user_roles.retain(|(user, _)| *user != user_id);
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, MemState> {
            self.state
                .lock()
                .expect("BUG: identity test state mutex poisoned")
        }
    }

    pub(crate) struct MemTx {
        parent: Arc<Mutex<MemState>>,
        state: MemState,
    }

    impl storage_contract::StoragePort for MemStore {
        type Tx = MemTx;

        async fn begin(&self) -> Result<Self::Tx, PersistError> {
            let state = self.lock().clone();
            Ok(MemTx {
                parent: Arc::clone(&self.state),
                state,
            })
        }
    }

    impl StorageTx for MemTx {
        async fn commit(self) -> Result<(), PersistError> {
            *self
                .parent
                .lock()
                .expect("BUG: identity test state mutex poisoned") = self.state;
            Ok(())
        }

        async fn rollback(self) -> Result<(), PersistError> {
            Ok(())
        }

        async fn get_metadata(&mut self, key: &str) -> Result<Option<Vec<u8>>, PersistError> {
            Ok(self
                .state
                .metadata
                .iter()
                .find(|(stored, _)| stored == key)
                .map(|(_, value)| value.clone()))
        }

        async fn put_metadata(&mut self, key: &str, value: &[u8]) -> Result<(), PersistError> {
            if let Some((_, stored)) = self
                .state
                .metadata
                .iter_mut()
                .find(|(stored, _)| stored == key)
            {
                *stored = value.to_vec();
            } else {
                self.state.metadata.push((key.to_string(), value.to_vec()));
            }
            Ok(())
        }

        async fn insert_audit(&mut self, event: &AuditEvent<'_>) -> Result<(), PersistError> {
            if self.state.fail_audit {
                return Err(PersistError::other(std::io::Error::other(
                    "audit insert failed",
                )));
            }
            self.state.audits.push(MemAudit {
                actor: event.actor.to_string(),
                action: event.action.to_string(),
                subject: event.subject.map(str::to_string),
                payload: event.payload.map(<[u8]>::to_vec),
            });
            Ok(())
        }
    }

    impl IdentityPort for MemTx {
        async fn insert_user(
            &mut self,
            id: Uuid,
            email: &str,
            password_phc: &str,
            status: UserStatus,
        ) -> Result<(), PersistError> {
            self.state.users.push(MemUser {
                id,
                email: email.to_string(),
                password_phc: password_phc.to_string(),
                status,
            });
            Ok(())
        }

        async fn set_user_status(
            &mut self,
            id: Uuid,
            status: UserStatus,
        ) -> Result<(), PersistError> {
            let user = self
                .state
                .users
                .iter_mut()
                .find(|user| user.id == id)
                .ok_or(PersistError::NotFound)?;
            user.status = status;
            Ok(())
        }

        async fn find_user_by_email(
            &mut self,
            email: &str,
        ) -> Result<Option<StaffUser>, PersistError> {
            if email.trim().is_empty() {
                return Err(PersistError::other(std::io::Error::other("email is empty")));
            }
            Ok(self
                .state
                .users
                .iter()
                .find(|user| user.email.eq_ignore_ascii_case(email))
                .map(|user| StaffUser {
                    id: user.id,
                    email: user.email.clone(),
                    password_phc: user.password_phc.clone(),
                    status: user.status,
                }))
        }

        async fn find_user_by_id(&mut self, id: Uuid) -> Result<Option<StaffUser>, PersistError> {
            Ok(self
                .state
                .users
                .iter()
                .find(|user| user.id == id)
                .map(|user| StaffUser {
                    id: user.id,
                    email: user.email.clone(),
                    password_phc: user.password_phc.clone(),
                    status: user.status,
                }))
        }

        async fn insert_session(
            &mut self,
            id: Uuid,
            raw_token: &[u8],
            user_id: Uuid,
            expires_at: OffsetDateTime,
        ) -> Result<(), PersistError> {
            let token_hash = token_digest(raw_token).map_err(|err| match err {
                KernelError::Persist { source } => source,
                _ => PersistError::other(std::io::Error::other("session token is empty")),
            })?;
            self.state.sessions.push(MemSession {
                id,
                token_hash,
                user_id,
                expires_at,
                revoked: false,
            });
            Ok(())
        }

        async fn revoke_session(&mut self, id: Uuid) -> Result<(), PersistError> {
            let session = self
                .state
                .sessions
                .iter_mut()
                .find(|session| session.id == id && !session.revoked)
                .ok_or(PersistError::NotFound)?;
            session.revoked = true;
            Ok(())
        }

        async fn load_session_by_token_hash(
            &mut self,
            token_hash: &[u8],
        ) -> Result<Option<Uuid>, PersistError> {
            Ok(self.live_session(token_hash)?.map(|(_, user_id)| user_id))
        }

        async fn find_live_session(
            &mut self,
            token_hash: &[u8],
        ) -> Result<Option<(Uuid, Uuid)>, PersistError> {
            self.live_session(token_hash)
        }

        async fn list_permission_keys(
            &mut self,
            user_id: Uuid,
        ) -> Result<Vec<String>, PersistError> {
            let mut keys: Vec<String> = self
                .state
                .user_roles
                .iter()
                .filter(|(user, _)| *user == user_id)
                .flat_map(|(_, role_id)| {
                    self.state
                        .role_perms
                        .iter()
                        .filter(move |(role, _)| role == role_id)
                        .map(|(_, key)| key.clone())
                })
                .collect();
            keys.sort();
            keys.dedup();
            Ok(keys)
        }

        async fn insert_role(&mut self, id: Uuid, name: &str) -> Result<(), PersistError> {
            self.state.roles.push((id, name.to_string()));
            Ok(())
        }

        async fn insert_role_permission(
            &mut self,
            role_id: Uuid,
            permission_key: &str,
        ) -> Result<(), PersistError> {
            self.state
                .role_perms
                .push((role_id, permission_key.to_string()));
            Ok(())
        }

        async fn assign_user_role(
            &mut self,
            user_id: Uuid,
            role_id: Uuid,
        ) -> Result<(), PersistError> {
            self.state.assign_calls += 1;
            self.state.user_roles.push((user_id, role_id));
            Ok(())
        }

        async fn clear_user_roles(&mut self, user_id: Uuid) -> Result<(), PersistError> {
            self.state.user_roles.retain(|(user, _)| *user != user_id);
            Ok(())
        }

        async fn bind_hq(&mut self, user_id: Uuid) -> Result<(), PersistError> {
            self.state.hq.push(user_id);
            Ok(())
        }

        async fn bind_vendor(
            &mut self,
            user_id: Uuid,
            vendor_id: Uuid,
        ) -> Result<(), PersistError> {
            self.state.vendor_bindings.push((user_id, vendor_id));
            Ok(())
        }

        async fn bind_warehouse(
            &mut self,
            user_id: Uuid,
            warehouse_id: Uuid,
        ) -> Result<(), PersistError> {
            self.state.warehouse_bindings.push((user_id, warehouse_id));
            Ok(())
        }

        async fn insert_brand(&mut self, id: Uuid, name: &str) -> Result<(), PersistError> {
            self.state.brands.push((id, name.to_string()));
            Ok(())
        }

        async fn insert_vendor(
            &mut self,
            id: Uuid,
            brand_id: Uuid,
            name: &str,
        ) -> Result<(), PersistError> {
            self.state.vendors.push((id, brand_id, name.to_string()));
            Ok(())
        }

        async fn insert_vendor_group(
            &mut self,
            id: Uuid,
            vendor_id: Uuid,
            name: &str,
        ) -> Result<(), PersistError> {
            self.state.groups.push((id, vendor_id, name.to_string()));
            Ok(())
        }

        async fn insert_warehouse(
            &mut self,
            id: Uuid,
            vendor_id: Uuid,
            name: &str,
        ) -> Result<(), PersistError> {
            self.state
                .warehouses
                .push((id, vendor_id, name.to_string()));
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
            self.bind_vendor(id, vendor_id).await
        }

        async fn lock_staff_bootstrap(&mut self) -> Result<(), PersistError> {
            Ok(())
        }

        async fn headquarters_exists(&mut self) -> Result<bool, PersistError> {
            Ok(!self.state.hq.is_empty())
        }

        async fn load_actor_scope(
            &mut self,
            user_id: Uuid,
        ) -> Result<storage_contract::ActorScope, PersistError> {
            Ok(storage_contract::ActorScope {
                headquarters: self.state.hq.contains(&user_id),
                vendor_ids: self
                    .state
                    .vendor_bindings
                    .iter()
                    .filter(|(user, _)| *user == user_id)
                    .map(|(_, vendor)| *vendor)
                    .collect(),
                warehouse_ids: self
                    .state
                    .warehouse_bindings
                    .iter()
                    .filter(|(user, _)| *user == user_id)
                    .map(|(_, warehouse)| *warehouse)
                    .collect(),
            })
        }

        async fn vendor_exists(&mut self, vendor_id: Uuid) -> Result<bool, PersistError> {
            Ok(self.state.vendors.iter().any(|(id, _, _)| *id == vendor_id))
        }

        async fn warehouse_exists(&mut self, warehouse_id: Uuid) -> Result<bool, PersistError> {
            Ok(self
                .state
                .warehouses
                .iter()
                .any(|(id, _, _)| *id == warehouse_id))
        }

        async fn list_vendor_ids(
            &mut self,
            only: Option<&[Uuid]>,
        ) -> Result<Vec<Uuid>, PersistError> {
            let mut ids: Vec<Uuid> = self
                .state
                .vendors
                .iter()
                .map(|(id, _, _)| *id)
                .filter(|id| only.is_none_or(|allowed| allowed.contains(id)))
                .collect();
            ids.sort();
            Ok(ids)
        }
    }

    impl MemTx {
        fn live_session(&self, token_hash: &[u8]) -> Result<Option<(Uuid, Uuid)>, PersistError> {
            if token_hash.is_empty() {
                return Err(PersistError::other(std::io::Error::other(
                    "session digest is empty",
                )));
            }
            let now = OffsetDateTime::now_utc();
            Ok(self.state.sessions.iter().find_map(|session| {
                let user_active =
                    self.state.users.iter().any(|user| {
                        user.id == session.user_id && user.status == UserStatus::Active
                    });
                if session.token_hash.as_slice() == token_hash
                    && !session.revoked
                    && session.expires_at > now
                    && user_active
                {
                    Some((session.id, session.user_id))
                } else {
                    None
                }
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::memory::{MemStore, MemUser};
    use super::{DUMMY_PASSWORD, load_session, login, logout};
    use crate::error::KernelError;
    use auth_email::hash_password;
    use std::sync::LazyLock;
    use storage_contract::UserStatus;
    use time::{Duration, OffsetDateTime};
    use uuid::Uuid;

    static STAFF_PHC: LazyLock<String> = LazyLock::new(|| {
        hash_password("correct-horse").expect("BUG: staff test password must hash")
    });

    fn staff(status: UserStatus) -> MemUser {
        MemUser {
            id: Uuid::now_v7(),
            email: "ada@example.com".to_string(),
            password_phc: STAFF_PHC.clone(),
            status,
        }
    }

    fn assert_payloads_empty(store: &MemStore) {
        for audit in store.audits() {
            assert!(audit.payload.is_none());
            assert!(!audit.actor.contains("correct-horse"));
            assert!(!audit.actor.contains("$argon2"));
            let subject = audit.subject.unwrap_or_default();
            assert!(!subject.contains("correct-horse"));
            assert!(!subject.contains("$argon2"));
        }
    }

    #[tokio::test]
    async fn unknown_email_verifies_the_dummy_hash_and_creates_no_session() {
        let store = MemStore::new();
        let err = login(&store, "missing@example.com", DUMMY_PASSWORD)
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::InvalidCredentials));
        assert!(store.sessions().is_empty());
        assert_eq!(store.assign_calls(), 0);
        let audits = store.audits();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "auth.login_failed");
        assert_eq!(audits[0].subject.as_deref(), Some("anonymous"));
        assert_payloads_empty(&store);

        let err = login(&store, "missing@example.com", "other-password")
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::InvalidCredentials));
        assert!(store.sessions().is_empty());
    }

    #[tokio::test]
    async fn wrong_password_and_disabled_user_write_login_failed() {
        let store = MemStore::new();
        let user = staff(UserStatus::Active);
        let user_id = user.id.to_string();
        store.seed_user(user);
        let err = login(&store, "ada@example.com", "wrong-password")
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::InvalidCredentials));
        assert!(store.sessions().is_empty());
        assert_eq!(store.audits()[0].subject.as_deref(), Some(user_id.as_str()));
        assert_eq!(store.assign_calls(), 0);

        let disabled = MemStore::new();
        let user = staff(UserStatus::Disabled);
        let user_id = user.id.to_string();
        disabled.seed_user(user);
        let err = login(&disabled, "ada@example.com", "correct-horse")
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::InvalidCredentials));
        assert!(disabled.sessions().is_empty());
        assert_eq!(disabled.audits()[0].action, "auth.login_failed",);
        assert_eq!(
            disabled.audits()[0].subject.as_deref(),
            Some(user_id.as_str())
        );
        assert_payloads_empty(&disabled);
    }

    #[tokio::test]
    async fn login_commits_session_and_login_ok_together() {
        let store = MemStore::new();
        let user = staff(UserStatus::Active);
        let user_id = user.id;
        store.seed_user(user);
        let issued = login(&store, "Ada@Example.com", "correct-horse")
            .await
            .expect("active staff login");
        assert_eq!(issued.as_bytes().len(), 32);
        let rendered = format!("{issued:?}");
        assert!(rendered.contains("[redacted]"));
        assert!(!rendered.contains(&super::encode_hex(issued.as_bytes())));
        let sessions = store.sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].user_id, user_id);
        assert!(!sessions[0].revoked);
        assert_eq!(
            sessions[0].token_hash.as_slice(),
            super::token_digest(issued.as_bytes()).unwrap().as_slice()
        );
        let remaining = sessions[0].expires_at - OffsetDateTime::now_utc();
        assert!(remaining > Duration::hours(11));
        assert!(remaining < Duration::hours(13));
        assert_eq!(store.assign_calls(), 0);
        let audits = store.audits();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "auth.login_ok");
        assert_eq!(
            audits[0].subject.as_deref(),
            Some(user_id.to_string().as_str())
        );
        assert_payloads_empty(&store);
    }

    #[tokio::test]
    async fn failed_login_audit_does_not_commit_a_token() {
        let store = MemStore::new();
        store.seed_user(staff(UserStatus::Active));
        store.set_fail_audit(true);
        let err = login(&store, "ada@example.com", "correct-horse")
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Persist { .. }));
        assert!(store.sessions().is_empty());
        assert!(store.audits().is_empty());
    }

    #[tokio::test]
    async fn logout_revokes_the_session_and_writes_logout() {
        let store = MemStore::new();
        let user = staff(UserStatus::Active);
        let user_id = user.id;
        store.seed_user(user);
        let issued = login(&store, "ada@example.com", "correct-horse")
            .await
            .expect("login");
        logout(&store, issued.as_bytes()).await.expect("logout");
        assert!(store.sessions()[0].revoked);
        let logout_audit = store
            .audits()
            .into_iter()
            .find(|audit| audit.action == "auth.logout")
            .expect("logout audit");
        assert_eq!(
            logout_audit.subject.as_deref(),
            Some(user_id.to_string().as_str())
        );
        assert!(logout_audit.payload.is_none());

        let err = logout(&store, issued.as_bytes()).await.unwrap_err();
        assert!(matches!(
            err,
            KernelError::Persist {
                source: storage_contract::PersistError::NotFound
            }
        ));
        let err = logout(&store, &[]).await.unwrap_err();
        assert!(matches!(err, KernelError::Persist { .. }));
    }

    #[tokio::test]
    async fn failed_logout_audit_does_not_commit_the_revoke() {
        let store = MemStore::new();
        store.seed_user(staff(UserStatus::Active));
        let issued = login(&store, "ada@example.com", "correct-horse")
            .await
            .expect("login");
        store.set_fail_audit(true);
        let err = logout(&store, issued.as_bytes()).await.unwrap_err();
        assert!(matches!(err, KernelError::Persist { .. }));
        assert!(!store.sessions()[0].revoked);
        assert!(
            store
                .audits()
                .iter()
                .all(|audit| audit.action != "auth.logout")
        );
    }

    #[tokio::test]
    async fn load_session_returns_id_and_email_until_logout() {
        let store = MemStore::new();
        let user = staff(UserStatus::Active);
        store.seed_user(user);
        let issued = login(&store, "ada@example.com", "correct-horse")
            .await
            .expect("login");
        let subject = load_session(&store, issued.as_bytes())
            .await
            .expect("live session");
        assert_eq!(subject.email, "ada@example.com");
        logout(&store, issued.as_bytes()).await.expect("logout");
        let err = load_session(&store, issued.as_bytes()).await.unwrap_err();
        assert!(err.is_not_found());
    }
}
