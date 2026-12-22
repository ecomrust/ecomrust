//! Postgres implementation of `OrderOutboxPort`.

use sqlx::Row;
use storage_contract::{AuditRecordRow, OrderOutboxPort, OrderRow, OutboxEventRow, PersistError};
use uuid::Uuid;

use crate::PgTx;

fn map_order(r: &sqlx::postgres::PgRow) -> OrderRow {
    OrderRow {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        warehouse_id: r.get("warehouse_id"),
        product_id: r.get("product_id"),
        quantity: r.get("quantity"),
        currency: r.get("currency"),
        subtotal_minor: r.get("subtotal_minor"),
        tax_minor: r.get("tax_minor"),
        total_minor: r.get("total_minor"),
        reservation_id: r.get("reservation_id"),
        state: r.get("state"),
        payment_ref: r.get("payment_ref"),
        fulfillment_ref: r.get("fulfillment_ref"),
        idempotency_key: r.get("idempotency_key"),
    }
}

impl OrderOutboxPort for PgTx {
    async fn create_order(&mut self, row: &OrderRow) -> Result<OrderRow, PersistError> {
        let tx = self.tx_mut()?;
        if let Some(existing) = sqlx::query(
            "SELECT id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key \
             FROM orders WHERE idempotency_key = $1",
        )
        .bind(&row.idempotency_key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?
        {
            return Ok(map_order(&existing));
        }

        let inserted = sqlx::query(
            "INSERT INTO orders (id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
             RETURNING id, vendor_id, warehouse_id, product_id, quantity, currency, \
                       subtotal_minor, tax_minor, total_minor, reservation_id, state, \
                       payment_ref, fulfillment_ref, idempotency_key",
        )
        .bind(row.id)
        .bind(row.vendor_id)
        .bind(row.warehouse_id)
        .bind(row.product_id)
        .bind(row.quantity)
        .bind(&row.currency)
        .bind(row.subtotal_minor)
        .bind(row.tax_minor)
        .bind(row.total_minor)
        .bind(row.reservation_id)
        .bind(&row.state)
        .bind(&row.payment_ref)
        .bind(&row.fulfillment_ref)
        .bind(&row.idempotency_key)
        .fetch_one(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;

        Ok(map_order(&inserted))
    }

    async fn get_order(&mut self, id: Uuid) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key \
             FROM orders WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn list_orders(&mut self) -> Result<Vec<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key \
             FROM orders ORDER BY created_at DESC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(rows.iter().map(map_order).collect())
    }

    async fn transition_order_state(
        &mut self,
        id: Uuid,
        expected_state: &str,
        next_state: &str,
        payment_ref: Option<&str>,
        fulfillment_ref: Option<&str>,
    ) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "UPDATE orders \
             SET state = $3, \
                 payment_ref = COALESCE($4, payment_ref), \
                 fulfillment_ref = COALESCE($5, fulfillment_ref), \
                 updated_at = now() \
             WHERE id = $1 AND state = $2 \
             RETURNING id, vendor_id, warehouse_id, product_id, quantity, currency, \
                       subtotal_minor, tax_minor, total_minor, reservation_id, state, \
                       payment_ref, fulfillment_ref, idempotency_key",
        )
        .bind(id)
        .bind(expected_state)
        .bind(next_state)
        .bind(payment_ref)
        .bind(fulfillment_ref)
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn append_outbox_event(&mut self, event: &OutboxEventRow) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("INSERT INTO outbox_events (id, topic, payload) VALUES ($1, $2, $3)")
            .bind(event.id)
            .bind(&event.topic)
            .bind(&event.payload)
            .execute(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn list_outbox_events(&mut self) -> Result<Vec<OutboxEventRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows =
            sqlx::query("SELECT id, topic, payload FROM outbox_events ORDER BY created_at ASC")
                .fetch_all(&mut **tx)
                .await
                .map_err(crate::error_map::map_sqlx)?;
        Ok(rows
            .into_iter()
            .map(|r| OutboxEventRow {
                id: r.get("id"),
                topic: r.get("topic"),
                payload: r.get("payload"),
            })
            .collect())
    }

    async fn list_audit_records(
        &mut self,
        limit: i64,
    ) -> Result<Vec<AuditRecordRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, actor, action, subject \
             FROM audit_events ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(rows
            .into_iter()
            .map(|r| AuditRecordRow {
                id: r.get("id"),
                actor: r.get("actor"),
                action: r.get("action"),
                subject: r.get("subject"),
            })
            .collect())
    }
}
