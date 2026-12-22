//! Closed staff permission catalog and scope decision.
//!
//! Permission keys are not stored on a session. Callers pass the grants and
//! scope bindings they just read. A missing catalog key denies even when the
//! caller has headquarters scope.

use std::collections::BTreeSet;

use storage_contract::{IdentityPort, StorageTx, UserStatus};
use uuid::Uuid;

use crate::error::KernelError;

/// Staff permission from the closed catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Permission {
    /// Read vendor records.
    VendorRead,
    /// Create a vendor.
    VendorCreate,
    /// Create a vendor group.
    VendorGroupCreate,
    /// Create a vendor employee.
    VendorEmployeeCreate,
    /// Read warehouse records.
    WarehouseRead,
    /// Act on a warehouse.
    WarehouseAct,
    /// Inspect and list installed plugins.
    PluginRead,
    /// Install, swap, and remove plugins.
    PluginManage,
    /// Read catalog products and warehouses.
    CatalogRead,
    /// Create or update catalog products and warehouses.
    CatalogWrite,
    /// Adjust inventory levels and manage stock reservations.
    InventoryManage,
    /// Read orders.
    OrderRead,
    /// Create or transition orders.
    OrderWrite,
    /// Read durable audit trail entries.
    AuditRead,
}

impl Permission {
    /// Stable catalog key stored with a role grant.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VendorRead => "vendor.read",
            Self::VendorCreate => "vendor.create",
            Self::VendorGroupCreate => "vendor_group.create",
            Self::VendorEmployeeCreate => "vendor_employee.create",
            Self::WarehouseRead => "warehouse.read",
            Self::WarehouseAct => "warehouse.act",
            Self::PluginRead => "plugin.read",
            Self::PluginManage => "plugin.manage",
            Self::CatalogRead => "catalog.read",
            Self::CatalogWrite => "catalog.write",
            Self::InventoryManage => "inventory.manage",
            Self::OrderRead => "order.read",
            Self::OrderWrite => "order.write",
            Self::AuditRead => "audit.read",
        }
    }

    /// Parses an exact catalog key.
    ///
    /// Empty text, surrounding space, and any string outside the catalog keys
    /// return `None`. Comparison is case-sensitive.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "vendor.read" => Some(Self::VendorRead),
            "vendor.create" => Some(Self::VendorCreate),
            "vendor_group.create" => Some(Self::VendorGroupCreate),
            "vendor_employee.create" => Some(Self::VendorEmployeeCreate),
            "warehouse.read" => Some(Self::WarehouseRead),
            "warehouse.act" => Some(Self::WarehouseAct),
            "plugin.read" => Some(Self::PluginRead),
            "plugin.manage" => Some(Self::PluginManage),
            "catalog.read" => Some(Self::CatalogRead),
            "catalog.write" => Some(Self::CatalogWrite),
            "inventory.manage" => Some(Self::InventoryManage),
            "order.read" => Some(Self::OrderRead),
            "order.write" => Some(Self::OrderWrite),
            "audit.read" => Some(Self::AuditRead),
            _ => None,
        }
    }
}

/// Keeps only keys that belong to the catalog.
#[must_use]
pub fn grants_from_stored_keys<I, S>(keys: I) -> BTreeSet<Permission>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    keys.into_iter()
        .filter_map(|key| Permission::parse(key.as_ref()))
        .collect()
}

/// Union of every role's grants. A key that no role holds is absent.
#[must_use]
pub fn union_grants<'a, I>(roles: I) -> BTreeSet<Permission>
where
    I: IntoIterator<Item = &'a BTreeSet<Permission>>,
{
    let mut grants = BTreeSet::new();
    for role in roles {
        grants.extend(role.iter().copied());
    }
    grants
}

/// Grants and scope bindings used for one decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    /// Account status read for this decision.
    pub status: UserStatus,
    /// Union of the caller's current role grants.
    pub grants: BTreeSet<Permission>,
    /// Headquarters scope. It does not add catalog keys.
    pub hq: bool,
    /// Vendor organizations the caller is bound to.
    pub vendor_ids: BTreeSet<Uuid>,
    /// Warehouses the caller is bound to.
    pub warehouse_ids: BTreeSet<Uuid>,
}

/// Resource the permission is being applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceRef {
    /// The catalog key is enough; no organization id is required.
    Catalog,
    /// The catalog key plus headquarters scope. A vendor or warehouse binding is not enough.
    Headquarters,
    /// A vendor organization.
    Vendor(Uuid),
    /// A warehouse.
    Warehouse(Uuid),
}

/// Where a newly hired staff account is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaffPlacement {
    /// Headquarters scope.
    Headquarters,
    /// One vendor organization.
    Vendor(Uuid),
    /// One warehouse.
    Warehouse(Uuid),
    /// No organization binding.
    Unscoped,
}

/// Decides whether `required` may be used on `resource`.
///
/// Order: a disabled account denies, a missing catalog key denies, then the
/// resource scope is checked. Headquarters allows a vendor or warehouse id
/// the caller is not bound to only after the catalog key matches.
#[must_use = "an authorization decision must be handled"]
pub fn authorize(
    access: &Access,
    required: Permission,
    resource: ResourceRef,
) -> Result<(), KernelError> {
    if access.status != UserStatus::Active {
        return Err(KernelError::Denied);
    }
    if !access.grants.contains(&required) {
        return Err(KernelError::Denied);
    }
    let allowed = match resource {
        ResourceRef::Catalog => true,
        ResourceRef::Headquarters => access.hq,
        ResourceRef::Vendor(id) => access.hq || access.vendor_ids.contains(&id),
        ResourceRef::Warehouse(id) => access.hq || access.warehouse_ids.contains(&id),
    };
    if allowed {
        Ok(())
    } else {
        Err(KernelError::Denied)
    }
}

/// Scope row written with `rbac.role_grant`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeBinding {
    /// Headquarters scope.
    Headquarters,
    /// One vendor organization.
    Vendor(Uuid),
    /// One warehouse.
    Warehouse(Uuid),
}

/// Inserts a role, its catalog key, the user binding, and `rbac.role_grant`.
///
/// The grant and the audit commit together. A failed audit leaves no role.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the role name is empty or a write fails.
#[tracing::instrument(skip(store), fields(permission = permission.as_str()))]
pub async fn grant_role<S>(
    store: &S,
    user_id: Uuid,
    role_id: Uuid,
    role_name: &str,
    permission: Permission,
) -> Result<(), KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    if role_name.trim().is_empty() {
        return Err(KernelError::Persist {
            source: storage_contract::PersistError::other(std::io::Error::other(
                "role name is empty",
            )),
        });
    }
    let mut tx = store.begin().await?;
    tx.insert_role(role_id, role_name).await?;
    tx.insert_role_permission(role_id, permission.as_str())
        .await?;
    tx.assign_user_role(user_id, role_id).await?;
    record_grant(&mut tx, user_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Writes one scope binding and `rbac.role_grant` in the same transaction.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the binding or the audit cannot be committed.
#[tracing::instrument(skip(store))]
pub async fn bind_scope<S>(store: &S, user_id: Uuid, scope: ScopeBinding) -> Result<(), KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let mut tx = store.begin().await?;
    match scope {
        ScopeBinding::Headquarters => tx.bind_hq(user_id).await?,
        ScopeBinding::Vendor(vendor_id) => tx.bind_vendor(user_id, vendor_id).await?,
        ScopeBinding::Warehouse(warehouse_id) => tx.bind_warehouse(user_id, warehouse_id).await?,
    }
    record_grant(&mut tx, user_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Creates a staff account, binds `placement`, and stores `permission_keys` on one role.
///
/// The password is hashed before the transaction starts. The hash is stored as a PHC
/// string and is not written to the audit row. Unknown keys are stored and do not
/// become catalog grants. An empty key list creates the account with no role.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the password cannot be hashed or a write fails.
#[tracing::instrument(skip(store, password, permission_keys))]
pub async fn hire_staff<S>(
    store: &S,
    email: &str,
    password: &str,
    placement: StaffPlacement,
    permission_keys: &[String],
) -> Result<Uuid, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let phc = auth_email::hash_password(password).map_err(|_| KernelError::Persist {
        source: storage_contract::PersistError::other(std::io::Error::other(
            "password could not be hashed",
        )),
    })?;
    let user_id = Uuid::now_v7();
    let mut tx = store.begin().await?;
    hire_in_tx(
        &mut tx,
        user_id,
        email,
        &phc,
        placement,
        permission_keys,
    )
    .await?;
    tx.commit().await?;
    Ok(user_id)
}

/// Hires the first headquarters account under the bootstrap lock.
///
/// The lock, the headquarters check, and the hire share one transaction.
/// A second caller waits, then sees the binding and returns
/// [`KernelError::BootstrapClosed`].
///
/// # Errors
///
/// Returns [`KernelError::BootstrapClosed`] when a headquarters binding already
/// exists. Returns [`KernelError::Persist`] when the password cannot be hashed
/// or a write fails.
#[tracing::instrument(skip(store, password, permission_keys))]
pub async fn bootstrap_headquarters<S>(
    store: &S,
    email: &str,
    password: &str,
    permission_keys: &[String],
) -> Result<Uuid, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let phc = auth_email::hash_password(password).map_err(|_| KernelError::Persist {
        source: storage_contract::PersistError::other(std::io::Error::other(
            "password could not be hashed",
        )),
    })?;
    let user_id = Uuid::now_v7();
    let mut tx = store.begin().await?;
    tx.lock_staff_bootstrap().await?;
    if tx.headquarters_exists().await? {
        // Release the transaction advisory lock before returning.
        tx.rollback().await?;
        return Err(KernelError::BootstrapClosed);
    }
    hire_in_tx(
        &mut tx,
        user_id,
        email,
        &phc,
        StaffPlacement::Headquarters,
        permission_keys,
    )
    .await?;
    tx.commit().await?;
    Ok(user_id)
}

/// Loads scope bindings for `user_id` through the identity port.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the read cannot finish.
#[tracing::instrument(skip(store))]
pub async fn load_staff_scope<S>(
    store: &S,
    user_id: Uuid,
) -> Result<storage_contract::ActorScope, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let mut tx = store.begin().await?;
    let scope = tx.load_actor_scope(user_id).await?;
    tx.commit().await?;
    Ok(scope)
}

/// Reports whether a vendor row exists.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the read cannot finish.
#[tracing::instrument(skip(store))]
pub async fn vendor_record_exists<S>(store: &S, vendor_id: Uuid) -> Result<bool, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let mut tx = store.begin().await?;
    let exists = tx.vendor_exists(vendor_id).await?;
    tx.commit().await?;
    Ok(exists)
}

/// Reports whether a warehouse row exists.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the read cannot finish.
#[tracing::instrument(skip(store))]
pub async fn warehouse_record_exists<S>(
    store: &S,
    warehouse_id: Uuid,
) -> Result<bool, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let mut tx = store.begin().await?;
    let exists = tx.warehouse_exists(warehouse_id).await?;
    tx.commit().await?;
    Ok(exists)
}

/// Lists vendor ids, optionally restricted to `only`.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the read cannot finish.
#[tracing::instrument(skip(store, only))]
pub async fn list_vendor_ids<S>(
    store: &S,
    only: Option<&[Uuid]>,
) -> Result<Vec<Uuid>, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let mut tx = store.begin().await?;
    let ids = tx.list_vendor_ids(only).await?;
    tx.commit().await?;
    Ok(ids)
}

async fn hire_in_tx<T>(
    tx: &mut T,
    user_id: Uuid,
    email: &str,
    password_phc: &str,
    placement: StaffPlacement,
    permission_keys: &[String],
) -> Result<(), KernelError>
where
    T: storage_contract::IdentityPort + storage_contract::StorageTx,
{
    tx.insert_user(user_id, email, password_phc, UserStatus::Active)
        .await?;
    match placement {
        StaffPlacement::Headquarters => tx.bind_hq(user_id).await?,
        StaffPlacement::Vendor(vendor_id) => tx.bind_vendor(user_id, vendor_id).await?,
        StaffPlacement::Warehouse(warehouse_id) => tx.bind_warehouse(user_id, warehouse_id).await?,
        StaffPlacement::Unscoped => {}
    }
    if !permission_keys.is_empty() {
        let role_id = Uuid::now_v7();
        let role_name = format!("staff-{role_id}");
        tx.insert_role(role_id, &role_name).await?;
        let mut seen = BTreeSet::new();
        for key in permission_keys {
            if seen.insert(key.clone()) {
                tx.insert_role_permission(role_id, key).await?;
            }
        }
        tx.assign_user_role(user_id, role_id).await?;
    }
    record_grant(tx, user_id).await
}

/// Inserts one brand and one vendor in the same transaction.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the name is empty or a write fails.
#[tracing::instrument(skip(store))]
pub async fn open_vendor<S>(store: &S, name: &str) -> Result<Uuid, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let brand_id = Uuid::now_v7();
    let vendor_id = Uuid::now_v7();
    let mut tx = store.begin().await?;
    tx.insert_brand(brand_id, name).await?;
    tx.insert_vendor(vendor_id, brand_id, name).await?;
    tx.commit().await?;
    Ok(vendor_id)
}

/// Inserts a vendor group under `vendor_id`.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the name is empty or a write fails.
#[tracing::instrument(skip(store))]
pub async fn open_vendor_group<S>(
    store: &S,
    vendor_id: Uuid,
    name: &str,
) -> Result<Uuid, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let group_id = Uuid::now_v7();
    let mut tx = store.begin().await?;
    tx.insert_vendor_group(group_id, vendor_id, name).await?;
    tx.commit().await?;
    Ok(group_id)
}

/// Inserts a brand, a vendor, and a warehouse so the warehouse has an owner.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the name is empty or a write fails.
#[tracing::instrument(skip(store))]
pub async fn open_warehouse<S>(store: &S, name: &str) -> Result<Uuid, KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let brand_id = Uuid::now_v7();
    let vendor_id = Uuid::now_v7();
    let warehouse_id = Uuid::now_v7();
    let mut tx = store.begin().await?;
    tx.insert_brand(brand_id, name).await?;
    tx.insert_vendor(vendor_id, brand_id, name).await?;
    tx.insert_warehouse(warehouse_id, vendor_id, name).await?;
    tx.commit().await?;
    Ok(warehouse_id)
}

/// Removes the user's role assignments and records `rbac.role_grant`.
///
/// The user's session stays live. The next authorization reads the empty grant set.
///
/// # Errors
///
/// Returns [`KernelError::Persist`] when the delete or the audit cannot be committed.
#[tracing::instrument(skip(store))]
pub async fn clear_staff_roles<S>(store: &S, user_id: Uuid) -> Result<(), KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let mut tx = store.begin().await?;
    tx.clear_user_roles(user_id).await?;
    record_grant(&mut tx, user_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Re-reads the user's status and grants, then allows or writes `rbac.deny`.
///
/// An allow commits nothing. A deny commits only the audit row. Scope sets are
/// supplied by the caller because the identity port does not list them. The
/// decision does not read a session.
///
/// # Errors
///
/// Returns [`KernelError::Denied`] after the deny audit commits.
/// Returns [`KernelError::Persist`] when the read or the audit cannot finish.
#[tracing::instrument(
    skip(store, vendor_ids, warehouse_ids),
    fields(permission = required.as_str())
)]
pub async fn authorize_and_audit<S>(
    store: &S,
    user_id: Option<Uuid>,
    required: Permission,
    resource: ResourceRef,
    hq: bool,
    vendor_ids: &BTreeSet<Uuid>,
    warehouse_ids: &BTreeSet<Uuid>,
) -> Result<(), KernelError>
where
    S: storage_contract::StoragePort,
    S::Tx: storage_contract::IdentityPort,
{
    let mut tx = store.begin().await?;
    let user = match user_id {
        Some(id) => tx.find_user_by_id(id).await?,
        None => None,
    };
    let (status, grants) = match &user {
        Some(user) => {
            let keys = tx.list_permission_keys(user.id).await?;
            (user.status, grants_from_stored_keys(keys))
        }
        None => (UserStatus::Disabled, BTreeSet::new()),
    };
    let access = Access {
        status,
        grants,
        hq,
        vendor_ids: vendor_ids.clone(),
        warehouse_ids: warehouse_ids.clone(),
    };
    if authorize(&access, required, resource).is_ok() {
        tx.rollback().await?;
        return Ok(());
    }
    let subject = match user_id {
        Some(id) => id.to_string(),
        None => "anonymous".to_string(),
    };
    let event = storage_contract::AuditEvent {
        actor: &subject,
        action: "rbac.deny",
        subject: Some(&subject),
        payload: None,
    };
    crate::audit::append_audit(&mut tx, &event).await?;
    tx.commit().await?;
    Err(KernelError::Denied)
}

async fn record_grant<T>(tx: &mut T, user_id: Uuid) -> Result<(), KernelError>
where
    T: storage_contract::StorageTx,
{
    let subject = user_id.to_string();
    let event = storage_contract::AuditEvent {
        actor: &subject,
        action: "rbac.role_grant",
        subject: Some(&subject),
        payload: None,
    };
    crate::audit::append_audit(tx, &event).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Access, Permission, ResourceRef, authorize, grants_from_stored_keys, union_grants,
    };
    use crate::error::KernelError;
    use std::collections::BTreeSet;
    use storage_contract::UserStatus;
    use uuid::Uuid;

    fn access(grants: BTreeSet<Permission>) -> Access {
        Access {
            status: UserStatus::Active,
            grants,
            hq: false,
            vendor_ids: BTreeSet::new(),
            warehouse_ids: BTreeSet::new(),
        }
    }

    #[test]
    fn parse_rejects_empty_and_unknown_keys() {
        assert!(Permission::parse("").is_none());
        assert!(Permission::parse("admin").is_none());
        assert!(Permission::parse("vendor.read ").is_none());
        assert!(Permission::parse("Vendor.Read").is_none());
    }

    #[test]
    fn parse_round_trips_the_six_catalog_keys() {
        let keys = [
            Permission::VendorRead,
            Permission::VendorCreate,
            Permission::VendorGroupCreate,
            Permission::VendorEmployeeCreate,
            Permission::WarehouseRead,
            Permission::WarehouseAct,
        ];
        for key in keys {
            assert_eq!(Permission::parse(key.as_str()), Some(key));
        }
    }

    #[test]
    fn unknown_stored_keys_are_dropped() {
        let grants = grants_from_stored_keys(["vendor.read", "not.a.key", ""]);
        assert_eq!(grants, BTreeSet::from([Permission::VendorRead]));
    }

    #[test]
    fn empty_grants_deny_even_with_headquarters() {
        let mut caller = access(BTreeSet::new());
        caller.hq = true;
        let err = authorize(&caller, Permission::VendorRead, ResourceRef::Catalog).unwrap_err();
        assert!(matches!(err, KernelError::Denied));
    }

    #[test]
    fn headquarters_resource_requires_headquarters_scope() {
        let mut caller = access(BTreeSet::from([Permission::VendorCreate]));
        let err =
            authorize(&caller, Permission::VendorCreate, ResourceRef::Headquarters).unwrap_err();
        assert!(matches!(err, KernelError::Denied));
        caller.hq = true;
        assert!(authorize(&caller, Permission::VendorCreate, ResourceRef::Headquarters).is_ok());
    }

    #[test]
    fn two_roles_union_allows_each_key_and_denies_a_third() {
        let reader = BTreeSet::from([Permission::VendorRead]);
        let warehouse = BTreeSet::from([Permission::WarehouseRead]);
        let grants = union_grants([&reader, &warehouse]);
        let caller = access(grants);
        assert!(authorize(&caller, Permission::VendorRead, ResourceRef::Catalog).is_ok());
        assert!(authorize(&caller, Permission::WarehouseRead, ResourceRef::Catalog).is_ok());
        let err = authorize(&caller, Permission::VendorCreate, ResourceRef::Catalog).unwrap_err();
        assert!(matches!(err, KernelError::Denied));
    }

    #[test]
    fn disabled_account_denies_even_with_every_key() {
        let mut caller = access(BTreeSet::from([
            Permission::VendorRead,
            Permission::VendorCreate,
            Permission::VendorGroupCreate,
            Permission::VendorEmployeeCreate,
            Permission::WarehouseRead,
            Permission::WarehouseAct,
        ]));
        caller.status = UserStatus::Disabled;
        caller.hq = true;
        let err = authorize(&caller, Permission::VendorRead, ResourceRef::Catalog).unwrap_err();
        assert!(matches!(err, KernelError::Denied));
    }

    #[test]
    fn headquarters_allows_an_unbound_vendor_only_after_the_key_matches() {
        let vendor = Uuid::now_v7();
        let mut reader = access(BTreeSet::from([Permission::VendorRead]));
        reader.hq = true;
        assert!(authorize(&reader, Permission::VendorRead, ResourceRef::Vendor(vendor)).is_ok());

        let mut missing = access(BTreeSet::new());
        missing.hq = true;
        let err = authorize(
            &missing,
            Permission::VendorCreate,
            ResourceRef::Vendor(vendor),
        )
        .unwrap_err();
        assert!(matches!(err, KernelError::Denied));
    }

    #[test]
    fn vendor_scope_allows_only_the_bound_vendor() {
        let allowed = Uuid::now_v7();
        let other = Uuid::now_v7();
        let mut caller = access(BTreeSet::from([Permission::VendorRead]));
        caller.vendor_ids.insert(allowed);
        assert!(
            authorize(
                &caller,
                Permission::VendorRead,
                ResourceRef::Vendor(allowed)
            )
            .is_ok()
        );
        let err =
            authorize(&caller, Permission::VendorRead, ResourceRef::Vendor(other)).unwrap_err();
        assert!(matches!(err, KernelError::Denied));
    }

    #[test]
    fn warehouse_scope_allows_only_the_bound_warehouse() {
        let allowed = Uuid::now_v7();
        let other = Uuid::now_v7();
        let mut caller = access(BTreeSet::from([Permission::WarehouseAct]));
        caller.warehouse_ids.insert(allowed);
        assert!(
            authorize(
                &caller,
                Permission::WarehouseAct,
                ResourceRef::Warehouse(allowed)
            )
            .is_ok()
        );
        let err = authorize(
            &caller,
            Permission::WarehouseAct,
            ResourceRef::Warehouse(other),
        )
        .unwrap_err();
        assert!(matches!(err, KernelError::Denied));
    }
}

#[cfg(test)]
mod decision_tests {
    use super::{
        Permission, ResourceRef, ScopeBinding, authorize_and_audit, bind_scope, grant_role,
    };
    use crate::error::KernelError;
    use crate::identity::memory::{MemStore, MemUser};
    use std::collections::BTreeSet;
    use storage_contract::UserStatus;
    use uuid::Uuid;

    fn none() -> BTreeSet<Uuid> {
        BTreeSet::new()
    }

    fn seed(store: &MemStore, user_id: Uuid) {
        store.seed_user(MemUser {
            id: user_id,
            email: "ada@example.com".to_string(),
            password_phc: "not-a-password".to_string(),
            status: UserStatus::Active,
        });
    }

    #[tokio::test]
    async fn grant_then_allow_and_removal_denies_without_a_session() {
        let store = MemStore::new();
        let user_id = Uuid::now_v7();
        seed(&store, user_id);
        grant_role(
            &store,
            user_id,
            Uuid::now_v7(),
            "vendor-reader",
            Permission::VendorRead,
        )
        .await
        .unwrap();

        authorize_and_audit(
            &store,
            Some(user_id),
            Permission::VendorRead,
            ResourceRef::Catalog,
            false,
            &none(),
            &none(),
        )
        .await
        .unwrap();

        let audits = store.audits();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "rbac.role_grant");
        assert_eq!(
            audits[0].subject.as_deref(),
            Some(user_id.to_string().as_str())
        );
        assert!(audits[0].payload.is_none());
        assert!(store.sessions().is_empty());

        store.clear_user_roles(user_id);
        let err = authorize_and_audit(
            &store,
            Some(user_id),
            Permission::VendorRead,
            ResourceRef::Catalog,
            false,
            &none(),
            &none(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, KernelError::Denied));

        let audits = store.audits();
        assert_eq!(audits.len(), 2);
        assert_eq!(audits[1].action, "rbac.deny");
        assert_eq!(
            audits[1].subject.as_deref(),
            Some(user_id.to_string().as_str())
        );
        assert!(audits[1].payload.is_none());
        assert!(store.sessions().is_empty());
        assert!(store.user_roles().is_empty());
    }

    #[tokio::test]
    async fn failed_grant_audit_does_not_keep_the_role() {
        let store = MemStore::new();
        let user_id = Uuid::now_v7();
        seed(&store, user_id);
        store.set_fail_audit(true);
        let err = grant_role(
            &store,
            user_id,
            Uuid::now_v7(),
            "vendor-reader",
            Permission::VendorRead,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, KernelError::Persist { .. }));
        assert!(store.user_roles().is_empty());
        assert!(store.audits().is_empty());
    }

    #[tokio::test]
    async fn bind_scope_commits_the_grant_with_the_binding() {
        let store = MemStore::new();
        let user_id = Uuid::now_v7();
        seed(&store, user_id);
        bind_scope(&store, user_id, ScopeBinding::Headquarters)
            .await
            .unwrap();
        assert_eq!(store.hq_users(), vec![user_id]);
        assert_eq!(store.audits()[0].action, "rbac.role_grant");
        assert!(store.audits()[0].payload.is_none());

        store.set_fail_audit(true);
        let vendor = Uuid::now_v7();
        let err = bind_scope(&store, user_id, ScopeBinding::Vendor(vendor))
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Persist { .. }));
        assert_eq!(store.audits().len(), 1);
        assert!(store.vendor_bindings().is_empty());
    }

    #[tokio::test]
    async fn anonymous_caller_is_denied_even_with_headquarters() {
        let store = MemStore::new();
        let err = authorize_and_audit(
            &store,
            None,
            Permission::VendorCreate,
            ResourceRef::Catalog,
            true,
            &none(),
            &none(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, KernelError::Denied));
        let audits = store.audits();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "rbac.deny");
        assert_eq!(audits[0].subject.as_deref(), Some("anonymous"));
        assert!(audits[0].payload.is_none());
    }
}
