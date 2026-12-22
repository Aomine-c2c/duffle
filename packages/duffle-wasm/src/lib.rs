//! Duffle WASM compute kernel.
//!
//! Raw C ABI (no wasm-bindgen) so it can be instantiated with plain
//! `WebAssembly.instantiate` from the Next.js frontend:
//!
//!   memory                – exported linear memory
//!   duffle_alloc(len)     – allocate `len` bytes, returns pointer
//!   duffle_dealloc(ptr,len)– free a buffer
//!   duffle_last_len()     – byte length of the last result string
//!   summarize_inventory(ptr,len) – JSON in, JSON out (ptr + duffle_last_len)
//!
//! Also usable natively for tests.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicUsize, Ordering};

static LAST_LEN: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Deserialize)]
struct InvRow {
    #[serde(default)]
    quantity: i64,
    #[serde(default, rename = "minStock")]
    min_stock_camel: Option<i64>,
    #[serde(default, rename = "min_stock")]
    min_stock_snake: Option<i64>,
    #[serde(default)]
    category: Option<String>,
}

impl InvRow {
    fn min_stock(&self) -> i64 {
        self.min_stock_camel.or(self.min_stock_snake).unwrap_or(0)
    }
}

#[derive(Debug, Serialize)]
struct InventorySummary {
    total_units: i64,
    item_types: usize,
    low_stock: usize,
    by_category: BTreeMap<String, i64>,
}

/// Pure compute: summarize inventory rows. JSON array in, JSON object out.
pub fn summarize_inventory_json(input: &str) -> String {
    let rows: Vec<InvRow> = serde_json::from_str(input).unwrap_or_default();
    let mut summary = InventorySummary {
        total_units: 0,
        item_types: rows.len(),
        low_stock: 0,
        by_category: BTreeMap::new(),
    };
    for r in &rows {
        summary.total_units += r.quantity;
        if r.quantity <= r.min_stock() {
            summary.low_stock += 1;
        }
        let cat = r
            .category
            .clone()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "General".into());
        *summary.by_category.entry(cat).or_insert(0) += r.quantity;
    }
    serde_json::to_string(&summary).unwrap_or_else(|_| "{}".into())
}

// ─── Raw C ABI ────────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn duffle_alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return std::ptr::null_mut();
    }
    let mut v = Vec::<u8>::with_capacity(len);
    unsafe {
        v.set_len(len);
        let ptr = v.as_mut_ptr();
        std::mem::forget(v);
        ptr
    }
}

#[no_mangle]
pub unsafe extern "C" fn duffle_dealloc(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        drop(Vec::from_raw_parts(ptr, len, len));
    }
}

#[no_mangle]
pub extern "C" fn duffle_last_len() -> usize {
    LAST_LEN.load(Ordering::SeqCst)
}

/// Copies `input` JSON through the exported function boundary.
/// Returns a pointer to a NUL-free UTF-8 JSON string; length via duffle_last_len().
#[no_mangle]
pub unsafe extern "C" fn summarize_inventory(ptr: *const u8, len: usize) -> *mut u8 {
    let input = std::slice::from_raw_parts(ptr, len);
    let text = std::str::from_utf8(input).unwrap_or("[]");
    let out = summarize_inventory_json(text);
    let bytes = out.into_bytes();
    LAST_LEN.store(bytes.len(), Ordering::SeqCst);
    let out_len = bytes.len();
    let dst = duffle_alloc(out_len);
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, out_len);
    dst
}

/// Test/native helper: takes a C string, returns malloc'd JSON (caller frees via duffle_dealloc).
#[no_mangle]
pub extern "C" fn summarize_inventory_cstr(input: *const c_char) -> *mut u8 {
    let s = unsafe { CStr::from_ptr(input) }.to_string_lossy();
    let out = summarize_inventory_json(&s).into_bytes();
    LAST_LEN.store(out.len(), Ordering::SeqCst);
    let len = out.len();
    let dst = duffle_alloc(len);
    unsafe {
        std::ptr::copy_nonoverlapping(out.as_ptr(), dst, len);
    }
    dst
}

/// serde_json::Value kept for future kernels.
#[allow(dead_code)]
fn _value(v: Value) -> Value {
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_rows() {
        let input = r#"[
            {"quantity": 10, "minStock": 5, "category": "Cable"},
            {"quantity": 2, "min_stock": 5, "category": "Cable"},
            {"quantity": 7, "category": ""}
        ]"#;
        let out: Value = serde_json::from_str(&summarize_inventory_json(input)).unwrap();
        assert_eq!(out["total_units"], 19);
        assert_eq!(out["item_types"], 3);
        assert_eq!(out["low_stock"], 1);
        assert_eq!(out["by_category"]["Cable"], 12);
        assert_eq!(out["by_category"]["General"], 7);
    }

    #[test]
    fn handles_empty_and_garbage() {
        assert!(summarize_inventory_json("[]").starts_with('{'));
        let out: Value = serde_json::from_str(&summarize_inventory_json("not json")).unwrap();
        assert_eq!(out["total_units"], 0);
    }
}
