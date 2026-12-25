//! Storage port traits and shared persistence errors for ecomrust.
//!
//! Implementations live in adapter crates such as `storage-postgres`.
//! Domain code depends on these ports, never on a concrete database driver.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod port;

pub use error::PersistError;
pub use port::{
    ActorScope, AuditEvent, AuditRecordRow, CatalogInventoryPort, DraftOrderUpdate, IdentityPort,
    InstalledPluginRow, InventoryLevelRow, NewInboundWebhookEvent, NewPaymentRefundIntent,
    OrderLineRow, OrderOutboxPort, OrderReturnRow, OrderRow, OrderTransition, OutboxEventRow,
    PaymentPort, PaymentRefundIntentRow, PluginPort, ProductMediaRow, ProductRow,
    ProductVariantRow, PromotionRow, PromotionShippingPort, PublicProductQuery, PublicProductSort,
    ReserveOutcome, ShippingQuoteRow, ShippingRateRow, StaffUser, StockReservationRow, StoragePort,
    StorageTx, UserStatus, WarehouseRow, WebhookDeliveryRow, WebhookEndpointRow,
};

use tracing as _;
