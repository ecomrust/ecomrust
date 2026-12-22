//! Closed staff permission catalog and scope decision.
//!
//! Permission keys are not stored on a session. Callers pass the grants and
//! scope bindings they just read. A missing catalog key denies even when the
//! caller has headquarters scope.

use std::collections::BTreeSet;

use storage_contract::UserStatus;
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
        }
    }

    /// Parses an exact catalog key.
    ///
    /// Empty text, surrounding space, and any string outside the six keys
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
    /// A vendor organization.
    Vendor(Uuid),
    /// A warehouse.
    Warehouse(Uuid),
}

/// Decides whether `required` may be used on `resource`.
///
/// Order: a disabled account denies, a missing catalog key denies, then the
/// resource scope is checked. Headquarters allows a vendor or warehouse id
/// the caller is not bound to only after the catalog key matches.
#[must_use]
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
        ResourceRef::Vendor(id) => access.hq || access.vendor_ids.contains(&id),
        ResourceRef::Warehouse(id) => access.hq || access.warehouse_ids.contains(&id),
    };
    if allowed {
        Ok(())
    } else {
        Err(KernelError::Denied)
    }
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
