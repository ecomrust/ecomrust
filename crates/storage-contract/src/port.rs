//! Transactional storage port for kernel persistence.
//!
//! Adapters (Postgres first) implement [`StoragePort`]. Domain code depends on
//! this trait only — never on a concrete database driver. Futures returned by
//! these methods are `Send` so callers can spawn them on a multi-threaded
//! Tokio runtime.

use std::future::Future;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::PersistError;

/// Headquarters, vendor, and warehouse bindings for one staff user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorScope {
    /// True when the user has a headquarters binding.
    pub headquarters: bool,
    /// Vendor ids bound to the user.
    pub vendor_ids: Vec<Uuid>,
    /// Warehouse ids bound to the user.
    pub warehouse_ids: Vec<Uuid>,
}

/// Append-only audit event written in the same transaction as a mutation.
///
/// Payload bytes must not contain secrets, cookies, Authorization headers, or
/// connection strings. Application logs are not a substitute for this row.
#[derive(Debug, Clone, Copy)]
pub struct AuditEvent<'a> {
    /// Actor who triggered the mutation (`"system"` at kernel boot).
    pub actor: &'a str,
    /// Action name, for example `kernel.boot` or `metadata.put`.
    pub action: &'a str,
    /// Optional subject key or id.
    pub subject: Option<&'a str>,
    /// Optional opaque payload (no secrets).
    pub payload: Option<&'a [u8]>,
}

/// Open transactional unit of work.
///
/// All metadata and audit writes go through this handle so they commit or roll
/// back together. Dropping without [`StorageTx::commit`] must not be treated as
/// success by adapters (explicit rollback or Drop-rollback is fine; success
/// requires commit).
pub trait StorageTx: Send {
    /// Commit all writes in this transaction.
    fn commit(self) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Roll back and discard uncommitted writes.
    fn rollback(self) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Read kernel metadata by key.
    fn get_metadata(
        &mut self,
        key: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, PersistError>> + Send;

    /// Upsert kernel metadata for `key`.
    fn put_metadata(
        &mut self,
        key: &str,
        value: &[u8],
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Append an audit row in this transaction.
    fn insert_audit(
        &mut self,
        event: &AuditEvent<'_>,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;
}

/// Storage port: begin a transaction, then use [`StorageTx`].
///
/// Prefer static dispatch (`impl StoragePort` / generics). Native async methods
/// are not dyn-compatible; Phase 1 does not box this trait.
pub trait StoragePort: Send + Sync {
    /// Transaction handle for this adapter.
    type Tx: StorageTx;

    /// Begin a new transaction.
    fn begin(&self) -> impl Future<Output = Result<Self::Tx, PersistError>> + Send;
}

/// Whether a staff account may hold a live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserStatus {
    /// The account may authenticate.
    Active,
    /// The account must not authenticate.
    Disabled,
}

impl UserStatus {
    /// Returns the status text stored in `users.status`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
        }
    }
}

/// Staff account loaded by email.
///
/// `password_phc` is an Argon2id PHC string. It is not a role or a permission.
pub struct StaffUser {
    /// Primary key.
    pub id: Uuid,
    /// Stored email address.
    pub email: String,
    /// Password hash in PHC form.
    pub password_phc: String,
    /// Active or disabled.
    pub status: UserStatus,
}

impl std::fmt::Debug for StaffUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffUser")
            .field("id", &self.id)
            .field("email", &self.email)
            .field("password_phc", &"[redacted]")
            .field("status", &self.status)
            .finish()
    }
}

/// Staff identity, sessions, roles, and scope on an open transaction.
///
/// This is a sibling of [`StorageTx`]. Metadata and audit stay on that trait.
/// A password check does not grant a role. [`IdentityPort::list_permission_keys`]
/// only reads source rows.
pub trait IdentityPort: Send {
    /// Inserts a staff user.
    ///
    /// A duplicate email, compared case-insensitively, is [`PersistError::Conflict`].
    fn insert_user(
        &mut self,
        id: Uuid,
        email: &str,
        password_phc: &str,
        status: UserStatus,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Sets `status` for an existing user.
    fn set_user_status(
        &mut self,
        id: Uuid,
        status: UserStatus,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Loads a user by email, ignoring case.
    fn find_user_by_email(
        &mut self,
        email: &str,
    ) -> impl Future<Output = Result<Option<StaffUser>, PersistError>> + Send;

    /// Loads a user by id, including a disabled account.
    fn find_user_by_id(
        &mut self,
        id: Uuid,
    ) -> impl Future<Output = Result<Option<StaffUser>, PersistError>> + Send;

    /// Stores a session keyed by the SHA-256 digest of `raw_token`.
    ///
    /// The raw token is not written. The session row does not store permission keys.
    fn insert_session(
        &mut self,
        id: Uuid,
        raw_token: &[u8],
        user_id: Uuid,
        expires_at: OffsetDateTime,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Marks a session revoked.
    fn revoke_session(&mut self, id: Uuid)
    -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Returns the user id for a live session digest.
    ///
    /// The row counts only when it is unrevoked, unexpired, and the user is active.
    fn load_session_by_token_hash(
        &mut self,
        token_hash: &[u8],
    ) -> impl Future<Output = Result<Option<Uuid>, PersistError>> + Send;

    /// Returns the session id and user id for a live session digest.
    ///
    /// The filters match [`Self::load_session_by_token_hash`]. The session row
    /// still does not store permission keys.
    fn find_live_session(
        &mut self,
        token_hash: &[u8],
    ) -> impl Future<Output = Result<Option<(Uuid, Uuid)>, PersistError>> + Send;

    /// Reads permission keys attached to the user's roles.
    ///
    /// The list is source data. It is not an allow or deny decision.
    fn list_permission_keys(
        &mut self,
        user_id: Uuid,
    ) -> impl Future<Output = Result<Vec<String>, PersistError>> + Send;

    /// Inserts a named role. The name is unique.
    fn insert_role(
        &mut self,
        id: Uuid,
        name: &str,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Attaches one permission key to a role.
    fn insert_role_permission(
        &mut self,
        role_id: Uuid,
        permission_key: &str,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Assigns a role to a user.
    fn assign_user_role(
        &mut self,
        user_id: Uuid,
        role_id: Uuid,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Removes every role assignment for `user_id`.
    ///
    /// The next permission read sees no grants from those roles. Role rows
    /// themselves stay.
    fn clear_user_roles(
        &mut self,
        user_id: Uuid,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Grants headquarters scope to a user.
    fn bind_hq(&mut self, user_id: Uuid) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Binds a user to one vendor.
    fn bind_vendor(
        &mut self,
        user_id: Uuid,
        vendor_id: Uuid,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Binds a user to one warehouse.
    fn bind_warehouse(
        &mut self,
        user_id: Uuid,
        warehouse_id: Uuid,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts a brand.
    fn insert_brand(
        &mut self,
        id: Uuid,
        name: &str,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts a vendor under a brand.
    fn insert_vendor(
        &mut self,
        id: Uuid,
        brand_id: Uuid,
        name: &str,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts a vendor group under a vendor.
    fn insert_vendor_group(
        &mut self,
        id: Uuid,
        vendor_id: Uuid,
        name: &str,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts a warehouse under a vendor.
    fn insert_warehouse(
        &mut self,
        id: Uuid,
        vendor_id: Uuid,
        name: &str,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts an active user and that user's vendor binding.
    ///
    /// Both writes use this transaction. A password proof is not read.
    fn insert_employee_user(
        &mut self,
        id: Uuid,
        email: &str,
        password_phc: &str,
        vendor_id: Uuid,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Holds the first-headquarters bootstrap lock until this transaction ends.
    fn lock_staff_bootstrap(&mut self) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Reports whether any headquarters binding exists.
    fn headquarters_exists(&mut self) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Loads headquarters, vendor, and warehouse bindings for one user.
    fn load_actor_scope(
        &mut self,
        user_id: Uuid,
    ) -> impl Future<Output = Result<ActorScope, PersistError>> + Send;

    /// Reports whether a vendor row exists.
    fn vendor_exists(
        &mut self,
        vendor_id: Uuid,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Reports whether a warehouse row exists.
    fn warehouse_exists(
        &mut self,
        warehouse_id: Uuid,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Lists vendor ids in id order.
    ///
    /// `only` restricts the result to those ids. `None` lists every vendor.
    fn list_vendor_ids(
        &mut self,
        only: Option<&[Uuid]>,
    ) -> impl Future<Output = Result<Vec<Uuid>, PersistError>> + Send;
}

/// Durable record of an installed plugin and its operator-consented capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPluginRow {
    /// Unique plugin identifier.
    pub id: String,
    /// Human-readable plugin name.
    pub name: String,
    /// Plugin semantic version.
    pub version: String,
    /// Canonical seam kind (`payment`, `fulfillment`, `tax`, `auth`).
    pub kind: String,
    /// Verified ABI version string.
    pub abi_version: String,
    /// Verified lowercase hex SHA-256 digest.
    pub checksum_sha256: String,
    /// Entrypoint symbol or module path.
    pub entrypoint: String,
    /// Explicitly granted capability keys.
    pub granted_capabilities: Vec<String>,
    /// Staff user who granted consent.
    pub consented_by: Uuid,
    /// Verified WebAssembly artifact bytes bound to `checksum_sha256`.
    pub artifact_bytes: Vec<u8>,
}

/// Transactional plugin registry persistence port.
pub trait PluginPort {
    /// Inserts a new installed plugin record inside the active transaction.
    ///
    /// Returns `Ok(true)` if inserted, or `Ok(false)` if a plugin with the same `id` already exists.
    fn insert_installed_plugin(
        &mut self,
        row: &InstalledPluginRow,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Lists all installed plugins ordered by id.
    fn list_installed_plugins(
        &mut self,
    ) -> impl Future<Output = Result<Vec<InstalledPluginRow>, PersistError>> + Send;

    /// Loads one installed plugin by id.
    fn find_installed_plugin(
        &mut self,
        id: &str,
    ) -> impl Future<Output = Result<Option<InstalledPluginRow>, PersistError>> + Send;

    /// Removes an installed plugin by id. Returns true if a row was deleted.
    fn delete_installed_plugin(
        &mut self,
        id: &str,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Loads the stored JSON configuration for one installed plugin.
    ///
    /// Returns `Ok(None)` if the plugin does not exist.
    fn get_plugin_config(
        &mut self,
        id: &str,
    ) -> impl Future<Output = Result<Option<serde_json::Value>, PersistError>> + Send;

    /// Replaces the stored JSON configuration for one installed plugin.
    ///
    /// Returns `Ok(false)` if the plugin does not exist.
    fn set_plugin_config(
        &mut self,
        id: &str,
        config: &serde_json::Value,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;
}

/// Durable catalog product row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductRow {
    /// Product identifier.
    pub id: Uuid,
    /// Owning vendor identifier.
    pub vendor_id: Uuid,
    /// Unique stock keeping unit.
    pub sku: String,
    /// Display title.
    pub title: String,
    /// ISO-4217 currency code.
    pub currency: String,
    /// Price in minor units (e.g. cents).
    pub price_minor: i64,
    /// Whether the product is active.
    pub active: bool,
    /// Optional tax classification code (e.g. India GST HSN/SAC code).
    pub tax_code: Option<String>,
}

/// Durable product variant row with size and color attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductVariantRow {
    /// Variant identifier.
    pub id: Uuid,
    /// Owning product identifier.
    pub product_id: Uuid,
    /// Unique variant stock keeping unit.
    pub sku: String,
    /// Size label (e.g. `S`, `M`, `L`, `XL`).
    pub size: String,
    /// Color label (e.g. `Indigo`, `Black`).
    pub color: String,
    /// Optional variant price override in minor units.
    pub price_minor: Option<i64>,
    /// Whether the variant is active.
    pub active: bool,
}

/// Durable product media metadata row. Bytes live outside the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductMediaRow {
    /// Media UUID.
    pub id: Uuid,
    /// Owning product UUID.
    pub product_id: Uuid,
    /// MIME content type (non-empty).
    pub content_type: String,
    /// Stored byte length.
    pub byte_size: i64,
    /// Lowercase hex SHA-256 of the stored bytes (64 characters).
    pub checksum: String,
    /// Opaque storage key for the media bytes (unique).
    pub storage_key: String,
    /// Optional client idempotency key, unique per product when set.
    pub idempotency_key: Option<String>,
    /// Creation instant.
    pub created_at: OffsetDateTime,
}

/// Durable warehouse row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarehouseRow {
    /// Warehouse identifier.
    pub id: Uuid,
    /// Owning vendor identifier.
    pub vendor_id: Uuid,
    /// Unique warehouse code.
    pub code: String,
    /// Display name.
    pub name: String,
    /// Optional two-digit GST/tax origin state code (e.g. `"27"` for Maharashtra).
    pub state_code: Option<String>,
}

/// Durable inventory level row for a (warehouse, product) pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryLevelRow {
    /// Warehouse identifier.
    pub warehouse_id: Uuid,
    /// Product identifier.
    pub product_id: Uuid,
    /// Total physical units on hand.
    pub on_hand: i64,
    /// Units currently reserved.
    pub reserved: i64,
}

/// Durable stock reservation row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StockReservationRow {
    /// Reservation identifier.
    pub id: Uuid,
    /// Warehouse identifier.
    pub warehouse_id: Uuid,
    /// Product identifier.
    pub product_id: Uuid,
    /// Reserved quantity.
    pub quantity: i64,
    /// Reservation status (`active`, `released`, `committed`, `expired`).
    pub status: String,
    /// Caller idempotency key.
    pub idempotency_key: String,
    /// Instant after which an active reservation is released by the expiry sweep.
    pub expires_at: OffsetDateTime,
}

/// Outcome of an atomic stock reservation attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveOutcome {
    /// Stock was reserved (or idempotently matched an existing reservation).
    Reserved(StockReservationRow),
    /// Insufficient available stock (`on_hand - reserved < quantity`).
    InsufficientStock,
}

/// Sort order for unauthenticated public catalog searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PublicProductSort {
    /// Alphabetical by title ascending, tie-broken by product id ascending.
    #[default]
    Title,
    /// Lowest effective option price ascending, tie-broken by title and id.
    PriceAsc,
    /// Highest effective option price descending, tie-broken by title and id.
    PriceDesc,
}

/// Filter, sort, and pagination parameters for public catalog listing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PublicProductQuery {
    /// Optional case-insensitive substring matched against title or active variant size/color.
    pub q: Option<String>,
    /// Optional 3-letter uppercase ISO currency code.
    pub currency: Option<String>,
    /// Optional inclusive minimum effective option price in minor units.
    pub min_price: Option<i64>,
    /// Optional inclusive maximum effective option price in minor units.
    pub max_price: Option<i64>,
    /// Deterministic sort order for matching products.
    pub sort: PublicProductSort,
    /// Optional maximum number of products to return.
    pub limit: Option<i64>,
    /// Number of matching products to skip before returning results.
    pub offset: i64,
}

/// Transactional catalog, warehouse, and inventory reservation port.
pub trait CatalogInventoryPort {
    /// Inserts a new product.
    fn create_product(
        &mut self,
        row: &ProductRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists all products ordered by SKU.
    fn list_products(
        &mut self,
    ) -> impl Future<Output = Result<Vec<ProductRow>, PersistError>> + Send;

    /// Searches active public products with optional keyword, currency, price, sort, and page bounds.
    fn search_public_products(
        &mut self,
        query: &PublicProductQuery,
    ) -> impl Future<Output = Result<Vec<ProductRow>, PersistError>> + Send;

    /// Finds one product by id.
    fn find_product(
        &mut self,
        id: Uuid,
    ) -> impl Future<Output = Result<Option<ProductRow>, PersistError>> + Send;

    /// Inserts product variants for a product inside the active transaction.
    fn create_product_variants(
        &mut self,
        variants: &[ProductVariantRow],
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists variants for one product ordered by SKU.
    fn list_product_variants(
        &mut self,
        product_id: Uuid,
    ) -> impl Future<Output = Result<Vec<ProductVariantRow>, PersistError>> + Send;

    /// Lists all product variants ordered by product_id and SKU.
    fn list_all_product_variants(
        &mut self,
    ) -> impl Future<Output = Result<Vec<ProductVariantRow>, PersistError>> + Send;

    /// Finds one stock reservation by id.
    fn find_reservation(
        &mut self,
        reservation_id: Uuid,
    ) -> impl Future<Output = Result<Option<StockReservationRow>, PersistError>> + Send;

    /// Inserts product media metadata inside the active transaction.
    /// Does not change product price or inventory.
    fn insert_product_media(
        &mut self,
        media: &ProductMediaRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists media metadata for one product in insertion order.
    fn list_product_media(
        &mut self,
        product_id: Uuid,
    ) -> impl Future<Output = Result<Vec<ProductMediaRow>, PersistError>> + Send;

    /// Finds one media metadata row by id, scoped to `product_id`.
    fn find_product_media(
        &mut self,
        product_id: Uuid,
        media_id: Uuid,
    ) -> impl Future<Output = Result<Option<ProductMediaRow>, PersistError>> + Send;

    /// Loads one media metadata row by product and client idempotency key.
    fn find_product_media_by_idempotency_key(
        &mut self,
        product_id: Uuid,
        idempotency_key: &str,
    ) -> impl Future<Output = Result<Option<ProductMediaRow>, PersistError>> + Send;

    /// Inserts a new warehouse.
    fn create_warehouse(
        &mut self,
        row: &WarehouseRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists all warehouses ordered by code.
    fn list_warehouses(
        &mut self,
    ) -> impl Future<Output = Result<Vec<WarehouseRow>, PersistError>> + Send;

    /// Sets on-hand inventory for a (warehouse, product) pair.
    fn set_inventory_on_hand(
        &mut self,
        warehouse_id: Uuid,
        product_id: Uuid,
        on_hand: i64,
    ) -> impl Future<Output = Result<InventoryLevelRow, PersistError>> + Send;

    /// Gets inventory level for a (warehouse, product) pair.
    fn get_inventory_level(
        &mut self,
        warehouse_id: Uuid,
        product_id: Uuid,
    ) -> impl Future<Output = Result<Option<InventoryLevelRow>, PersistError>> + Send;

    /// Atomically reserves stock, preventing oversell and honoring `idempotency_key`.
    fn reserve_stock(
        &mut self,
        reservation: &StockReservationRow,
    ) -> impl Future<Output = Result<ReserveOutcome, PersistError>> + Send;

    /// Releases an active reservation, returning reserved units to available stock.
    fn release_reservation(
        &mut self,
        reservation_id: Uuid,
    ) -> impl Future<Output = Result<Option<StockReservationRow>, PersistError>> + Send;

    /// Commits an active reservation, deducting both `on_hand` and `reserved`.
    fn commit_reservation(
        &mut self,
        reservation_id: Uuid,
    ) -> impl Future<Output = Result<Option<StockReservationRow>, PersistError>> + Send;

    /// Adds returned units back to `on_hand` without changing `reserved`.
    ///
    /// Returns `Ok(None)` when the inventory row does not exist.
    fn restock_on_hand(
        &mut self,
        warehouse_id: Uuid,
        product_id: Uuid,
        quantity: i64,
    ) -> impl Future<Output = Result<Option<InventoryLevelRow>, PersistError>> + Send;

    /// Marks every active reservation whose deadline is at or before `now` as
    /// `expired` and returns its units to available stock. Returns the expired rows.
    fn expire_stale_reservations(
        &mut self,
        now: OffsetDateTime,
    ) -> impl Future<Output = Result<Vec<StockReservationRow>, PersistError>> + Send;
}

/// Persisted commerce order row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRow {
    /// Order UUID.
    pub id: Uuid,
    /// Owning vendor UUID.
    pub vendor_id: Uuid,
    /// Legacy one-line projection: fulfillment warehouse UUID (`None` for multi-line drafts).
    pub warehouse_id: Option<Uuid>,
    /// Legacy one-line projection: ordered product UUID (`None` for multi-line drafts).
    pub product_id: Option<Uuid>,
    /// Legacy one-line projection: ordered unit quantity (`None` for multi-line drafts).
    pub quantity: Option<i64>,
    /// ISO 4217 currency code.
    pub currency: String,
    /// Subtotal in minor currency units.
    pub subtotal_minor: i64,
    /// Tax in minor currency units.
    pub tax_minor: i64,
    /// Country-neutral tax breakdown lines (`code`, `label`, `rate_bps`, `amount_minor`).
    pub tax_lines: serde_json::Value,
    /// Total in minor currency units.
    pub total_minor: i64,
    /// Legacy one-line projection: linked durable stock reservation UUID (`None` for drafts and multi-line orders).
    pub reservation_id: Option<Uuid>,
    /// Order FSM state (`draft`, `pending`, `authorized`, `paid`, `fulfilled`, `cancelled`).
    pub state: String,
    /// Order-level tax rate in basis points, stored at create (default 1000).
    pub tax_bps: i32,
    /// Optional idempotency key recorded when a draft is placed.
    pub place_idempotency_key: Option<String>,
    /// Optional payment reference recorded on authorize/pay/capture.
    pub payment_ref: Option<String>,
    /// Optional fulfillment reference recorded on fulfill.
    pub fulfillment_ref: Option<String>,
    /// Caller-supplied idempotency key for order creation.
    pub idempotency_key: String,
    /// Optional idempotency key recorded on payment authorization.
    pub authorize_idempotency_key: Option<String>,
    /// Optional idempotency key recorded on payment capture/pay.
    pub pay_idempotency_key: Option<String>,
    /// Optional idempotency key recorded on fulfillment.
    pub fulfill_idempotency_key: Option<String>,
    /// Applied promotion UUID, when a promotion is stored on the order.
    pub promotion_id: Option<Uuid>,
    /// Promotion discount in minor currency units.
    pub discount_minor: i64,
    /// Chosen shipping amount in minor currency units.
    pub shipping_minor: i64,
    /// Chosen shipping quote UUID, when a quote is stored on the order.
    pub shipping_quote_id: Option<Uuid>,
    /// Sum of recorded refunds in minor currency units. Sale totals stay unchanged.
    pub refunded_minor: i64,
    /// Normalized shopper email for guest checkouts (`None` for staff-created orders).
    pub guest_email: Option<String>,
    /// Optional two-digit destination state code for tax calculation.
    pub ship_to_state_code: Option<String>,
    /// Tax provider identifier recorded when a tax plugin computed this order (`None` for manual).
    pub tax_provider: Option<String>,
    /// Payment provider identifier recorded on first payment interaction (`None` for manual).
    pub payment_provider: Option<String>,
    /// Provider-side order identifier (for example Razorpay `order_*`).
    pub provider_order_id: Option<String>,
}

/// Persisted return of one order line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderReturnRow {
    /// Return UUID.
    pub id: Uuid,
    /// Owning order UUID.
    pub order_id: Uuid,
    /// Returned line UUID.
    pub line_id: Uuid,
    /// Optional caller return reference.
    pub return_ref: Option<String>,
    /// Optional payment-provider refund reference (for example Razorpay `rfnd_*`).
    pub refund_ref: Option<String>,
    /// Refund recorded with this return, in minor currency units.
    pub refund_minor: i64,
    /// Caller-supplied idempotency key for this return.
    pub idempotency_key: String,
}

/// Persisted order line row. An order owns one or more lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderLineRow {
    /// Line UUID.
    pub id: Uuid,
    /// Owning order UUID.
    pub order_id: Uuid,
    /// Ordered product UUID.
    pub product_id: Uuid,
    /// Optional ordered variant UUID.
    pub variant_id: Option<Uuid>,
    /// Fulfillment warehouse UUID.
    pub warehouse_id: Uuid,
    /// Ordered unit quantity (positive).
    pub quantity: i64,
    /// Unit price snapshot in minor units, taken at order placement.
    pub unit_price_minor: i64,
    /// Line subtotal in minor units (`unit_price_minor * quantity`).
    pub line_subtotal_minor: i64,
    /// Stock reservation UUID held for this line, if any.
    pub reservation_id: Option<Uuid>,
    /// Line fulfillment state: `open`, `fulfilled`, or `cancelled`.
    pub fulfillment_state: String,
    /// Fulfillment reference stored when the line is fulfilled.
    pub fulfillment_ref: Option<String>,
    /// Time the line was marked fulfilled.
    pub fulfilled_at: Option<OffsetDateTime>,
    /// Allocated order discount on this line in minor currency units.
    pub discount_minor: i64,
    /// Computed tax on this line in minor currency units.
    pub tax_minor: i64,
    /// Central GST component in minor currency units.
    pub cgst_minor: i64,
    /// State GST component in minor currency units.
    pub sgst_minor: i64,
    /// Union Territory GST component in minor currency units.
    pub utgst_minor: i64,
    /// Integrated GST component in minor currency units.
    pub igst_minor: i64,
    /// HSN/SAC code snapshot used for tax calculation.
    pub hsn_code: Option<String>,
    /// Tax rate in basis points snapshot used for tax calculation.
    pub tax_rate_bps: i32,
    /// Tax provider identifier snapshot (`None` for manual path).
    pub tax_provider: Option<String>,
}

/// Parameters for an atomic order state transition.
#[derive(Debug, Clone, Copy)]
pub struct OrderTransition<'a> {
    /// Order UUID.
    pub id: Uuid,
    /// Required current state for optimistic concurrency.
    pub expected_state: &'a str,
    /// Target state after transition.
    pub next_state: &'a str,
    /// Optional payment reference to record.
    pub payment_ref: Option<&'a str>,
    /// Optional fulfillment reference to record.
    pub fulfillment_ref: Option<&'a str>,
    /// Optional authorize idempotency key to record.
    pub authorize_idempotency_key: Option<&'a str>,
    /// Optional pay/capture idempotency key to record.
    pub pay_idempotency_key: Option<&'a str>,
    /// Optional fulfill idempotency key to record.
    pub fulfill_idempotency_key: Option<&'a str>,
}

/// Totals and placement fields written when a draft order is saved or placed.
///
/// The update only applies while the order is still in `expected_state`, so a
/// draft that was placed or cancelled concurrently is left unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftOrderUpdate<'a> {
    /// Order UUID.
    pub id: Uuid,
    /// Required current state (`draft`).
    pub expected_state: &'a str,
    /// Target state (`draft` when saving lines, `pending` when placing).
    pub next_state: &'a str,
    /// ISO-4217 currency shared by every line.
    pub currency: &'a str,
    /// Sum of line subtotals in minor units.
    pub subtotal_minor: i64,
    /// Manual tax in minor units.
    pub tax_minor: i64,
    /// Manual tax line breakdown.
    pub tax_lines: serde_json::Value,
    /// Subtotal plus tax in minor units.
    pub total_minor: i64,
    /// Legacy one-line projection; `None` unless the order has exactly one line.
    pub warehouse_id: Option<Uuid>,
    /// Legacy one-line projection; `None` unless the order has exactly one line.
    pub product_id: Option<Uuid>,
    /// Legacy one-line projection; `None` unless the order has exactly one line.
    pub quantity: Option<i64>,
    /// Legacy one-line projection; `None` unless the order has exactly one line.
    pub reservation_id: Option<Uuid>,
    /// Placement idempotency key, recorded when the draft is placed.
    pub place_idempotency_key: Option<&'a str>,
    /// Applied promotion UUID written with this totals update.
    pub promotion_id: Option<Uuid>,
    /// Promotion discount in minor units written with this totals update.
    pub discount_minor: i64,
    /// Chosen shipping amount in minor units written with this totals update.
    pub shipping_minor: i64,
    /// Chosen shipping quote UUID written with this totals update.
    pub shipping_quote_id: Option<Uuid>,
    /// Tax provider identifier (`None` for manual fallback).
    pub tax_provider: Option<&'a str>,
}

/// Vendor-scoped promotion row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionRow {
    /// Promotion UUID.
    pub id: Uuid,
    /// Owning vendor UUID.
    pub vendor_id: Uuid,
    /// Normalized voucher code, unique per vendor.
    pub code: String,
    /// Discount kind: `fixed` or `percent_bps`.
    pub kind: String,
    /// Fixed minor units, or percent in basis points.
    pub value: i64,
    /// Whether the promotion may be applied.
    pub active: bool,
}

/// Kernel-held shipping rate for one vendor method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShippingRateRow {
    /// Rate UUID.
    pub id: Uuid,
    /// Owning vendor UUID.
    pub vendor_id: Uuid,
    /// Normalized shipping method code, unique per vendor.
    pub method_code: String,
    /// Shipping amount in minor currency units.
    pub amount_minor: i64,
    /// ISO 4217 currency code.
    pub currency: String,
    /// Whether the rate may be quoted.
    pub active: bool,
}

/// One stored shipping quote. History keeps every quote row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShippingQuoteRow {
    /// Quote UUID.
    pub id: Uuid,
    /// Order UUID this quote belongs to.
    pub order_id: Uuid,
    /// Method code copied from the rate.
    pub method_code: String,
    /// Amount copied from the rate, in minor units.
    pub amount_minor: i64,
    /// Currency copied from the rate.
    pub currency: String,
}

/// Promotion, shipping-rate, and shipping-quote persistence port.
pub trait PromotionShippingPort {
    /// Inserts a promotion. A duplicate vendor code returns [`PersistError::Conflict`].
    fn create_promotion(
        &mut self,
        row: &PromotionRow,
    ) -> impl Future<Output = Result<PromotionRow, PersistError>> + Send;

    /// Loads a promotion by vendor and normalized code, including inactive rows.
    fn find_promotion_by_vendor_code(
        &mut self,
        vendor_id: Uuid,
        code: &str,
    ) -> impl Future<Output = Result<Option<PromotionRow>, PersistError>> + Send;

    /// Loads a promotion by UUID.
    fn find_promotion(
        &mut self,
        id: Uuid,
    ) -> impl Future<Output = Result<Option<PromotionRow>, PersistError>> + Send;

    /// Inserts a shipping rate. A duplicate vendor method returns [`PersistError::Conflict`].
    fn create_shipping_rate(
        &mut self,
        row: &ShippingRateRow,
    ) -> impl Future<Output = Result<ShippingRateRow, PersistError>> + Send;

    /// Loads an active shipping rate by vendor and normalized method code.
    fn find_active_shipping_rate(
        &mut self,
        vendor_id: Uuid,
        method_code: &str,
    ) -> impl Future<Output = Result<Option<ShippingRateRow>, PersistError>> + Send;

    /// Inserts one shipping quote history row.
    fn insert_shipping_quote(
        &mut self,
        row: &ShippingQuoteRow,
    ) -> impl Future<Output = Result<ShippingQuoteRow, PersistError>> + Send;

    /// Lists shipping quotes for one order, oldest first.
    fn list_shipping_quotes(
        &mut self,
        order_id: Uuid,
    ) -> impl Future<Output = Result<Vec<ShippingQuoteRow>, PersistError>> + Send;
}

/// Persisted transactional outbox event row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEventRow {
    /// Event UUID.
    pub id: Uuid,
    /// Event topic (e.g., `order.created`, `order.paid`).
    pub topic: String,
    /// JSON payload.
    pub payload: serde_json::Value,
    /// True after the dispatcher has finished bookkeeping for this row.
    pub published: bool,
}

/// Headquarters webhook endpoint. `secret` is stored for signing and omitted from list responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookEndpointRow {
    /// Endpoint UUID.
    pub id: Uuid,
    /// Subscriber URL.
    pub url: String,
    /// HMAC signing secret.
    pub secret: String,
    /// True when the endpoint no longer receives deliveries.
    pub disabled: bool,
}

/// One webhook delivery attempt record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDeliveryRow {
    /// Delivery UUID.
    pub id: Uuid,
    /// Endpoint that receives the event.
    pub endpoint_id: Uuid,
    /// Outbox event being delivered.
    pub event_id: Uuid,
    /// Attempts made so far.
    pub attempt: i32,
    /// `pending`, `delivered`, or `failed`.
    pub status: String,
    /// Last HTTP status, when a response arrived.
    pub last_http_status: Option<i32>,
    /// When the next attempt may run.
    pub next_retry_at: Option<OffsetDateTime>,
}

/// Read-only audit event projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecordRow {
    /// Event UUID.
    pub id: Uuid,
    /// Actor identifier.
    pub actor: String,
    /// Action name.
    pub action: String,
    /// Subject identifier.
    pub subject: String,
}

/// Transactional order FSM, outbox, and audit-read persistence port.
pub trait OrderOutboxPort {
    /// Inserts a new order row, returning an existing row if `idempotency_key` already exists.
    fn create_order(
        &mut self,
        row: &OrderRow,
    ) -> impl Future<Output = Result<OrderRow, PersistError>> + Send;

    /// Loads one order by UUID.
    fn get_order(
        &mut self,
        id: Uuid,
    ) -> impl Future<Output = Result<Option<OrderRow>, PersistError>> + Send;

    /// Loads one order by its creation idempotency key.
    fn find_order_by_idempotency_key(
        &mut self,
        idempotency_key: &str,
    ) -> impl Future<Output = Result<Option<OrderRow>, PersistError>> + Send;

    /// Lists orders ordered by creation time descending.
    fn list_orders(&mut self) -> impl Future<Output = Result<Vec<OrderRow>, PersistError>> + Send;

    /// Transitions an order from `expected_state` to `next_state`, updating optional refs and idempotency keys.
    /// Returns `Ok(None)` if the order does not exist or is not in `expected_state`.
    fn transition_order_state(
        &mut self,
        transition: OrderTransition<'_>,
    ) -> impl Future<Output = Result<Option<OrderRow>, PersistError>> + Send;

    /// Updates totals and placement fields on a draft order while it is still in `expected_state`.
    /// Returns `Ok(None)` if the order does not exist or is not in `expected_state`.
    fn update_draft_order(
        &mut self,
        update: &DraftOrderUpdate<'_>,
    ) -> impl Future<Output = Result<Option<OrderRow>, PersistError>> + Send;

    /// Appends an event to the transactional outbox inside the active transaction.
    fn append_outbox_event(
        &mut self,
        event: &OutboxEventRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts one order line inside the active transaction.
    fn insert_order_line(
        &mut self,
        line: &OrderLineRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists lines for one order ordered by line id.
    fn list_order_lines(
        &mut self,
        order_id: Uuid,
    ) -> impl Future<Output = Result<Vec<OrderLineRow>, PersistError>> + Send;

    /// Deletes all existing lines for `order_id` and inserts `lines` inside the active transaction.
    fn replace_order_lines(
        &mut self,
        order_id: Uuid,
        lines: &[OrderLineRow],
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Loads one order and locks its row until the transaction ends.
    fn lock_order(
        &mut self,
        id: Uuid,
    ) -> impl Future<Output = Result<Option<OrderRow>, PersistError>> + Send;

    /// Marks one open line fulfilled when it belongs to `order_id`.
    ///
    /// Returns `Ok(None)` when the line is missing or is no longer open.
    fn fulfill_open_line(
        &mut self,
        order_id: Uuid,
        line_id: Uuid,
        fulfillment_ref: &str,
    ) -> impl Future<Output = Result<Option<OrderLineRow>, PersistError>> + Send;

    /// Returns the line ids stored for one order fulfillment idempotency key.
    fn find_order_fulfillment(
        &mut self,
        order_id: Uuid,
        idempotency_key: &str,
    ) -> impl Future<Output = Result<Option<Vec<Uuid>>, PersistError>> + Send;

    /// Records the line ids fulfilled under one order idempotency key.
    fn insert_order_fulfillment(
        &mut self,
        order_id: Uuid,
        idempotency_key: &str,
        line_ids: &[Uuid],
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts one line return.
    fn insert_order_return(
        &mut self,
        row: &OrderReturnRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Loads the return stored for one order idempotency key.
    fn find_order_return_by_key(
        &mut self,
        order_id: Uuid,
        idempotency_key: &str,
    ) -> impl Future<Output = Result<Option<OrderReturnRow>, PersistError>> + Send;

    /// Loads the return stored for one line, if that line was already returned.
    fn find_order_return_by_line(
        &mut self,
        line_id: Uuid,
    ) -> impl Future<Output = Result<Option<OrderReturnRow>, PersistError>> + Send;

    /// Lists returns for one order ordered by return id.
    fn list_order_returns(
        &mut self,
        order_id: Uuid,
    ) -> impl Future<Output = Result<Vec<OrderReturnRow>, PersistError>> + Send;

    /// Adds `amount` to `orders.refunded_minor` and returns the updated order.
    fn add_refunded_minor(
        &mut self,
        order_id: Uuid,
        amount: i64,
    ) -> impl Future<Output = Result<Option<OrderRow>, PersistError>> + Send;

    /// Lists outbox events ordered by creation time ascending.
    fn list_outbox_events(
        &mut self,
    ) -> impl Future<Output = Result<Vec<OutboxEventRow>, PersistError>> + Send;

    /// Claims unpublished lifecycle rows whose lease is absent or expired.
    fn claim_lifecycle_outbox(
        &mut self,
        limit: i64,
    ) -> impl Future<Output = Result<Vec<OutboxEventRow>, PersistError>> + Send;

    /// Marks one claimed outbox row published.
    fn mark_outbox_published(
        &mut self,
        event_id: Uuid,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Inserts a webhook endpoint.
    fn insert_webhook_endpoint(
        &mut self,
        endpoint: &WebhookEndpointRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists webhook endpoints ordered by creation time.
    fn list_webhook_endpoints(
        &mut self,
    ) -> impl Future<Output = Result<Vec<WebhookEndpointRow>, PersistError>> + Send;

    /// Disables one webhook endpoint. Returns false when the id is unknown.
    fn disable_webhook_endpoint(
        &mut self,
        endpoint_id: Uuid,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Inserts a pending delivery when this endpoint has not yet recorded the event.
    fn insert_webhook_delivery(
        &mut self,
        delivery: &WebhookDeliveryRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Updates attempt, status, last HTTP status, and next retry for one delivery.
    fn update_webhook_delivery(
        &mut self,
        delivery: &WebhookDeliveryRow,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists webhook deliveries ordered by creation time.
    fn list_webhook_deliveries(
        &mut self,
    ) -> impl Future<Output = Result<Vec<WebhookDeliveryRow>, PersistError>> + Send;

    /// Moves one delivery's next retry into the past so a test can dispatch again.
    fn mark_webhook_delivery_due(
        &mut self,
        delivery_id: Uuid,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Lists recent audit events ordered by creation time descending.
    fn list_audit_records(
        &mut self,
        limit: i64,
    ) -> impl Future<Output = Result<Vec<AuditRecordRow>, PersistError>> + Send;
}

/// Input for recording a deduplicated inbound payment webhook event.
#[derive(Debug, Clone, Copy)]
pub struct NewInboundWebhookEvent<'a> {
    /// Event record UUID.
    pub id: Uuid,
    /// Payment provider identifier (for example `"razorpay"`).
    pub provider: &'a str,
    /// Provider-supplied event identifier (for example `X-Razorpay-Event-Id`).
    pub event_id: &'a str,
    /// Provider event type (for example `"payment.captured"`).
    pub event_type: &'a str,
    /// Hex-encoded SHA-256 digest of the raw request body.
    pub payload_sha256: &'a str,
}

/// Input for staging a payment refund intent before calling an external gateway.
#[derive(Debug, Clone, Copy)]
pub struct NewPaymentRefundIntent<'a> {
    /// Intent UUID.
    pub id: Uuid,
    /// Owning order UUID.
    pub order_id: Uuid,
    /// Returned order line UUID.
    pub line_id: Uuid,
    /// Payment provider identifier (for example `"razorpay"`).
    pub provider: &'a str,
    /// Caller-supplied idempotency key for this return/refund.
    pub idempotency_key: &'a str,
    /// Refund amount in minor currency units (must be positive).
    pub amount_minor: i64,
}

/// Persisted staged refund intent row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRefundIntentRow {
    /// Intent UUID.
    pub id: Uuid,
    /// Owning order UUID.
    pub order_id: Uuid,
    /// Returned order line UUID.
    pub line_id: Uuid,
    /// Payment provider identifier.
    pub provider: String,
    /// Caller-supplied idempotency key.
    pub idempotency_key: String,
    /// Refund amount in minor currency units.
    pub amount_minor: i64,
    /// Intent lifecycle status (`pending`, `succeeded`, `failed`).
    pub status: String,
    /// Provider refund reference recorded once the gateway succeeds.
    pub refund_ref: Option<String>,
}

/// Persistence operations for payment provider bindings, inbound webhook dedupe,
/// and staged refund intents.
pub trait PaymentPort: Send {
    /// Binds an order to a payment provider and provider-side order ID if not already bound.
    ///
    /// Returns `Ok(true)` if the order was updated, or `Ok(false)` if the order already had
    /// a `provider_order_id` or did not exist.
    fn set_order_provider_order(
        &mut self,
        order_id: Uuid,
        provider: &str,
        provider_order_id: &str,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Finds an order by its `(payment_provider, provider_order_id)` binding.
    fn find_order_by_provider_order_id(
        &mut self,
        provider: &str,
        provider_order_id: &str,
    ) -> impl Future<Output = Result<Option<OrderRow>, PersistError>> + Send;

    /// Records an inbound webhook event atomically with `ON CONFLICT (provider, event_id) DO NOTHING`.
    ///
    /// Returns `Ok(true)` if the event is new, or `Ok(false)` if it was already recorded.
    fn record_inbound_webhook_event(
        &mut self,
        event: &NewInboundWebhookEvent<'_>,
    ) -> impl Future<Output = Result<bool, PersistError>> + Send;

    /// Updates the processing status and linked order/payment IDs on an inbound webhook event.
    fn update_inbound_webhook_status(
        &mut self,
        provider: &str,
        event_id: &str,
        status: &str,
        order_id: Option<Uuid>,
        provider_payment_id: Option<&str>,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;

    /// Returns the sum of `amount_minor` for all `pending` refund intents on an order.
    fn sum_pending_refund_intents(
        &mut self,
        order_id: Uuid,
    ) -> impl Future<Output = Result<i64, PersistError>> + Send;

    /// Inserts a `pending` refund intent, enforcing uniqueness on `(order_id, idempotency_key)`
    /// and on active (`pending`/`succeeded`) intents per `line_id`.
    fn insert_refund_intent(
        &mut self,
        intent: &NewPaymentRefundIntent<'_>,
    ) -> impl Future<Output = Result<PaymentRefundIntentRow, PersistError>> + Send;

    /// Marks a refund intent `succeeded` or `failed` and optionally stores `refund_ref`.
    fn complete_refund_intent(
        &mut self,
        id: Uuid,
        status: &str,
        refund_ref: Option<&str>,
    ) -> impl Future<Output = Result<(), PersistError>> + Send;
}
