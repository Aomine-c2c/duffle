//! Shared DB helpers: row -> JSON conversion matching Django/ninja output shapes,
//! plus the safe_fk_id / log_operation utilities mirrored from routers/utils.py.

use serde_json::{Map, Value};
use sqlx::sqlite::SqliteRow;
use sqlx::{Column, Decode, Row, TypeInfo, ValueRef};

/// Columns Django stores as bool (INTEGER 0/1) — serialized as JSON booleans.
const BOOL_COLS: &[&str] = &[
    "is_active",
    "is_anonymous",
    "is_staged",
    "is_rogue",
    "quarantined",
    "monitoring_enabled",
    "is_internal",
    "can_read",
    "can_write",
    "can_delete",
    "can_approve",
    "is_revoked",
    "is_superuser",
    "is_staff",
];

/// TEXT columns that hold JSON (Django JSONField) — parsed back to JSON values.
const JSON_COLS: &[&str] = &["specs", "details", "open_ports", "tags"];

/// Django "YYYY-MM-DD HH:MM:SS.ffffff" -> ISO "YYYY-MM-DDTHH:MM:SS.ffffff+00:00".
fn looks_like_dt(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
}

fn django_dt_to_iso(s: &str) -> String {
    if !looks_like_dt(s) {
        return s.to_string();
    }
    let mut out = s.replacen(' ', "T", 1);
    // naive datetime -> assume UTC like Django USE_TZ serialization
    let has_tz = out.ends_with('Z') || out.contains('+') || out.rfind('-').map(|i| i > 10).unwrap_or(false);
    if !has_tz {
        out.push_str("+00:00");
    }
    out
}

fn decode_text(col: &str, s: String) -> Value {
    if JSON_COLS.contains(&col) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            return v;
        }
    }
    Value::String(django_dt_to_iso(&s))
}

fn decode_any(col: &str, raw: sqlx::sqlite::SqliteValueRef<'_>) -> Value {
    if raw.is_null() {
        return Value::Null;
    }
    match raw.type_info().name() {
        "INTEGER" => match <i64 as Decode<'_, sqlx::Sqlite>>::decode(raw) {
            Ok(v) => {
                if BOOL_COLS.contains(&col) {
                    Value::Bool(v != 0)
                } else {
                    Value::from(v)
                }
            }
            Err(_) => Value::Null,
        },
        "REAL" => <f64 as Decode<'_, sqlx::Sqlite>>::decode(raw)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "TEXT" => <String as Decode<'_, sqlx::Sqlite>>::decode(raw)
            .map(|s| decode_text(col, s))
            .unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

/// Convert one sqlite row to a JSON object keyed by column name.
pub fn row_to_json(row: &SqliteRow) -> Value {
    let mut map = Map::new();
    for col in row.columns() {
        let name = col.name();
        let val = row
            .try_get_raw(name)
            .ok()
            .map(|raw| decode_any(name, raw))
            .unwrap_or(Value::Null);
        map.insert(name.to_string(), val);
    }
    Value::Object(map)
}

/// Alias Django FK column names (`x_id`) to model field names (`x`) so responses
/// match ModelSchema output (`"location": 3` alongside `"location_id": 3`).
pub fn alias_fk_keys(v: &mut Value) {
    let Value::Object(map) = v else { return };
    let keys: Vec<String> = map.keys().cloned().collect();
    for k in keys {
        if let Some(base) = k.strip_suffix("_id") {
            if base.is_empty() || map.contains_key(base) {
                continue;
            }
            if let Some(val) = map.get(&k).cloned() {
                map.insert(base.to_string(), val);
            }
        }
    }
}

pub fn rows_to_json(rows: Vec<SqliteRow>) -> Vec<Value> {
    rows.iter().map(row_to_json).collect()
}

/// safe_fk_id from routers/utils.py — accepts int, string, {"id": n}, null-ish.
pub fn safe_fk_id(v: &Value) -> Option<i64> {
    match v {
        Value::Null => None,
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || t == "null" || t == "undefined" {
                return None;
            }
            t.parse::<i64>().ok().filter(|n| *n > 0)
        }
        Value::Number(n) => n.as_i64().filter(|n| *n > 0),
        Value::Object(m) => m.get("id").and_then(safe_fk_id),
        _ => None,
    }
}

/// Convenience: pick first non-null/non-empty among several payload keys
/// (snake_case and camelCase variants), returning the raw JSON value.
pub fn pick<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for k in keys {
        if let Some(v) = payload.get(*k) {
            if !v.is_null() {
                return Some(v);
            }
        }
    }
    None
}

/// log_operation — insert into core_operationlog.
pub async fn log_operation(
    pool: &sqlx::SqlitePool,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    details: Value,
) {
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string();
    let _ = sqlx::query(
        "INSERT INTO core_operationlog (action, resource_type, resource_id, details, performed_by_id, timestamp)
         VALUES (?, ?, ?, ?, NULL, ?)",
    )
    .bind(action)
    .bind(resource_type)
    .bind(resource_id)
    .bind(details.to_string())
    .bind(now)
    .execute(pool)
    .await;
}

/// Current timestamp in Django's sqlite storage format (naive UTC).
pub fn now_dt() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

pub fn err(status: axum::http::StatusCode, detail: &str) -> axum::response::Response {
    (
        status,
        axum::Json(serde_json::json!({ "detail": detail })),
    )
        .into_response()
}

use axum::response::IntoResponse;
