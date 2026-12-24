//! Single tax calculation seam for checkout, orders, drafts, promotions, and returns.
//!
//! When no `tax` plugin is installed, this module runs the built-in manual fallback
//! (`tax_minor = subtotal * tax_bps / 10_000`) with zeroed per-line snapshots so existing
//! orders and tests behave bit-for-bit identically.
//!
//! When a `tax` plugin (ABI v2) is installed, order-level discounts are allocated to lines
//! first using largest-remainder integer arithmetic, then the plugin's
//! `ecomrust_calculate_tax` export is invoked inside the Wasmtime sandbox.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use storage_contract::{
    CatalogInventoryPort, InstalledPluginRow, OrderLineRow, PersistError, PluginPort,
};

use crate::orders::compute_manual_tax_lines;

/// Export name every ABI v2 tax plugin must provide for tax computation.
pub(crate) const TAX_CALCULATE_EXPORT: &str = "ecomrust_calculate_tax";

/// One line passed into the tax seam.
#[derive(Debug, Clone)]
pub(crate) struct TaxInputLine {
    /// Line subtotal in minor currency units (`unit_price_minor * quantity`).
    pub line_subtotal_minor: i64,
    /// Product tax classification code (e.g. HSN/SAC code), if set.
    pub hsn_code: Option<String>,
    /// Origin warehouse two-digit state code, if set.
    pub origin_state_code: Option<String>,
}

/// Per-line tax snapshot produced by the tax seam and persisted on `order_lines`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LineTaxSnapshot {
    /// Allocated order discount on this line in minor units.
    pub discount_minor: i64,
    /// Total tax on this line in minor units.
    pub tax_minor: i64,
    /// Central GST component in minor units.
    pub cgst_minor: i64,
    /// State GST component in minor units.
    pub sgst_minor: i64,
    /// Union Territory GST component in minor units.
    pub utgst_minor: i64,
    /// Integrated GST component in minor units.
    pub igst_minor: i64,
    /// HSN/SAC code snapshot used for this line.
    pub hsn_code: Option<String>,
    /// Tax rate in basis points snapshot used for this line.
    pub tax_rate_bps: i32,
    /// Tax provider identifier (`None` for manual fallback).
    pub tax_provider: Option<String>,
}

/// Unified outcome returned by the tax seam.
#[derive(Debug, Clone)]
pub(crate) struct TaxOutcome {
    /// Order-level tax total in minor units.
    pub tax_minor: i64,
    /// Order-level tax breakdown lines (JSON array).
    pub tax_lines: Value,
    /// Order-level grand total (`subtotal - discount + tax + shipping`).
    pub total_minor: i64,
    /// Tax provider identifier (`None` for manual fallback).
    pub tax_provider: Option<String>,
    /// Per-line snapshots in the same order as the input lines.
    pub line_snapshots: Vec<LineTaxSnapshot>,
}

/// Errors returned by the tax seam.
#[derive(Debug)]
pub(crate) enum TaxSeamError {
    /// Plugin refused the input (e.g. missing HSN or state code). Maps to HTTP 422.
    Validation { code: String, message: String },
    /// Plugin runtime trap, bad JSON, or fuel/epoch exhaustion. Maps to HTTP 502.
    PluginFailure(String),
}

impl TaxSeamError {
    /// Convert into an HTTP response with stable error shape.
    pub(crate) fn into_response(self) -> Response {
        match self {
            Self::Validation { code, message } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": message, "code": code })),
            )
                .into_response(),
            Self::PluginFailure(message) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": message, "code": "tax_plugin_failed" })),
            )
                .into_response(),
        }
    }
}

/// Installed tax plugin along with its persisted configuration document.
#[derive(Debug, Clone)]
pub(crate) struct ActiveTaxPlugin {
    /// Installed plugin metadata and Wasm bytes.
    pub plugin: InstalledPluginRow,
    /// Optional stored JSON configuration document.
    pub config: Option<Value>,
}

/// Load `TaxInputLine` metadata (product `tax_code` and warehouse `state_code`) for stored order lines.
pub(crate) async fn load_order_tax_input_lines<T: CatalogInventoryPort>(
    tx: &mut T,
    lines: &[OrderLineRow],
) -> Result<Vec<TaxInputLine>, PersistError> {
    let warehouses = tx.list_warehouses().await?;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let product = tx.find_product(line.product_id).await?;
        let origin_state_code = warehouses
            .iter()
            .find(|w| w.id == line.warehouse_id)
            .and_then(|w| w.state_code.clone());
        out.push(TaxInputLine {
            line_subtotal_minor: line.line_subtotal_minor,
            hsn_code: product.and_then(|p| p.tax_code),
            origin_state_code,
        });
    }
    Ok(out)
}

/// Apply computed per-line tax snapshots onto mutable `OrderLineRow`s.
pub(crate) fn apply_line_snapshots(lines: &mut [OrderLineRow], snapshots: &[LineTaxSnapshot]) {
    for (line, snap) in lines.iter_mut().zip(snapshots.iter()) {
        line.discount_minor = snap.discount_minor;
        line.tax_minor = snap.tax_minor;
        line.cgst_minor = snap.cgst_minor;
        line.sgst_minor = snap.sgst_minor;
        line.utgst_minor = snap.utgst_minor;
        line.igst_minor = snap.igst_minor;
        line.hsn_code = snap.hsn_code.clone();
        line.tax_rate_bps = snap.tax_rate_bps;
        line.tax_provider = snap.tax_provider.clone();
    }
}

/// Load the single installed `tax` plugin and its configuration, if any.
pub(crate) async fn find_installed_tax_plugin<T: PluginPort>(
    tx: &mut T,
) -> Result<Option<ActiveTaxPlugin>, storage_contract::PersistError> {
    let plugins = tx.list_installed_plugins().await?;
    let Some(plugin) = plugins.into_iter().find(|p| p.kind == "tax") else {
        return Ok(None);
    };
    let config = tx.get_plugin_config(&plugin.id).await?;
    Ok(Some(ActiveTaxPlugin { plugin, config }))
}

/// Allocate an order-level discount across lines in integer minor units using the
/// largest-remainder method. Ties go to the earlier line by index.
pub(crate) fn allocate_discount(line_subtotals: &[i64], discount_minor: i64) -> Vec<i64> {
    let n = line_subtotals.len();
    if n == 0 || discount_minor <= 0 {
        return vec![0; n];
    }
    let total_sub: i128 = line_subtotals.iter().map(|&s| i128::from(s.max(0))).sum();
    if total_sub <= 0 {
        return vec![0; n];
    }
    let capped_discount = i128::from(discount_minor).min(total_sub);

    let mut shares = vec![0i128; n];
    let mut remainders: Vec<(usize, i128)> = Vec::with_capacity(n);
    let mut allocated = 0i128;

    for (idx, &sub) in line_subtotals.iter().enumerate() {
        let s = i128::from(sub.max(0));
        let num = capped_discount * s;
        let floor = num / total_sub;
        let rem = num % total_sub;
        shares[idx] = floor;
        allocated += floor;
        remainders.push((idx, rem));
    }

    let mut left = capped_discount - allocated;
    remainders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (idx, _) in remainders {
        if left <= 0 {
            break;
        }
        shares[idx] += 1;
        left -= 1;
    }

    shares
        .into_iter()
        .map(|v| i64::try_from(v).unwrap_or(i64::MAX))
        .collect()
}

/// Compute order and per-line tax through the single tax seam.
///
/// Shipping is never passed to the tax plugin (deferred decision).
pub(crate) async fn compute_tax(
    subtotal_minor: i64,
    tax_bps: i64,
    discount_minor: i64,
    shipping_minor: i64,
    ship_to_state_code: Option<&str>,
    lines: &[TaxInputLine],
    tax_plugin: Option<&ActiveTaxPlugin>,
) -> Result<TaxOutcome, TaxSeamError> {
    let clamped_discount = discount_minor.max(0).min(subtotal_minor.max(0));

    let Some(active) = tax_plugin else {
        // Manual fallback: bit-for-bit identical to `adjusted_totals`.
        let (tax_minor, tax_lines) = compute_manual_tax_lines(subtotal_minor, tax_bps);
        let total_minor = subtotal_minor
            .saturating_sub(clamped_discount)
            .saturating_add(tax_minor)
            .saturating_add(shipping_minor);
        let line_snapshots = vec![LineTaxSnapshot::default(); lines.len()];
        return Ok(TaxOutcome {
            tax_minor,
            tax_lines,
            total_minor,
            tax_provider: None,
            line_snapshots,
        });
    };

    let subtotals: Vec<i64> = lines.iter().map(|l| l.line_subtotal_minor).collect();
    let discounts = allocate_discount(&subtotals, clamped_discount);

    let plugin_lines: Vec<PluginTaxInputLine> = lines
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            let disc = discounts.get(idx).copied().unwrap_or(0);
            PluginTaxInputLine {
                line_index: idx,
                taxable_minor: line.line_subtotal_minor.saturating_sub(disc).max(0),
                hsn_code: line.hsn_code.clone(),
                origin_state_code: line.origin_state_code.clone(),
            }
        })
        .collect();

    let request = PluginTaxRequest {
        config: active.config.clone(),
        ship_to_state_code: ship_to_state_code.map(str::to_owned),
        lines: plugin_lines,
    };

    let input_bytes = serde_json::to_vec(&request)
        .map_err(|err| TaxSeamError::PluginFailure(format!("failed to encode tax input: {err}")))?;

    let wasm = active.plugin.artifact_bytes.clone();
    let plugin_id = active.plugin.id.clone();
    let entrypoint = active.plugin.entrypoint.clone();
    let output_bytes = tokio::task::spawn_blocking(move || {
        plugin_host::call_json_v2(&wasm, &entrypoint, &input_bytes)
    })
    .await
    .map_err(|err| TaxSeamError::PluginFailure(format!("tax plugin task join failed: {err}")))?
    .map_err(|err| TaxSeamError::PluginFailure(format!("tax plugin execution failed: {err}")))?;

    let response: PluginTaxResponse = serde_json::from_slice(&output_bytes)
        .map_err(|err| TaxSeamError::PluginFailure(format!("invalid tax plugin output: {err}")))?;

    validate_plugin_tax_response(
        response,
        &plugin_id,
        subtotal_minor,
        clamped_discount,
        shipping_minor,
        lines,
        &discounts,
    )
}

fn validate_plugin_tax_response(
    response: PluginTaxResponse,
    plugin_id: &str,
    subtotal_minor: i64,
    clamped_discount: i64,
    shipping_minor: i64,
    lines: &[TaxInputLine],
    discounts: &[i64],
) -> Result<TaxOutcome, TaxSeamError> {
    if !response.ok {
        return Err(TaxSeamError::Validation {
            code: response
                .code
                .unwrap_or_else(|| "tax_validation_failed".to_owned()),
            message: response
                .message
                .unwrap_or_else(|| "tax plugin rejected order".to_owned()),
        });
    }

    let provider = response.provider.unwrap_or_else(|| plugin_id.to_owned());
    let out_lines = response.lines.unwrap_or_default();
    if out_lines.len() != lines.len() {
        return Err(TaxSeamError::PluginFailure(format!(
            "tax plugin returned {} line results for {} input lines",
            out_lines.len(),
            lines.len()
        )));
    }

    let mut line_snapshots = Vec::with_capacity(lines.len());
    let mut sum_tax = 0i64;
    for (idx, out_line) in out_lines.into_iter().enumerate() {
        if out_line.tax_minor < 0
            || out_line.cgst_minor < 0
            || out_line.sgst_minor < 0
            || out_line.utgst_minor < 0
            || out_line.igst_minor < 0
        {
            return Err(TaxSeamError::PluginFailure(format!(
                "tax plugin returned negative tax on line {idx}"
            )));
        }
        if !(0..=10_000).contains(&out_line.tax_rate_bps) {
            return Err(TaxSeamError::PluginFailure(format!(
                "tax plugin returned out-of-range tax_rate_bps {} on line {idx}",
                out_line.tax_rate_bps
            )));
        }
        let component_sum = out_line
            .cgst_minor
            .checked_add(out_line.sgst_minor)
            .and_then(|v| v.checked_add(out_line.utgst_minor))
            .and_then(|v| v.checked_add(out_line.igst_minor))
            .ok_or_else(|| {
                TaxSeamError::PluginFailure(format!(
                    "tax plugin component sum overflowed on line {idx}"
                ))
            })?;
        if component_sum != out_line.tax_minor {
            return Err(TaxSeamError::PluginFailure(format!(
                "tax plugin component sum {component_sum} != tax_minor {} on line {idx}",
                out_line.tax_minor
            )));
        }

        let disc = discounts.get(idx).copied().unwrap_or(0);
        let line_tax = out_line.tax_minor;
        sum_tax = sum_tax.checked_add(line_tax).ok_or_else(|| {
            TaxSeamError::PluginFailure("tax plugin total tax overflowed".to_owned())
        })?;
        line_snapshots.push(LineTaxSnapshot {
            discount_minor: disc,
            tax_minor: line_tax,
            cgst_minor: out_line.cgst_minor,
            sgst_minor: out_line.sgst_minor,
            utgst_minor: out_line.utgst_minor,
            igst_minor: out_line.igst_minor,
            hsn_code: out_line.hsn_code.or_else(|| lines[idx].hsn_code.clone()),
            tax_rate_bps: out_line.tax_rate_bps,
            tax_provider: Some(provider.clone()),
        });
    }

    let tax_minor = match response.tax_minor {
        Some(v) if v < 0 => {
            return Err(TaxSeamError::PluginFailure(
                "tax plugin returned negative order tax_minor".to_owned(),
            ));
        }
        Some(v) if v != sum_tax => {
            return Err(TaxSeamError::PluginFailure(format!(
                "tax plugin order tax_minor {v} != sum of line taxes {sum_tax}"
            )));
        }
        Some(v) => v,
        None => sum_tax,
    };

    let tax_lines = match response.tax_lines {
        Some(v) if !v.is_array() => {
            return Err(TaxSeamError::PluginFailure(
                "tax plugin returned non-array tax_lines".to_owned(),
            ));
        }
        Some(v) => v,
        None => json!([]),
    };

    let total_minor = subtotal_minor
        .checked_sub(clamped_discount)
        .and_then(|v| v.checked_add(tax_minor))
        .and_then(|v| v.checked_add(shipping_minor))
        .ok_or_else(|| TaxSeamError::PluginFailure("order total overflowed".to_owned()))?;

    Ok(TaxOutcome {
        tax_minor,
        tax_lines,
        total_minor,
        tax_provider: Some(provider),
        line_snapshots,
    })
}

/// Compute the default refund for a returned order line from its stored tax snapshot.
///
/// Never calls the tax plugin again. Manual-path lines (`tax_provider == None`) preserve
/// the existing default (`0` when `requested_refund` is omitted).
pub(crate) fn compute_return_refund_minor(
    line: &OrderLineRow,
    requested_refund: Option<i64>,
) -> i64 {
    if let Some(explicit) = requested_refund {
        return explicit;
    }
    if line.tax_provider.is_some() {
        line.line_subtotal_minor
            .saturating_sub(line.discount_minor)
            .saturating_add(line.tax_minor)
            .max(0)
    } else {
        0
    }
}

#[derive(Debug, Serialize)]
struct PluginTaxRequest {
    config: Option<Value>,
    ship_to_state_code: Option<String>,
    lines: Vec<PluginTaxInputLine>,
}

#[derive(Debug, Serialize)]
struct PluginTaxInputLine {
    line_index: usize,
    taxable_minor: i64,
    hsn_code: Option<String>,
    origin_state_code: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PluginTaxResponse {
    ok: bool,
    code: Option<String>,
    message: Option<String>,
    provider: Option<String>,
    tax_minor: Option<i64>,
    tax_lines: Option<Value>,
    lines: Option<Vec<PluginTaxOutputLine>>,
}

#[derive(Debug, Deserialize)]
struct PluginTaxOutputLine {
    #[serde(default)]
    tax_minor: i64,
    #[serde(default)]
    cgst_minor: i64,
    #[serde(default)]
    sgst_minor: i64,
    #[serde(default)]
    utgst_minor: i64,
    #[serde(default)]
    igst_minor: i64,
    hsn_code: Option<String>,
    #[serde(default)]
    tax_rate_bps: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn largest_remainder_allocates_discount_deterministically() {
        // 100 / 3 => 33, 33, 33 with remainder 1 -> earlier line gets +1.
        assert_eq!(allocate_discount(&[100, 100, 100], 100), vec![34, 33, 33]);
        // Exact proportional split.
        assert_eq!(allocate_discount(&[200, 300], 50), vec![20, 30]);
        // Discount capped at subtotal.
        assert_eq!(allocate_discount(&[50, 50], 500), vec![50, 50]);
        // Zero discount.
        assert_eq!(allocate_discount(&[100, 200], 0), vec![0, 0]);
    }

    #[test]
    fn rejects_invalid_plugin_tax_outputs() {
        let lines = vec![TaxInputLine {
            line_subtotal_minor: 1000,
            hsn_code: Some("6109".to_owned()),
            origin_state_code: Some("27".to_owned()),
        }];
        let discounts = vec![0];

        // Negative line tax -> PluginFailure.
        let neg = PluginTaxResponse {
            ok: true,
            code: None,
            message: None,
            provider: Some("p".to_owned()),
            tax_minor: Some(-10),
            tax_lines: Some(json!([])),
            lines: Some(vec![PluginTaxOutputLine {
                tax_minor: -10,
                cgst_minor: 0,
                sgst_minor: 0,
                utgst_minor: 0,
                igst_minor: -10,
                hsn_code: Some("6109".to_owned()),
                tax_rate_bps: 1200,
            }]),
        };
        assert!(matches!(
            validate_plugin_tax_response(neg, "p", 1000, 0, 0, &lines, &discounts),
            Err(TaxSeamError::PluginFailure(_))
        ));

        // Component sum != line tax -> PluginFailure.
        let mismatch = PluginTaxResponse {
            ok: true,
            code: None,
            message: None,
            provider: Some("p".to_owned()),
            tax_minor: Some(120),
            tax_lines: Some(json!([])),
            lines: Some(vec![PluginTaxOutputLine {
                tax_minor: 120,
                cgst_minor: 50,
                sgst_minor: 50,
                utgst_minor: 0,
                igst_minor: 0,
                hsn_code: Some("6109".to_owned()),
                tax_rate_bps: 1200,
            }]),
        };
        assert!(matches!(
            validate_plugin_tax_response(mismatch, "p", 1000, 0, 0, &lines, &discounts),
            Err(TaxSeamError::PluginFailure(_))
        ));

        // Order tax_minor != sum of line taxes -> PluginFailure.
        let order_mismatch = PluginTaxResponse {
            ok: true,
            code: None,
            message: None,
            provider: Some("p".to_owned()),
            tax_minor: Some(999),
            tax_lines: Some(json!([])),
            lines: Some(vec![PluginTaxOutputLine {
                tax_minor: 120,
                cgst_minor: 60,
                sgst_minor: 60,
                utgst_minor: 0,
                igst_minor: 0,
                hsn_code: Some("6109".to_owned()),
                tax_rate_bps: 1200,
            }]),
        };
        assert!(matches!(
            validate_plugin_tax_response(order_mismatch, "p", 1000, 0, 0, &lines, &discounts),
            Err(TaxSeamError::PluginFailure(_))
        ));

        // Non-array tax_lines -> PluginFailure.
        let bad_lines = PluginTaxResponse {
            ok: true,
            code: None,
            message: None,
            provider: Some("p".to_owned()),
            tax_minor: Some(120),
            tax_lines: Some(json!({ "unexpected": true })),
            lines: Some(vec![PluginTaxOutputLine {
                tax_minor: 120,
                cgst_minor: 60,
                sgst_minor: 60,
                utgst_minor: 0,
                igst_minor: 0,
                hsn_code: Some("6109".to_owned()),
                tax_rate_bps: 1200,
            }]),
        };
        assert!(matches!(
            validate_plugin_tax_response(bad_lines, "p", 1000, 0, 0, &lines, &discounts),
            Err(TaxSeamError::PluginFailure(_))
        ));
    }
}
