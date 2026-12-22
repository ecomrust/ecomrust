//! Outbox dispatcher and the default log notifier.

use storage_contract::{OrderOutboxPort, PersistError, StoragePort, StorageTx};
use storage_postgres::PgStore;
use tracing::info;

/// Result of one dispatch pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReport {
    /// Lifecycle rows claimed and recorded by this pass.
    pub notified: usize,
    /// Notifier that recorded the intents.
    pub notifier: &'static str,
}

/// Claims unpublished lifecycle events, records the log notifier, and publishes them.
///
/// # Errors
///
/// Returns the persistence error when a claim, publish, or commit fails.
pub async fn dispatch_outbox(store: &PgStore) -> Result<DispatchReport, PersistError> {
    let mut claim_tx = store.begin().await?;
    let claimed = claim_tx.claim_lifecycle_outbox(32).await?;
    claim_tx.commit().await?;

    for event in &claimed {
        let order_id = event
            .payload
            .get("order_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        info!(
            event_id = %event.id,
            topic = %event.topic,
            order_id,
            "notification intent"
        );
    }

    if !claimed.is_empty() {
        let mut publish_tx = store.begin().await?;
        for event in &claimed {
            publish_tx.mark_outbox_published(event.id).await?;
        }
        publish_tx.commit().await?;
    }

    Ok(DispatchReport {
        notified: claimed.len(),
        notifier: "log",
    })
}
