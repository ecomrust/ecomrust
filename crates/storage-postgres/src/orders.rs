//! Postgres implementation of `OrderOutboxPort`.

use sqlx::Row;
use storage_contract::{
    AuditRecordRow, OrderOutboxPort, OrderRow, OrderTransition, OutboxEventRow, PersistError,
};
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
        tax_lines: r.get("tax_lines"),
        total_minor: r.get("total_minor"),
        reservation_id: r.get("reservation_id"),
        state: r.get("state"),
        payment_ref: r.get("payment_ref"),
        fulfillment_ref: r.get("fulfillment_ref"),
        idempotency_key: r.get("idempotency_key"),
        authorize_idempotency_key: r.get("authorize_idempotency_key"),
        pay_idempotency_key: r.get("pay_idempotency_key"),
        fulfill_idempotency_key: r.get("fulfill_idempotency_key"),
    }
}

impl OrderOutboxPort for PgTx {
    async fn create_order(&mut self, row: &OrderRow) -> Result<OrderRow, PersistError> {
        let tx = self.tx_mut()?;
        if let Some(existing) = sqlx::query(
            "SELECT id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key, \
                    authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key \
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
                    subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key, \
                    authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18) \
             RETURNING id, vendor_id, warehouse_id, product_id, quantity, currency, \
                       subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                       payment_ref, fulfillment_ref, idempotency_key, \
                       authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key",
        )
        .bind(row.id)
        .bind(row.vendor_id)
        .bind(row.warehouse_id)
        .bind(row.product_id)
        .bind(row.quantity)
        .bind(&row.currency)
        .bind(row.subtotal_minor)
        .bind(row.tax_minor)
        .bind(&row.tax_lines)
        .bind(row.total_minor)
        .bind(row.reservation_id)
        .bind(&row.state)
        .bind(&row.payment_ref)
        .bind(&row.fulfillment_ref)
        .bind(&row.idempotency_key)
        .bind(&row.authorize_idempotency_key)
        .bind(&row.pay_idempotency_key)
        .bind(&row.fulfill_idempotency_key)
        .fetch_one(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;

        Ok(map_order(&inserted))
    }

    async fn get_order(&mut self, id: Uuid) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key, \
                    authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key \
             FROM orders WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn find_order_by_idempotency_key(
        &mut self,
        idempotency_key: &str,
    ) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key, \
                    authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key \
             FROM orders WHERE idempotency_key = $1",
        )
        .bind(idempotency_key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn list_orders(&mut self) -> Result<Vec<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key, \
                    authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key \
             FROM orders ORDER BY created_at DESC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(rows.iter().map(map_order).collect())
    }

    async fn transition_order_state(
        &mut self,
        t: OrderTransition<'_>,
    ) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "UPDATE orders \
             SET state = $3, \
                 payment_ref = COALESCE($4, payment_ref), \
                 fulfillment_ref = COALESCE($5, fulfillment_ref), \
                 authorize_idempotency_key = COALESCE($6, authorize_idempotency_key), \
                 pay_idempotency_key = COALESCE($7, pay_idempotency_key), \
                 fulfill_idempotency_key = COALESCE($8, fulfill_idempotency_key), \
                 updated_at = now() \
             WHERE id = $1 AND state = $2 \
             RETURNING id, vendor_id, warehouse_id, product_id, quantity, currency, \
                       subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                       payment_ref, fulfillment_ref, idempotency_key, \
                       authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key",
        )
        .bind(t.id)
        .bind(t.expected_state)
        .bind(t.next_state)
        .bind(t.payment_ref)
        .bind(t.fulfillment_ref)
        .bind(t.authorize_idempotency_key)
        .bind(t.pay_idempotency_key)
        .bind(t.fulfill_idempotency_key)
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
