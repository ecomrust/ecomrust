//! Postgres implementation of `PromotionShippingPort`.

use sqlx::Row;
use storage_contract::{
    PersistError, PromotionRow, PromotionShippingPort, ShippingQuoteRow, ShippingRateRow,
};
use uuid::Uuid;

use crate::PgTx;
use crate::error_map::map_sqlx;

fn map_promotion(r: &sqlx::postgres::PgRow) -> PromotionRow {
    PromotionRow {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        code: r.get("code"),
        kind: r.get("kind"),
        value: r.get("value"),
        active: r.get("active"),
    }
}

fn map_rate(r: &sqlx::postgres::PgRow) -> ShippingRateRow {
    ShippingRateRow {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        method_code: r.get("method_code"),
        amount_minor: r.get("amount_minor"),
        currency: r.get("currency"),
        active: r.get("active"),
    }
}

fn map_quote(r: &sqlx::postgres::PgRow) -> ShippingQuoteRow {
    ShippingQuoteRow {
        id: r.get("id"),
        order_id: r.get("order_id"),
        method_code: r.get("method_code"),
        amount_minor: r.get("amount_minor"),
        currency: r.get("currency"),
    }
}

impl PromotionShippingPort for PgTx {
    async fn create_promotion(&mut self, row: &PromotionRow) -> Result<PromotionRow, PersistError> {
        let tx = self.tx_mut()?;
        let inserted = sqlx::query(
            "INSERT INTO promotions (id, vendor_id, code, kind, value, active) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             RETURNING id, vendor_id, code, kind, value, active",
        )
        .bind(row.id)
        .bind(row.vendor_id)
        .bind(&row.code)
        .bind(&row.kind)
        .bind(row.value)
        .bind(row.active)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(map_promotion(&inserted))
    }

    async fn find_promotion_by_vendor_code(
        &mut self,
        vendor_id: Uuid,
        code: &str,
    ) -> Result<Option<PromotionRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, vendor_id, code, kind, value, active \
             FROM promotions WHERE vendor_id = $1 AND code = $2",
        )
        .bind(vendor_id)
        .bind(code)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(map_promotion))
    }

    async fn find_promotion(&mut self, id: Uuid) -> Result<Option<PromotionRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, vendor_id, code, kind, value, active FROM promotions WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(map_promotion))
    }

    async fn create_shipping_rate(
        &mut self,
        row: &ShippingRateRow,
    ) -> Result<ShippingRateRow, PersistError> {
        let tx = self.tx_mut()?;
        let inserted = sqlx::query(
            "INSERT INTO shipping_rates (id, vendor_id, method_code, amount_minor, currency, active) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             RETURNING id, vendor_id, method_code, amount_minor, currency, active",
        )
        .bind(row.id)
        .bind(row.vendor_id)
        .bind(&row.method_code)
        .bind(row.amount_minor)
        .bind(&row.currency)
        .bind(row.active)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(map_rate(&inserted))
    }

    async fn find_active_shipping_rate(
        &mut self,
        vendor_id: Uuid,
        method_code: &str,
    ) -> Result<Option<ShippingRateRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, vendor_id, method_code, amount_minor, currency, active \
             FROM shipping_rates \
             WHERE vendor_id = $1 AND method_code = $2 AND active = true",
        )
        .bind(vendor_id)
        .bind(method_code)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(map_rate))
    }

    async fn insert_shipping_quote(
        &mut self,
        row: &ShippingQuoteRow,
    ) -> Result<ShippingQuoteRow, PersistError> {
        let tx = self.tx_mut()?;
        let inserted = sqlx::query(
            "INSERT INTO shipping_quotes (id, order_id, method_code, amount_minor, currency) \
             VALUES ($1, $2, $3, $4, $5) \
             RETURNING id, order_id, method_code, amount_minor, currency",
        )
        .bind(row.id)
        .bind(row.order_id)
        .bind(&row.method_code)
        .bind(row.amount_minor)
        .bind(&row.currency)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(map_quote(&inserted))
    }

    async fn list_shipping_quotes(
        &mut self,
        order_id: Uuid,
    ) -> Result<Vec<ShippingQuoteRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, order_id, method_code, amount_minor, currency \
             FROM shipping_quotes WHERE order_id = $1 ORDER BY created_at ASC, id ASC",
        )
        .bind(order_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.iter().map(map_quote).collect())
    }
}
