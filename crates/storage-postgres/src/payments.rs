//! Postgres `PaymentPort` implementation for provider order binding, inbound
//! webhook deduplication, and staged refund intents.

use sqlx::Row;
use storage_contract::{
    NewInboundWebhookEvent, NewPaymentRefundIntent, OrderRow, PaymentPort, PaymentRefundIntentRow,
    PersistError,
};
use uuid::Uuid;

use crate::orders::{ORDER_COLUMNS, map_order};
use crate::tx::PgTx;

fn map_refund_intent(r: &sqlx::postgres::PgRow) -> PaymentRefundIntentRow {
    PaymentRefundIntentRow {
        id: r.get("id"),
        order_id: r.get("order_id"),
        line_id: r.get("line_id"),
        provider: r.get("provider"),
        idempotency_key: r.get("idempotency_key"),
        amount_minor: r.get("amount_minor"),
        status: r.get("status"),
        refund_ref: r.get("refund_ref"),
    }
}

impl PaymentPort for PgTx {
    async fn set_order_provider_order(
        &mut self,
        order_id: Uuid,
        provider: &str,
        provider_order_id: &str,
    ) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let res = sqlx::query(
            "UPDATE orders \
             SET payment_provider = $2, provider_order_id = $3 \
             WHERE id = $1 AND provider_order_id IS NULL",
        )
        .bind(order_id)
        .bind(provider)
        .bind(provider_order_id)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(res.rows_affected() == 1)
    }

    async fn find_order_by_provider_order_id(
        &mut self,
        provider: &str,
        provider_order_id: &str,
    ) -> Result<Option<OrderRow>, PersistError> {
        let tx = self.tx_mut()?;
        let sql = format!(
            "SELECT {ORDER_COLUMNS} FROM orders \
             WHERE payment_provider = $1 AND provider_order_id = $2"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(provider)
            .bind(provider_order_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(crate::error_map::map_sqlx)?;
        Ok(row.as_ref().map(map_order))
    }

    async fn record_inbound_webhook_event(
        &mut self,
        event: &NewInboundWebhookEvent<'_>,
    ) -> Result<bool, PersistError> {
        let tx = self.tx_mut()?;
        let res = sqlx::query(
            "INSERT INTO inbound_webhook_events \
             (id, provider, event_id, event_type, payload_sha256, status) \
             VALUES ($1, $2, $3, $4, $5, 'received') \
             ON CONFLICT (provider, event_id) DO NOTHING",
        )
        .bind(event.id)
        .bind(event.provider)
        .bind(event.event_id)
        .bind(event.event_type)
        .bind(event.payload_sha256)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(res.rows_affected() == 1)
    }

    async fn update_inbound_webhook_status(
        &mut self,
        provider: &str,
        event_id: &str,
        status: &str,
        order_id: Option<Uuid>,
        provider_payment_id: Option<&str>,
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "UPDATE inbound_webhook_events \
             SET status = $3, order_id = COALESCE($4, order_id), \
                 provider_payment_id = COALESCE($5, provider_payment_id), \
                 processed_at = now() \
             WHERE provider = $1 AND event_id = $2",
        )
        .bind(provider)
        .bind(event_id)
        .bind(status)
        .bind(order_id)
        .bind(provider_payment_id)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }

    async fn sum_pending_refund_intents(&mut self, order_id: Uuid) -> Result<i64, PersistError> {
        let tx = self.tx_mut()?;
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(amount_minor), 0)::BIGINT \
             FROM payment_refund_intents \
             WHERE order_id = $1 AND status = 'pending'",
        )
        .bind(order_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(total)
    }

    async fn insert_refund_intent(
        &mut self,
        intent: &NewPaymentRefundIntent<'_>,
    ) -> Result<PaymentRefundIntentRow, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "INSERT INTO payment_refund_intents \
             (id, order_id, line_id, provider, idempotency_key, amount_minor, status) \
             VALUES ($1, $2, $3, $4, $5, $6, 'pending') \
             RETURNING id, order_id, line_id, provider, idempotency_key, amount_minor, status, refund_ref",
        )
        .bind(intent.id)
        .bind(intent.order_id)
        .bind(intent.line_id)
        .bind(intent.provider)
        .bind(intent.idempotency_key)
        .bind(intent.amount_minor)
        .fetch_one(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(map_refund_intent(&row))
    }

    async fn complete_refund_intent(
        &mut self,
        id: Uuid,
        status: &str,
        refund_ref: Option<&str>,
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "UPDATE payment_refund_intents \
             SET status = $2, refund_ref = COALESCE($3, refund_ref), updated_at = now() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(refund_ref)
        .execute(&mut **tx)
        .await
        .map_err(crate::error_map::map_sqlx)?;
        Ok(())
    }
}
