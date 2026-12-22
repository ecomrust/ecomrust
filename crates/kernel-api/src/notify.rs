//! Outbox dispatcher, log notifier, and signed webhook delivery.

use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use plugin_host::{Capability, ConsentGrant, ExecutionLimits, PluginManifest, authorize_install};
use sha2::Sha256;
use storage_contract::PluginPort;
use storage_contract::{
    OrderOutboxPort, OutboxEventRow, PersistError, StoragePort, StorageTx, WebhookDeliveryRow,
    WebhookEndpointRow,
};
use storage_postgres::PgStore;
use tracing::info;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Result of one dispatch pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReport {
    /// Lifecycle rows claimed and recorded by this pass.
    pub notified: usize,
    /// Notifier that recorded the intents.
    pub notifier: &'static str,
}

/// Claims unpublished lifecycle events, records the log notifier, delivers webhooks, and publishes them.
///
/// # Errors
///
/// Returns the persistence error when a claim, delivery record, publish, or commit fails.
pub async fn dispatch_outbox(store: &PgStore) -> Result<DispatchReport, PersistError> {
    let mut claim_tx = store.begin().await?;
    let claimed = claim_tx.claim_lifecycle_outbox(32).await?;
    let endpoints = claim_tx.list_webhook_endpoints().await?;
    let plugins = claim_tx.list_installed_plugins().await?;
    claim_tx.commit().await?;
    let plugin_ran = run_notification_plugins(&plugins);

    let active: Vec<WebhookEndpointRow> = endpoints
        .into_iter()
        .filter(|endpoint| !endpoint.disabled)
        .collect();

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
        for endpoint in &active {
            deliver_one(store, endpoint, event).await?;
        }
    }

    if !claimed.is_empty() {
        let mut publish_tx = store.begin().await?;
        for event in &claimed {
            publish_tx.mark_outbox_published(event.id).await?;
        }
        publish_tx.commit().await?;
    }

    retry_due_deliveries(store).await?;

    Ok(DispatchReport {
        notified: claimed.len(),
        notifier: if plugin_ran { "plugin" } else { "log" },
    })
}

fn run_notification_plugins(plugins: &[storage_contract::InstalledPluginRow]) -> bool {
    let mut ran = false;
    for plugin in plugins
        .iter()
        .filter(|plugin| plugin.kind == "notification")
    {
        let granted = plugin
            .granted_capabilities
            .iter()
            .filter_map(|name| Capability::parse(name))
            .collect();
        let manifest = PluginManifest {
            id: plugin.id.clone(),
            name: plugin.name.clone(),
            version: plugin.version.clone(),
            kind: plugin_host::PluginKind::Notification,
            abi_version: plugin.abi_version.clone(),
            checksum_sha256: plugin.checksum_sha256.clone(),
            requested_capabilities: plugin
                .granted_capabilities
                .iter()
                .filter_map(|name| Capability::parse(name))
                .collect(),
            entrypoint: plugin.entrypoint.clone(),
        };
        let consent = ConsentGrant {
            consented_by: plugin.consented_by,
            granted,
        };
        let Ok((_, sandbox)) = authorize_install(&manifest, &plugin.artifact_bytes, Some(&consent))
        else {
            continue;
        };
        if sandbox
            .execute_entrypoint(
                &plugin.artifact_bytes,
                &plugin.entrypoint,
                ExecutionLimits::default(),
            )
            .is_ok()
        {
            ran = true;
        }
    }
    ran
}

/// Runs [`dispatch_outbox`] until the process exits.
pub async fn run_outbox_worker(store: PgStore) {
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        ticker.tick().await;
        if let Err(err) = dispatch_outbox(&store).await {
            tracing::warn!(error = %err, "outbox dispatch failed");
        }
    }
}

async fn retry_due_deliveries(store: &PgStore) -> Result<(), PersistError> {
    let mut tx = store.begin().await?;
    let deliveries = tx.list_webhook_deliveries().await?;
    let endpoints = tx.list_webhook_endpoints().await?;
    let events = tx.list_outbox_events().await?;
    tx.commit().await?;
    let now = time::OffsetDateTime::now_utc();
    for delivery in deliveries {
        if delivery.status != "pending" {
            continue;
        }
        let Some(next_retry_at) = delivery.next_retry_at else {
            continue;
        };
        if next_retry_at > now {
            continue;
        }
        let Some(endpoint) = endpoints
            .iter()
            .find(|endpoint| endpoint.id == delivery.endpoint_id && !endpoint.disabled)
        else {
            continue;
        };
        let Some(event) = events.iter().find(|event| event.id == delivery.event_id) else {
            continue;
        };
        deliver_one(store, endpoint, event).await?;
    }
    Ok(())
}

async fn deliver_one(
    store: &PgStore,
    endpoint: &WebhookEndpointRow,
    event: &OutboxEventRow,
) -> Result<(), PersistError> {
    let mut delivery = WebhookDeliveryRow {
        id: Uuid::now_v7(),
        endpoint_id: endpoint.id,
        event_id: event.id,
        attempt: 0,
        status: "pending".to_owned(),
        last_http_status: None,
        next_retry_at: None,
    };
    let mut insert_tx = store.begin().await?;
    insert_tx.insert_webhook_delivery(&delivery).await?;
    let existing = insert_tx
        .list_webhook_deliveries()
        .await?
        .into_iter()
        .find(|row| row.endpoint_id == endpoint.id && row.event_id == event.id);
    insert_tx.commit().await?;
    if let Some(row) = existing {
        if row.status == "delivered" {
            return Ok(());
        }
        delivery = row;
    }

    let body = serde_json::json!({
        "id": event.id,
        "topic": event.topic,
        "payload": event.payload,
    })
    .to_string();
    let timestamp = time::OffsetDateTime::now_utc().unix_timestamp().to_string();
    let signature = sign(&endpoint.secret, &timestamp, &body);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(PersistError::other)?;
    let response = client
        .post(&endpoint.url)
        .header("content-type", "application/json")
        .header("x-ecom-timestamp", &timestamp)
        .header("x-ecom-signature", signature)
        .body(body)
        .send()
        .await;

    delivery.attempt += 1;
    match response {
        Ok(response) if response.status().is_success() => {
            delivery.status = "delivered".to_owned();
            delivery.last_http_status = Some(i32::from(response.status().as_u16()));
            delivery.next_retry_at = None;
        }
        Ok(response) => {
            delivery.last_http_status = Some(i32::from(response.status().as_u16()));
            schedule_retry(&mut delivery);
        }
        Err(_) => {
            delivery.last_http_status = None;
            schedule_retry(&mut delivery);
        }
    }

    let mut update_tx = store.begin().await?;
    update_tx.update_webhook_delivery(&delivery).await?;
    update_tx.commit().await?;
    Ok(())
}

fn schedule_retry(delivery: &mut WebhookDeliveryRow) {
    if delivery.attempt >= 6 {
        delivery.status = "failed".to_owned();
        delivery.next_retry_at = None;
        return;
    }
    let seconds = match delivery.attempt {
        1 => 1,
        2 => 5,
        3 => 30,
        4 => 120,
        _ => 600,
    };
    delivery.status = "pending".to_owned();
    delivery.next_retry_at =
        Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds));
}

fn sign(secret: &str, timestamp: &str, body: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts a key of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body.as_bytes());
    let digest = mac.finalize().into_bytes();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256={hex}")
}
