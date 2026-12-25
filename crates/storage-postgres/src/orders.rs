//! Postgres implementation of `OrderOutboxPort`.

use sqlx::Row;
use storage_contract::{
    AuditRecordRow, DraftOrderUpdate, OrderLineRow, OrderOutboxPort, OrderReturnRow, OrderRow,
    OrderTransition, OutboxEventRow, PersistError, WebhookDeliveryRow, WebhookEndpointRow,
};
use uuid::Uuid;

use crate::PgTx;

fn map_outbox(row: sqlx::postgres::PgRow) -> OutboxEventRow {
    let published_at: Option<time::OffsetDateTime> = row.get("published_at");
    OutboxEventRow {
        id: row.get("id"),
        topic: row.get("topic"),
        payload: row.get("payload"),
        published: published_at.is_some(),
    }
}

/// Shared order projection. Every SELECT and RETURNING clause uses this list so
/// `map_order` always sees the same columns.
pub(crate) const ORDER_COLUMNS: &str = "id, vendor_id, warehouse_id, product_id, quantity, currency, \
     subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
     payment_ref, fulfillment_ref, idempotency_key, \
     authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key, \
     tax_bps, place_idempotency_key, promotion_id, discount_minor, shipping_minor, \
     shipping_quote_id, refunded_minor, guest_email, ship_to_state_code, tax_provider, \
     payment_provider, provider_order_id";

const RETURN_COLUMNS: &str =
    "id, order_id, line_id, return_ref, refund_ref, refund_minor, idempotency_key";

/// Shared order line projection.
const LINE_COLUMNS: &str = "id, order_id, product_id, variant_id, warehouse_id, quantity, \
     unit_price_minor, line_subtotal_minor, reservation_id, fulfillment_state, \
     fulfillment_ref, fulfilled_at, discount_minor, tax_minor, cgst_minor, sgst_minor, \
     utgst_minor, igst_minor, hsn_code, tax_rate_bps, tax_provider";

pub(crate) fn map_order(r: &sqlx::postgres::PgRow) -> OrderRow {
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
        tax_bps: r.get("tax_bps"),
        place_idempotency_key: r.get("place_idempotency_key"),
        promotion_id: r.get("promotion_id"),
        discount_minor: r.get("discount_minor"),
        shipping_minor: r.get("shipping_minor"),
        shipping_quote_id: r.get("shipping_quote_id"),
        refunded_minor: r.get("refunded_minor"),
        guest_email: r.get("guest_email"),
        ship_to_state_code: r.get("ship_to_state_code"),
        tax_provider: r.get("tax_provider"),
        payment_provider: r.get("payment_provider"),
        provider_order_id: r.get("provider_order_id"),
    }
}

fn map_return(r: &sqlx::postgres::PgRow) -> OrderReturnRow {
    OrderReturnRow {
        id: r.get("id"),
        order_id: r.get("order_id"),
        line_id: r.get("line_id"),
        return_ref: r.get("return_ref"),
        refund_ref: r.get("refund_ref"),
        refund_minor: r.get("refund_minor"),
        idempotency_key: r.get("idempotency_key"),
    }
}

fn map_line(r: &sqlx::postgres::PgRow) -> OrderLineRow {
    OrderLineRow {
        id: r.get("id"),
        order_id: r.get("order_id"),
        product_id: r.get("product_id"),
        variant_id: r.get("variant_id"),
        warehouse_id: r.get("warehouse_id"),
        quantity: r.get("quantity"),
        unit_price_minor: r.get("unit_price_minor"),
        line_subtotal_minor: r.get("line_subtotal_minor"),
        reservation_id: r.get("reservation_id"),
        fulfillment_state: r.get("fulfillment_state"),
        fulfillment_ref: r.get("fulfillment_ref"),
        fulfilled_at: r.get("fulfilled_at"),
        discount_minor: r.get("discount_minor"),
        tax_minor: r.get("tax_minor"),
        cgst_minor: r.get("cgst_minor"),
        sgst_minor: r.get("sgst_minor"),
        utgst_minor: r.get("utgst_minor"),
        igst_minor: r.get("igst_minor"),
        hsn_code: r.get("hsn_code"),
        tax_rate_bps: r.get("tax_rate_bps"),
        tax_provider: r.get("tax_provider"),
    }
}

impl OrderOutboxPort for PgTx {
    async fn create_order(&mut self, row: &OrderRow) -> Result<OrderRow, PersistError> {
        let tx = self.tx_mut()?;
        let existing_sql = format!("SELECT {ORDER_COLUMNS} FROM orders WHERE idempotency_key = $1");
        if let Some(existing) = sqlx::query(sqlx::AssertSqlSafe(existing_sql))
            .bind(&row.idempotency_key)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?
        {
            return Ok(map_order(&existing));
        }

        let insert_sql = format!(
            "INSERT INTO orders (id, vendor_id, warehouse_id, product_id, quantity, currency, \
                    subtotal_minor, tax_minor, tax_lines, total_minor, reservation_id, state, \
                    payment_ref, fulfillment_ref, idempotency_key, \
                    authorize_idempotency_key, pay_idempotency_key, fulfill_idempotency_key, \
                    tax_bps, place_idempotency_key, promotion_id, discount_minor, shipping_minor, \
                    shipping_quote_id, refunded_minor, guest_email, ship_to_state_code, tax_provider) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
                     $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28) \
             RETURNING {ORDER_COLUMNS}"
        );
        let inserted = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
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
            .bind(row.tax_bps)
            .bind(&row.place_idempotency_key)
            .bind(row.promotion_id)
            .bind(row.discount_minor)
            .bind(row.shipping_minor)
            .bind(row.shipping_quote_id)
            .bind(row.refunded_minor)
            .bind(&row.guest_email)
            .bind(&row.ship_to_state_code)
            .bind(&row.tax_provider)
            .fetch_one(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;

        Ok(map_order(&inserted))
    }

    async fn get_order(&mut self, id: Uuid) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!("SELECT {ORDER_COLUMNS} FROM orders WHERE id = $1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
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
        let sql = format!("SELECT {ORDER_COLUMNS} FROM orders WHERE idempotency_key = $1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(idempotency_key)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn list_orders(&mut self) -> Result<Vec<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!("SELECT {ORDER_COLUMNS} FROM orders ORDER BY created_at DESC");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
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
        let sql = format!(
            "UPDATE orders \
             SET state = $3, \
                 payment_ref = COALESCE($4, payment_ref), \
                 fulfillment_ref = COALESCE($5, fulfillment_ref), \
                 authorize_idempotency_key = COALESCE($6, authorize_idempotency_key), \
                 pay_idempotency_key = COALESCE($7, pay_idempotency_key), \
                 fulfill_idempotency_key = COALESCE($8, fulfill_idempotency_key), \
                 updated_at = now() \
             WHERE id = $1 AND state = $2 \
             RETURNING {ORDER_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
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

    async fn update_draft_order(
        &mut self,
        u: &DraftOrderUpdate<'_>,
    ) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!(
            "UPDATE orders \
             SET state = $3, \
                 currency = $4, \
                 subtotal_minor = $5, \
                 tax_minor = $6, \
                 tax_lines = $7, \
                 total_minor = $8, \
                 warehouse_id = $9, \
                 product_id = $10, \
                 quantity = $11, \
                 reservation_id = $12, \
                 place_idempotency_key = COALESCE($13, place_idempotency_key), \
                 promotion_id = $14, \
                 discount_minor = $15, \
                 shipping_minor = $16, \
                 shipping_quote_id = $17, \
                 tax_provider = $18, \
                 updated_at = now() \
             WHERE id = $1 AND state = $2 \
             RETURNING {ORDER_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(u.id)
            .bind(u.expected_state)
            .bind(u.next_state)
            .bind(u.currency)
            .bind(u.subtotal_minor)
            .bind(u.tax_minor)
            .bind(&u.tax_lines)
            .bind(u.total_minor)
            .bind(u.warehouse_id)
            .bind(u.product_id)
            .bind(u.quantity)
            .bind(u.reservation_id)
            .bind(u.place_idempotency_key)
            .bind(u.promotion_id)
            .bind(u.discount_minor)
            .bind(u.shipping_minor)
            .bind(u.shipping_quote_id)
            .bind(u.tax_provider)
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

    async fn insert_order_line(&mut self, line: &OrderLineRow) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO order_lines (id, order_id, product_id, variant_id, warehouse_id, \
                    quantity, unit_price_minor, line_subtotal_minor, reservation_id, \
                    fulfillment_state, fulfillment_ref, fulfilled_at, discount_minor, tax_minor, \
                    cgst_minor, sgst_minor, utgst_minor, igst_minor, hsn_code, tax_rate_bps, \
                    tax_provider) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, \
                     $17, $18, $19, $20, $21)",
        )
        .bind(line.id)
        .bind(line.order_id)
        .bind(line.product_id)
        .bind(line.variant_id)
        .bind(line.warehouse_id)
        .bind(line.quantity)
        .bind(line.unit_price_minor)
        .bind(line.line_subtotal_minor)
        .bind(line.reservation_id)
        .bind(&line.fulfillment_state)
        .bind(&line.fulfillment_ref)
        .bind(line.fulfilled_at)
        .bind(line.discount_minor)
        .bind(line.tax_minor)
        .bind(line.cgst_minor)
        .bind(line.sgst_minor)
        .bind(line.utgst_minor)
        .bind(line.igst_minor)
        .bind(&line.hsn_code)
        .bind(line.tax_rate_bps)
        .bind(&line.tax_provider)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn list_order_lines(
        &mut self,
        order_id: Uuid,
    ) -> Result<Vec<OrderLineRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!("SELECT {LINE_COLUMNS} FROM order_lines WHERE order_id = $1 ORDER BY id");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(order_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(rows.iter().map(map_line).collect())
    }

    async fn replace_order_lines(
        &mut self,
        order_id: Uuid,
        lines: &[OrderLineRow],
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query("DELETE FROM order_lines WHERE order_id = $1")
            .bind(order_id)
            .execute(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        for line in lines {
            sqlx::query(
                "INSERT INTO order_lines (id, order_id, product_id, variant_id, warehouse_id, \
                        quantity, unit_price_minor, line_subtotal_minor, reservation_id, \
                        fulfillment_state, fulfillment_ref, fulfilled_at, discount_minor, \
                        tax_minor, cgst_minor, sgst_minor, utgst_minor, igst_minor, hsn_code, \
                        tax_rate_bps, tax_provider) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                         $16, $17, $18, $19, $20, $21)",
            )
            .bind(line.id)
            .bind(order_id)
            .bind(line.product_id)
            .bind(line.variant_id)
            .bind(line.warehouse_id)
            .bind(line.quantity)
            .bind(line.unit_price_minor)
            .bind(line.line_subtotal_minor)
            .bind(line.reservation_id)
            .bind(&line.fulfillment_state)
            .bind(&line.fulfillment_ref)
            .bind(line.fulfilled_at)
            .bind(line.discount_minor)
            .bind(line.tax_minor)
            .bind(line.cgst_minor)
            .bind(line.sgst_minor)
            .bind(line.utgst_minor)
            .bind(line.igst_minor)
            .bind(&line.hsn_code)
            .bind(line.tax_rate_bps)
            .bind(&line.tax_provider)
            .execute(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        }
        Ok(())
    }

    async fn lock_order(&mut self, id: Uuid) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!("SELECT {ORDER_COLUMNS} FROM orders WHERE id = $1 FOR UPDATE");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn fulfill_open_line(
        &mut self,
        order_id: Uuid,
        line_id: Uuid,
        fulfillment_ref: &str,
    ) -> Result<Option<OrderLineRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!(
            "UPDATE order_lines \
             SET fulfillment_state = 'fulfilled', \
                 fulfillment_ref = $3, \
                 fulfilled_at = now() \
             WHERE id = $1 AND order_id = $2 AND fulfillment_state = 'open' \
             RETURNING {LINE_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(line_id)
            .bind(order_id)
            .bind(fulfillment_ref)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_line))
    }

    async fn find_order_fulfillment(
        &mut self,
        order_id: Uuid,
        idempotency_key: &str,
    ) -> Result<Option<Vec<Uuid>>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT line_ids FROM order_fulfillments \
             WHERE order_id = $1 AND idempotency_key = $2",
        )
        .bind(order_id)
        .bind(idempotency_key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(row.map(|r| r.get("line_ids")))
    }

    async fn insert_order_fulfillment(
        &mut self,
        order_id: Uuid,
        idempotency_key: &str,
        line_ids: &[Uuid],
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO order_fulfillments (order_id, idempotency_key, line_ids) \
             VALUES ($1, $2, $3)",
        )
        .bind(order_id)
        .bind(idempotency_key)
        .bind(line_ids)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn insert_order_return(&mut self, row: &OrderReturnRow) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO order_returns \
             (id, order_id, line_id, return_ref, refund_ref, refund_minor, idempotency_key) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(row.id)
        .bind(row.order_id)
        .bind(row.line_id)
        .bind(&row.return_ref)
        .bind(&row.refund_ref)
        .bind(row.refund_minor)
        .bind(&row.idempotency_key)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn find_order_return_by_key(
        &mut self,
        order_id: Uuid,
        idempotency_key: &str,
    ) -> Result<Option<OrderReturnRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!(
            "SELECT {RETURN_COLUMNS} FROM order_returns \
             WHERE order_id = $1 AND idempotency_key = $2"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(order_id)
            .bind(idempotency_key)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_return))
    }

    async fn find_order_return_by_line(
        &mut self,
        line_id: Uuid,
    ) -> Result<Option<OrderReturnRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!("SELECT {RETURN_COLUMNS} FROM order_returns WHERE line_id = $1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(line_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_return))
    }

    async fn list_order_returns(
        &mut self,
        order_id: Uuid,
    ) -> Result<Vec<OrderReturnRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql =
            format!("SELECT {RETURN_COLUMNS} FROM order_returns WHERE order_id = $1 ORDER BY id");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(order_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(rows.iter().map(map_return).collect())
    }

    async fn add_refunded_minor(
        &mut self,
        order_id: Uuid,
        amount: i64,
    ) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!(
            "UPDATE orders SET refunded_minor = refunded_minor + $2, updated_at = now() \
             WHERE id = $1 RETURNING {ORDER_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(order_id)
            .bind(amount)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn list_outbox_events(&mut self) -> Result<Vec<OutboxEventRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, topic, payload, published_at FROM outbox_events ORDER BY created_at ASC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(rows.into_iter().map(map_outbox).collect())
    }

    async fn claim_lifecycle_outbox(
        &mut self,
        limit: i64,
    ) -> Result<Vec<OutboxEventRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "UPDATE outbox_events SET claimed_until = now() + interval '30 seconds' \
             WHERE id IN ( \
               SELECT id FROM outbox_events \
               WHERE published_at IS NULL \
                 AND (claimed_until IS NULL OR claimed_until < now()) \
                 AND topic IN ( \
                   'order.created', 'order.placed', 'order.authorized', 'order.paid', \
                   'order.fulfilled', 'order.cancelled', 'order.returned', 'order.refunded' \
                 ) \
               ORDER BY created_at ASC \
               FOR UPDATE SKIP LOCKED \
               LIMIT $1 \
             ) \
             RETURNING id, topic, payload, published_at",
        )
        .bind(limit)
        .fetch_all(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(rows.into_iter().map(map_outbox).collect())
    }

    async fn mark_outbox_published(&mut self, event_id: Uuid) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "UPDATE outbox_events SET published_at = now(), claimed_until = NULL WHERE id = $1",
        )
        .bind(event_id)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn insert_webhook_endpoint(
        &mut self,
        endpoint: &WebhookEndpointRow,
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO webhook_endpoints (id, url, secret, disabled) VALUES ($1, $2, $3, $4)",
        )
        .bind(endpoint.id)
        .bind(&endpoint.url)
        .bind(&endpoint.secret)
        .bind(endpoint.disabled)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn list_webhook_endpoints(&mut self) -> Result<Vec<WebhookEndpointRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, url, secret, disabled FROM webhook_endpoints ORDER BY created_at ASC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(rows
            .into_iter()
            .map(|row| WebhookEndpointRow {
                id: row.get("id"),
                url: row.get("url"),
                secret: row.get("secret"),
                disabled: row.get("disabled"),
            })
            .collect())
    }

    async fn disable_webhook_endpoint(&mut self, endpoint_id: Uuid) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let result = sqlx::query("UPDATE webhook_endpoints SET disabled = TRUE WHERE id = $1")
            .bind(endpoint_id)
            .execute(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(result.rows_affected() > 0)
    }

    async fn insert_webhook_delivery(
        &mut self,
        delivery: &WebhookDeliveryRow,
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO webhook_deliveries \
             (id, endpoint_id, event_id, attempt, status, last_http_status, next_retry_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (endpoint_id, event_id) DO NOTHING",
        )
        .bind(delivery.id)
        .bind(delivery.endpoint_id)
        .bind(delivery.event_id)
        .bind(delivery.attempt)
        .bind(&delivery.status)
        .bind(delivery.last_http_status)
        .bind(delivery.next_retry_at)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn update_webhook_delivery(
        &mut self,
        delivery: &WebhookDeliveryRow,
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "UPDATE webhook_deliveries \
             SET attempt = $2, status = $3, last_http_status = $4, next_retry_at = $5 \
             WHERE id = $1",
        )
        .bind(delivery.id)
        .bind(delivery.attempt)
        .bind(&delivery.status)
        .bind(delivery.last_http_status)
        .bind(delivery.next_retry_at)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn list_webhook_deliveries(&mut self) -> Result<Vec<WebhookDeliveryRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, endpoint_id, event_id, attempt, status, last_http_status, next_retry_at \
             FROM webhook_deliveries ORDER BY created_at ASC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(rows
            .into_iter()
            .map(|row| WebhookDeliveryRow {
                id: row.get("id"),
                endpoint_id: row.get("endpoint_id"),
                event_id: row.get("event_id"),
                attempt: row.get("attempt"),
                status: row.get("status"),
                last_http_status: row.get("last_http_status"),
                next_retry_at: row.get("next_retry_at"),
            })
            .collect())
    }

    async fn mark_webhook_delivery_due(&mut self, delivery_id: Uuid) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "UPDATE webhook_deliveries SET next_retry_at = now() - interval '1 second' WHERE id = $1",
        )
        .bind(delivery_id)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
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
