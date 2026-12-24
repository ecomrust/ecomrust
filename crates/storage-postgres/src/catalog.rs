use sqlx::{Postgres, QueryBuilder, Row};
use storage_contract::{
    CatalogInventoryPort, InventoryLevelRow, PersistError, ProductMediaRow, ProductRow,
    ProductVariantRow, PublicProductQuery, PublicProductSort, ReserveOutcome, StockReservationRow,
    WarehouseRow,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error_map::map_sqlx;
use crate::tx::PgTx;

impl CatalogInventoryPort for PgTx {
    async fn create_product(&mut self, row: &ProductRow) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO products (id, vendor_id, sku, title, currency, price_minor, active, tax_code) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(row.id)
        .bind(row.vendor_id)
        .bind(&row.sku)
        .bind(&row.title)
        .bind(&row.currency)
        .bind(row.price_minor)
        .bind(row.active)
        .bind(&row.tax_code)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    async fn list_products(&mut self) -> Result<Vec<ProductRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, vendor_id, sku, title, currency, price_minor, active, tax_code \
             FROM products ORDER BY sku ASC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.iter().map(decode_product).collect())
    }

    async fn search_public_products(
        &mut self,
        query: &PublicProductQuery,
    ) -> Result<Vec<ProductRow>, PersistError> {
        let tx = self.tx_mut()?;
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT p.id, p.vendor_id, p.sku, p.title, p.currency, p.price_minor, p.active, p.tax_code \
             FROM products p \
             LEFT JOIN LATERAL ( \
                 SELECT \
                     COALESCE(MIN(COALESCE(v.price_minor, p.price_minor)), p.price_minor) AS eff_min_price, \
                     COALESCE(MAX(COALESCE(v.price_minor, p.price_minor)), p.price_minor) AS eff_max_price \
                 FROM product_variants v \
                 WHERE v.product_id = p.id AND v.active = TRUE \
             ) vp ON TRUE \
             WHERE p.active = TRUE",
        );

        if let Some(ref keyword) = query.q {
            let escaped = escape_ilike_pattern(keyword);
            let pattern = format!("%{escaped}%");
            qb.push(" AND (p.title ILIKE ");
            qb.push_bind(pattern.clone());
            qb.push(
                " ESCAPE '\\' OR EXISTS ( \
                    SELECT 1 FROM product_variants pv \
                    WHERE pv.product_id = p.id AND pv.active = TRUE AND (pv.size ILIKE ",
            );
            qb.push_bind(pattern.clone());
            qb.push(" ESCAPE '\\' OR pv.color ILIKE ");
            qb.push_bind(pattern);
            qb.push(" ESCAPE '\\')))");
        }

        if let Some(ref currency) = query.currency {
            qb.push(" AND p.currency = ");
            qb.push_bind(currency.clone());
        }

        if query.min_price.is_some() || query.max_price.is_some() {
            qb.push(
                " AND ((NOT EXISTS ( \
                    SELECT 1 FROM product_variants pv \
                    WHERE pv.product_id = p.id AND pv.active = TRUE \
                )",
            );
            if let Some(min_p) = query.min_price {
                qb.push(" AND p.price_minor >= ");
                qb.push_bind(min_p);
            }
            if let Some(max_p) = query.max_price {
                qb.push(" AND p.price_minor <= ");
                qb.push_bind(max_p);
            }
            qb.push(
                ") OR EXISTS ( \
                    SELECT 1 FROM product_variants pv \
                    WHERE pv.product_id = p.id AND pv.active = TRUE",
            );
            if let Some(min_p) = query.min_price {
                qb.push(" AND COALESCE(pv.price_minor, p.price_minor) >= ");
                qb.push_bind(min_p);
            }
            if let Some(max_p) = query.max_price {
                qb.push(" AND COALESCE(pv.price_minor, p.price_minor) <= ");
                qb.push_bind(max_p);
            }
            qb.push("))");
        }

        match query.sort {
            PublicProductSort::Title => qb.push(" ORDER BY p.title ASC, p.id ASC"),
            PublicProductSort::PriceAsc => {
                qb.push(" ORDER BY vp.eff_min_price ASC, p.title ASC, p.id ASC")
            }
            PublicProductSort::PriceDesc => {
                qb.push(" ORDER BY vp.eff_max_price DESC, p.title ASC, p.id ASC")
            }
        };

        if let Some(limit) = query.limit {
            qb.push(" LIMIT ");
            qb.push_bind(limit);
        }
        if query.offset > 0 {
            qb.push(" OFFSET ");
            qb.push_bind(query.offset);
        }

        let rows = qb.build().fetch_all(&mut **tx).await.map_err(map_sqlx)?;
        Ok(rows.iter().map(decode_product).collect())
    }

    async fn find_product(&mut self, id: Uuid) -> Result<Option<ProductRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, vendor_id, sku, title, currency, price_minor, active, tax_code \
             FROM products WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(decode_product))
    }

    async fn create_product_variants(
        &mut self,
        variants: &[ProductVariantRow],
    ) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        for v in variants {
            sqlx::query(
                "INSERT INTO product_variants (id, product_id, sku, size, color, price_minor, active) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(v.id)
            .bind(v.product_id)
            .bind(&v.sku)
            .bind(&v.size)
            .bind(&v.color)
            .bind(v.price_minor)
            .bind(v.active)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        }
        Ok(())
    }

    async fn list_product_variants(
        &mut self,
        product_id: Uuid,
    ) -> Result<Vec<ProductVariantRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, product_id, sku, size, color, price_minor, active \
             FROM product_variants WHERE product_id = $1 ORDER BY sku ASC",
        )
        .bind(product_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.iter().map(decode_product_variant).collect())
    }

    async fn list_all_product_variants(&mut self) -> Result<Vec<ProductVariantRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, product_id, sku, size, color, price_minor, active \
             FROM product_variants ORDER BY product_id ASC, sku ASC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.iter().map(decode_product_variant).collect())
    }

    async fn find_reservation(
        &mut self,
        reservation_id: Uuid,
    ) -> Result<Option<StockReservationRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, warehouse_id, product_id, quantity, status, idempotency_key, expires_at \
             FROM stock_reservations WHERE id = $1",
        )
        .bind(reservation_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(decode_reservation))
    }

    async fn insert_product_media(&mut self, media: &ProductMediaRow) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO product_media (id, product_id, content_type, byte_size, checksum, \
                    storage_key, idempotency_key, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(media.id)
        .bind(media.product_id)
        .bind(&media.content_type)
        .bind(media.byte_size)
        .bind(&media.checksum)
        .bind(&media.storage_key)
        .bind(&media.idempotency_key)
        .bind(media.created_at)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    async fn list_product_media(
        &mut self,
        product_id: Uuid,
    ) -> Result<Vec<ProductMediaRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, product_id, content_type, byte_size, checksum, storage_key, \
                    idempotency_key, created_at \
             FROM product_media WHERE product_id = $1 ORDER BY created_at ASC, id ASC",
        )
        .bind(product_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.iter().map(decode_product_media).collect())
    }

    async fn find_product_media(
        &mut self,
        product_id: Uuid,
        media_id: Uuid,
    ) -> Result<Option<ProductMediaRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, product_id, content_type, byte_size, checksum, storage_key, \
                    idempotency_key, created_at \
             FROM product_media WHERE product_id = $1 AND id = $2",
        )
        .bind(product_id)
        .bind(media_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(decode_product_media))
    }

    async fn find_product_media_by_idempotency_key(
        &mut self,
        product_id: Uuid,
        idempotency_key: &str,
    ) -> Result<Option<ProductMediaRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT id, product_id, content_type, byte_size, checksum, storage_key, \
                    idempotency_key, created_at \
             FROM product_media WHERE product_id = $1 AND idempotency_key = $2",
        )
        .bind(product_id)
        .bind(idempotency_key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(decode_product_media))
    }

    async fn create_warehouse(&mut self, row: &WarehouseRow) -> Result<(), PersistError> {
        let tx = self.tx_mut()?;
        sqlx::query(
            "INSERT INTO catalog_warehouses (id, vendor_id, code, name, state_code) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(row.id)
        .bind(row.vendor_id)
        .bind(&row.code)
        .bind(&row.name)
        .bind(&row.state_code)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        sqlx::query(
            "INSERT INTO warehouses (id, vendor_id, name) \
             SELECT $1, $2, $3 WHERE EXISTS (SELECT 1 FROM vendors WHERE id = $2) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(row.id)
        .bind(row.vendor_id)
        .bind(&row.name)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    async fn list_warehouses(&mut self) -> Result<Vec<WarehouseRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "SELECT id, vendor_id, code, name, state_code FROM catalog_warehouses ORDER BY code ASC",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(rows.iter().map(decode_warehouse).collect())
    }

    async fn set_inventory_on_hand(
        &mut self,
        warehouse_id: Uuid,
        product_id: Uuid,
        on_hand: i64,
    ) -> Result<InventoryLevelRow, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "INSERT INTO inventory_levels (warehouse_id, product_id, on_hand, reserved) \
             VALUES ($1, $2, $3, 0) \
             ON CONFLICT (warehouse_id, product_id) DO UPDATE SET \
               on_hand = EXCLUDED.on_hand, \
               updated_at = now() \
             RETURNING warehouse_id, product_id, on_hand, reserved",
        )
        .bind(warehouse_id)
        .bind(product_id)
        .bind(on_hand)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(decode_inventory(&row))
    }

    async fn get_inventory_level(
        &mut self,
        warehouse_id: Uuid,
        product_id: Uuid,
    ) -> Result<Option<InventoryLevelRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "SELECT warehouse_id, product_id, on_hand, reserved \
             FROM inventory_levels WHERE warehouse_id = $1 AND product_id = $2",
        )
        .bind(warehouse_id)
        .bind(product_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(decode_inventory))
    }

    async fn reserve_stock(
        &mut self,
        reservation: &StockReservationRow,
    ) -> Result<ReserveOutcome, PersistError> {
        let tx = self.tx_mut()?;

        if let Some(existing) = sqlx::query(
            "SELECT id, warehouse_id, product_id, quantity, status, idempotency_key, expires_at \
             FROM stock_reservations WHERE idempotency_key = $1",
        )
        .bind(&reservation.idempotency_key)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?
        {
            return Ok(ReserveOutcome::Reserved(decode_reservation(&existing)));
        }

        let updated = sqlx::query(
            "UPDATE inventory_levels \
             SET reserved = reserved + $3, updated_at = now() \
             WHERE warehouse_id = $1 AND product_id = $2 AND (on_hand - reserved) >= $3",
        )
        .bind(reservation.warehouse_id)
        .bind(reservation.product_id)
        .bind(reservation.quantity)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;

        if updated.rows_affected() == 0 {
            return Ok(ReserveOutcome::InsufficientStock);
        }

        sqlx::query(
            "INSERT INTO stock_reservations (id, warehouse_id, product_id, quantity, status, idempotency_key, expires_at) \
             VALUES ($1, $2, $3, $4, 'active', $5, $6)",
        )
        .bind(reservation.id)
        .bind(reservation.warehouse_id)
        .bind(reservation.product_id)
        .bind(reservation.quantity)
        .bind(&reservation.idempotency_key)
        .bind(reservation.expires_at)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;

        let mut created = reservation.clone();
        created.status = "active".to_string();
        Ok(ReserveOutcome::Reserved(created))
    }

    async fn release_reservation(
        &mut self,
        reservation_id: Uuid,
    ) -> Result<Option<StockReservationRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "UPDATE stock_reservations SET status = 'released' \
             WHERE id = $1 AND status = 'active' \
             RETURNING id, warehouse_id, product_id, quantity, status, idempotency_key, expires_at",
        )
        .bind(reservation_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;

        let Some(row) = row else {
            return Ok(None);
        };
        let res = decode_reservation(&row);
        sqlx::query(
            "UPDATE inventory_levels \
             SET reserved = reserved - $3, updated_at = now() \
             WHERE warehouse_id = $1 AND product_id = $2",
        )
        .bind(res.warehouse_id)
        .bind(res.product_id)
        .bind(res.quantity)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(Some(res))
    }

    async fn expire_stale_reservations(
        &mut self,
        now: OffsetDateTime,
    ) -> Result<Vec<StockReservationRow>, PersistError> {
        let tx = self.tx_mut()?;
        let rows = sqlx::query(
            "UPDATE stock_reservations SET status = 'expired' \
             WHERE id IN ( \
                 SELECT id FROM stock_reservations \
                 WHERE status = 'active' AND expires_at <= $1 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             RETURNING id, warehouse_id, product_id, quantity, status, idempotency_key, expires_at",
        )
        .bind(now)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;

        let mut expired = Vec::with_capacity(rows.len());
        for row in &rows {
            let res = decode_reservation(row);
            sqlx::query(
                "UPDATE inventory_levels \
                 SET reserved = reserved - $3, updated_at = now() \
                 WHERE warehouse_id = $1 AND product_id = $2",
            )
            .bind(res.warehouse_id)
            .bind(res.product_id)
            .bind(res.quantity)
            .execute(&mut **tx)
            .await
            .map_err(map_sqlx)?;
            expired.push(res);
        }
        Ok(expired)
    }

    async fn commit_reservation(
        &mut self,
        reservation_id: Uuid,
    ) -> Result<Option<StockReservationRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "UPDATE stock_reservations SET status = 'committed' \
             WHERE id = $1 AND status = 'active' \
             RETURNING id, warehouse_id, product_id, quantity, status, idempotency_key, expires_at",
        )
        .bind(reservation_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;

        let Some(row) = row else {
            return Ok(None);
        };
        let res = decode_reservation(&row);
        sqlx::query(
            "UPDATE inventory_levels \
             SET on_hand = on_hand - $3, reserved = reserved - $3, updated_at = now() \
             WHERE warehouse_id = $1 AND product_id = $2",
        )
        .bind(res.warehouse_id)
        .bind(res.product_id)
        .bind(res.quantity)
        .execute(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(Some(res))
    }

    async fn restock_on_hand(
        &mut self,
        warehouse_id: Uuid,
        product_id: Uuid,
        quantity: i64,
    ) -> Result<Option<InventoryLevelRow>, PersistError> {
        let tx = self.tx_mut()?;
        let row = sqlx::query(
            "UPDATE inventory_levels \
             SET on_hand = on_hand + $3, updated_at = now() \
             WHERE warehouse_id = $1 AND product_id = $2 \
             RETURNING warehouse_id, product_id, on_hand, reserved",
        )
        .bind(warehouse_id)
        .bind(product_id)
        .bind(quantity)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        Ok(row.as_ref().map(decode_inventory))
    }
}

fn decode_product(row: &sqlx::postgres::PgRow) -> ProductRow {
    ProductRow {
        id: row.get("id"),
        vendor_id: row.get("vendor_id"),
        sku: row.get("sku"),
        title: row.get("title"),
        currency: row.get("currency"),
        price_minor: row.get("price_minor"),
        active: row.get("active"),
        tax_code: row.get("tax_code"),
    }
}

fn decode_product_variant(row: &sqlx::postgres::PgRow) -> ProductVariantRow {
    ProductVariantRow {
        id: row.get("id"),
        product_id: row.get("product_id"),
        sku: row.get("sku"),
        size: row.get("size"),
        color: row.get("color"),
        price_minor: row.get("price_minor"),
        active: row.get("active"),
    }
}

fn decode_product_media(row: &sqlx::postgres::PgRow) -> ProductMediaRow {
    ProductMediaRow {
        id: row.get("id"),
        product_id: row.get("product_id"),
        content_type: row.get("content_type"),
        byte_size: row.get("byte_size"),
        checksum: row.get("checksum"),
        storage_key: row.get("storage_key"),
        idempotency_key: row.get("idempotency_key"),
        created_at: row.get("created_at"),
    }
}

fn decode_warehouse(row: &sqlx::postgres::PgRow) -> WarehouseRow {
    WarehouseRow {
        id: row.get("id"),
        vendor_id: row.get("vendor_id"),
        code: row.get("code"),
        name: row.get("name"),
        state_code: row.get("state_code"),
    }
}

fn decode_inventory(row: &sqlx::postgres::PgRow) -> InventoryLevelRow {
    InventoryLevelRow {
        warehouse_id: row.get("warehouse_id"),
        product_id: row.get("product_id"),
        on_hand: row.get("on_hand"),
        reserved: row.get("reserved"),
    }
}

fn decode_reservation(row: &sqlx::postgres::PgRow) -> StockReservationRow {
    StockReservationRow {
        id: row.get("id"),
        warehouse_id: row.get("warehouse_id"),
        product_id: row.get("product_id"),
        quantity: row.get("quantity"),
        status: row.get("status"),
        idempotency_key: row.get("idempotency_key"),
        expires_at: row.get("expires_at"),
    }
}

fn escape_ilike_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}
