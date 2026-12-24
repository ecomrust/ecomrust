//! Zero-capability India GST tax plugin for ecomrust (ABI v2).
//!
//! Exports `alloc`, `ecomrust_validate_config`, and `ecomrust_calculate_tax`.
//! Has zero host imports and ships no built-in tax rates; all HSN rates and
//! union-territory state codes come from operator configuration.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Provider identifier returned in tax outcomes.
pub const PROVIDER_ID: &str = "ecomrust.tax.india-gst";

/// Operator configuration for the India GST plugin.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GstConfig {
    /// Map of numeric HSN/SAC code to total GST rate in basis points (`0..=10_000`).
    pub hsn_rates: BTreeMap<String, i32>,
    /// Two-digit state codes of Union Territories without legislature (CGST + UTGST).
    #[serde(default)]
    pub union_territories_without_legislature: Vec<String>,
}

/// Request payload passed to `ecomrust_calculate_tax`.
#[derive(Debug, Clone, Deserialize)]
pub struct CalculateTaxRequest {
    /// Operator configuration stored for this plugin.
    pub config: Option<Value>,
    /// Two-digit destination state code.
    pub ship_to_state_code: Option<String>,
    /// Lines to tax (post-discount taxable values).
    pub lines: Vec<TaxInputLine>,
}

/// One line in `CalculateTaxRequest`.
#[derive(Debug, Clone, Deserialize)]
pub struct TaxInputLine {
    /// Zero-based line index.
    pub line_index: usize,
    /// Taxable value in minor units (line subtotal minus allocated discount).
    pub taxable_minor: i64,
    /// Product HSN/SAC code.
    pub hsn_code: Option<String>,
    /// Warehouse origin two-digit state code.
    pub origin_state_code: Option<String>,
}

/// Per-line tax output returned to the kernel.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TaxOutputLine {
    /// Total tax on this line in minor units.
    pub tax_minor: i64,
    /// Central GST in minor units.
    pub cgst_minor: i64,
    /// State GST in minor units.
    pub sgst_minor: i64,
    /// Union Territory GST in minor units.
    pub utgst_minor: i64,
    /// Integrated GST in minor units.
    pub igst_minor: i64,
    /// HSN/SAC code used for this line.
    pub hsn_code: String,
    /// Total GST rate in basis points.
    pub tax_rate_bps: i32,
}

/// Round `num / den` half-up for non-negative integers in `i128`.
pub fn round_half_up(num: i128, den: i128) -> i64 {
    if num <= 0 || den <= 0 {
        return 0;
    }
    let rounded = (num + den / 2) / den;
    i64::try_from(rounded).unwrap_or(i64::MAX)
}

fn is_two_digit_state_code(s: &str) -> bool {
    s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_numeric_hsn(s: &str) -> bool {
    !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Validate an operator configuration JSON document.
/// Accepts either `{ "config": { ... } }` (kernel envelope) or a bare `GstConfig`.
pub fn validate_config_json(input: &[u8]) -> Value {
    let raw: Value = match serde_json::from_slice(input) {
        Ok(v) => v,
        Err(err) => {
            return json!({
                "ok": false,
                "error": format!("invalid gst config: {err}"),
            });
        }
    };
    let inner = raw.get("config").cloned().unwrap_or(raw);
    let parsed: GstConfig = match serde_json::from_value(inner) {
        Ok(cfg) => cfg,
        Err(err) => {
            return json!({
                "ok": false,
                "error": format!("invalid gst config: {err}"),
            });
        }
    };

    for (hsn, &rate_bps) in &parsed.hsn_rates {
        if !is_numeric_hsn(hsn) {
            return json!({
                "ok": false,
                "error": format!("invalid HSN code '{hsn}': must be 1..12 ASCII digits"),
            });
        }
        if !(0..=10_000).contains(&rate_bps) {
            return json!({
                "ok": false,
                "error": format!("HSN '{hsn}' rate_bps {rate_bps} outside 0..=10000"),
            });
        }
    }

    for ut in &parsed.union_territories_without_legislature {
        if !is_two_digit_state_code(ut) {
            return json!({
                "ok": false,
                "error": format!("invalid UT state code '{ut}': must be two ASCII digits"),
            });
        }
    }

    json!({ "ok": true })
}

/// Calculate India GST for an order's lines.
pub fn calculate_tax_json(input: &[u8]) -> Value {
    let req: CalculateTaxRequest = match serde_json::from_slice(input) {
        Ok(r) => r,
        Err(err) => {
            return json!({
                "ok": false,
                "code": "invalid_request",
                "message": format!("invalid tax request: {err}"),
            });
        }
    };

    let Some(cfg_val) = req.config else {
        return json!({
            "ok": false,
            "code": "missing_config",
            "message": "India GST plugin has no configuration stored",
        });
    };
    let config: GstConfig = match serde_json::from_value(cfg_val) {
        Ok(c) => c,
        Err(err) => {
            return json!({
                "ok": false,
                "code": "invalid_config",
                "message": format!("invalid GST config: {err}"),
            });
        }
    };

    let Some(ship_to) = req.ship_to_state_code.as_deref().map(str::trim) else {
        return json!({
            "ok": false,
            "code": "missing_ship_to_state",
            "message": "ship_to_state_code is required for India GST",
        });
    };
    if !is_two_digit_state_code(ship_to) {
        return json!({
            "ok": false,
            "code": "invalid_ship_to_state",
            "message": format!("invalid ship_to_state_code '{ship_to}'"),
        });
    }

    let mut out_lines = Vec::with_capacity(req.lines.len());
    let mut sum_cgst = 0i64;
    let mut sum_sgst = 0i64;
    let mut sum_utgst = 0i64;
    let mut sum_igst = 0i64;

    for line in &req.lines {
        let Some(origin) = line.origin_state_code.as_deref().map(str::trim) else {
            return json!({
                "ok": false,
                "code": "missing_origin_state",
                "message": format!("line {} warehouse is missing state_code", line.line_index),
            });
        };
        if !is_two_digit_state_code(origin) {
            return json!({
                "ok": false,
                "code": "invalid_origin_state",
                "message": format!("line {} has invalid origin state_code '{origin}'", line.line_index),
            });
        }

        let Some(hsn) = line
            .hsn_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return json!({
                "ok": false,
                "code": "missing_hsn",
                "message": format!("line {} product is missing tax_code (HSN)", line.line_index),
            });
        };
        let Some(&rate_bps) = config.hsn_rates.get(hsn) else {
            return json!({
                "ok": false,
                "code": "unknown_hsn",
                "message": format!("line {} HSN '{hsn}' is not configured in hsn_rates", line.line_index),
            });
        };
        if !(0..=10_000).contains(&rate_bps) {
            return json!({
                "ok": false,
                "code": "invalid_rate_bps",
                "message": format!("line {} HSN '{hsn}' rate_bps {rate_bps} outside 0..=10000", line.line_index),
            });
        }
        if line.taxable_minor < 0 {
            return json!({
                "ok": false,
                "code": "invalid_taxable_amount",
                "message": format!("line {} taxable_minor cannot be negative", line.line_index),
            });
        }

        let taxable = i128::from(line.taxable_minor);
        let rate = i128::from(rate_bps);

        let (cgst, sgst, utgst, igst) = if origin == ship_to {
            let half = round_half_up(taxable * rate, 20_000);
            let is_ut = config
                .union_territories_without_legislature
                .iter()
                .any(|ut| ut == origin);
            if is_ut {
                (half, 0, half, 0)
            } else {
                (half, half, 0, 0)
            }
        } else {
            let igst = round_half_up(taxable * rate, 10_000);
            (0, 0, 0, igst)
        };

        let line_tax = cgst
            .saturating_add(sgst)
            .saturating_add(utgst)
            .saturating_add(igst);
        sum_cgst = sum_cgst.saturating_add(cgst);
        sum_sgst = sum_sgst.saturating_add(sgst);
        sum_utgst = sum_utgst.saturating_add(utgst);
        sum_igst = sum_igst.saturating_add(igst);

        out_lines.push(TaxOutputLine {
            tax_minor: line_tax,
            cgst_minor: cgst,
            sgst_minor: sgst,
            utgst_minor: utgst,
            igst_minor: igst,
            hsn_code: hsn.to_owned(),
            tax_rate_bps: rate_bps,
        });
    }

    let mut tax_lines = Vec::new();
    if sum_cgst > 0 {
        tax_lines.push(json!({ "code": "CGST", "label": "Central GST", "amount_minor": sum_cgst }));
    }
    if sum_sgst > 0 {
        tax_lines.push(json!({ "code": "SGST", "label": "State GST", "amount_minor": sum_sgst }));
    }
    if sum_utgst > 0 {
        tax_lines.push(
            json!({ "code": "UTGST", "label": "Union Territory GST", "amount_minor": sum_utgst }),
        );
    }
    if sum_igst > 0 {
        tax_lines
            .push(json!({ "code": "IGST", "label": "Integrated GST", "amount_minor": sum_igst }));
    }

    let total_tax = sum_cgst
        .saturating_add(sum_sgst)
        .saturating_add(sum_utgst)
        .saturating_add(sum_igst);

    json!({
        "ok": true,
        "provider": PROVIDER_ID,
        "tax_minor": total_tax,
        "tax_lines": tax_lines,
        "lines": out_lines,
    })
}

// --- Wasm ABI v2 exports ---

/// Allocate `len` bytes in linear memory for the host to write JSON input.
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: i32) -> i32 {
    if len <= 0 {
        return 0;
    }
    let mut buf = Vec::<u8>::with_capacity(len as usize);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr as usize as i32
}

fn pack_output(value: &Value) -> i64 {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let len = bytes.len() as u64;
    let ptr = bytes.as_ptr() as usize as u64;
    std::mem::forget(bytes);
    ((ptr << 32) | (len & 0xffff_ffff)) as i64
}

fn read_input(ptr: i32, len: i32) -> &'static [u8] {
    if ptr <= 0 || len <= 0 {
        return &[];
    }
    // SAFETY: The host allocated `ptr..ptr+len` via `alloc` and wrote valid bytes before calling.
    unsafe { std::slice::from_raw_parts(ptr as usize as *const u8, len as usize) }
}

/// ABI v2 config validator export.
#[unsafe(no_mangle)]
pub extern "C" fn ecomrust_validate_config(ptr: i32, len: i32) -> i64 {
    let input = read_input(ptr, len);
    let out = validate_config_json(input);
    pack_output(&out)
}

/// ABI v2 tax calculation export.
#[unsafe(no_mangle)]
pub extern "C" fn ecomrust_calculate_tax(ptr: i32, len: i32) -> i64 {
    let input = read_input(ptr, len);
    let out = calculate_tax_json(input);
    pack_output(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Value {
        json!({
            "hsn_rates": {
                "6109": 1200,
                "6403": 1800
            },
            "union_territories_without_legislature": ["04", "31"]
        })
    }

    #[test]
    fn validates_config_strictly() {
        let ok = validate_config_json(&serde_json::to_vec(&sample_config()).unwrap());
        assert_eq!(ok["ok"], true);

        let bad_hsn = validate_config_json(br#"{"hsn_rates":{"ABC":1200}}"#);
        assert_eq!(bad_hsn["ok"], false);

        let bad_rate = validate_config_json(br#"{"hsn_rates":{"6109":15000}}"#);
        assert_eq!(bad_rate["ok"], false);

        let bad_ut = validate_config_json(
            br#"{"hsn_rates":{"6109":1200},"union_territories_without_legislature":["MH"]}"#,
        );
        assert_eq!(bad_ut["ok"], false);

        let unknown_field =
            validate_config_json(br#"{"hsn_rates":{"6109":1200},"union_territories":["04"]}"#);
        assert_eq!(unknown_field["ok"], false);
    }

    #[test]
    fn intra_state_splits_cgst_and_sgst_equally() {
        let req = json!({
            "config": sample_config(),
            "ship_to_state_code": "27",
            "lines": [
                { "line_index": 0, "taxable_minor": 1000, "hsn_code": "6109", "origin_state_code": "27" }
            ]
        });
        let out = calculate_tax_json(&serde_json::to_vec(&req).unwrap());
        assert_eq!(out["ok"], true);
        assert_eq!(out["tax_minor"], 120);
        assert_eq!(out["lines"][0]["cgst_minor"], 60);
        assert_eq!(out["lines"][0]["sgst_minor"], 60);
        assert_eq!(out["lines"][0]["utgst_minor"], 0);
        assert_eq!(out["lines"][0]["igst_minor"], 0);
    }

    #[test]
    fn union_territory_uses_utgst_instead_of_sgst() {
        let req = json!({
            "config": sample_config(),
            "ship_to_state_code": "04",
            "lines": [
                { "line_index": 0, "taxable_minor": 1000, "hsn_code": "6403", "origin_state_code": "04" }
            ]
        });
        let out = calculate_tax_json(&serde_json::to_vec(&req).unwrap());
        assert_eq!(out["ok"], true);
        assert_eq!(out["tax_minor"], 180);
        assert_eq!(out["lines"][0]["cgst_minor"], 90);
        assert_eq!(out["lines"][0]["sgst_minor"], 0);
        assert_eq!(out["lines"][0]["utgst_minor"], 90);
        assert_eq!(out["lines"][0]["igst_minor"], 0);
    }

    #[test]
    fn inter_state_charges_igst_with_half_up_rounding() {
        // 105 * 1800 / 10000 = 18.9 -> 19
        let req = json!({
            "config": sample_config(),
            "ship_to_state_code": "29",
            "lines": [
                { "line_index": 0, "taxable_minor": 105, "hsn_code": "6403", "origin_state_code": "27" }
            ]
        });
        let out = calculate_tax_json(&serde_json::to_vec(&req).unwrap());
        assert_eq!(out["ok"], true);
        assert_eq!(out["tax_minor"], 19);
        assert_eq!(out["lines"][0]["igst_minor"], 19);
        assert_eq!(out["lines"][0]["cgst_minor"], 0);
    }

    #[test]
    fn fails_closed_on_missing_hsn_or_state() {
        let missing_hsn = json!({
            "config": sample_config(),
            "ship_to_state_code": "27",
            "lines": [
                { "line_index": 0, "taxable_minor": 1000, "hsn_code": null, "origin_state_code": "27" }
            ]
        });
        let out = calculate_tax_json(&serde_json::to_vec(&missing_hsn).unwrap());
        assert_eq!(out["ok"], false);
        assert_eq!(out["code"], "missing_hsn");

        let missing_state = json!({
            "config": sample_config(),
            "ship_to_state_code": null,
            "lines": [
                { "line_index": 0, "taxable_minor": 1000, "hsn_code": "6109", "origin_state_code": "27" }
            ]
        });
        let out = calculate_tax_json(&serde_json::to_vec(&missing_state).unwrap());
        assert_eq!(out["ok"], false);
        assert_eq!(out["code"], "missing_ship_to_state");
    }
}
