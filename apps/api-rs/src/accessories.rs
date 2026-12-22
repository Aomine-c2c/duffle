//! Port of routers/accessories_software.py — accessories (dispatch/restock)
//! and software licenses + KPIs.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::auth::Claims;
use crate::db::{alias_fk_keys, err, log_operation, now_dt, pick, row_to_json};
use crate::state::AppState;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/accessories",
            axum::routing::get(list_accessories).post(create_accessory),
        )
        .route(
            "/accessories/{id}",
            axum::routing::get(get_accessory)
                .patch(update_accessory)
                .delete(delete_accessory),
        )
        .route("/accessories/{id}/dispatch", axum::routing::post(dispatch))
        .route("/accessories/{id}/restock", axum::routing::post(restock))
        .route("/software/kpis", axum::routing::get(software_kpis))
        .route(
            "/software",
            axum::routing::get(list_software).post(create_software),
        )
        .route(
            "/software/{id}",
            axum::routing::get(get_software)
                .patch(update_software)
                .delete(delete_software),
        )
}

// ─── Accessories ──────────────────────────────────────────────────────────────

fn normalize_accessory(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    for k in ["name", "sku", "category", "location", "notes"] {
        if let Some(v) = pick(p, &[k]) {
            if !v.is_null() {
                data.insert(k.to_string(), v.clone());
            }
        }
    }
    if let Some(v) = pick(p, &["stock"]) {
        if let Some(n) = v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())) {
            data.insert("stock".into(), Value::from(n));
        }
    }
    if let Some(v) = pick(p, &["reorder_level", "reorderLevel"]) {
        if let Some(n) = v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())) {
            data.insert("reorder_level".into(), Value::from(n));
        }
    }
    Value::Object(data)
}

async fn accessory_json(pool: &sqlx::SqlitePool, id: i64) -> Option<Value> {
    let row = sqlx::query("SELECT * FROM core_accessory WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    Some(v)
}

async fn list_accessories(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_accessory WHERE is_active = 1 ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(row_to_json).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn get_accessory(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match accessory_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn insert_accessory(pool: &sqlx::SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_accessory (name, sku, category, stock, reorder_level, location, notes, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(data.get("name").and_then(Value::as_str).unwrap_or(""))
    .bind(data.get("sku").and_then(Value::as_str).unwrap_or(""))
    .bind(data.get("category").and_then(Value::as_str).unwrap_or("GENERAL"))
    .bind(data.get("stock").and_then(Value::as_i64).unwrap_or(0))
    .bind(data.get("reorder_level").and_then(Value::as_i64).unwrap_or(5))
    .bind(data.get("location").and_then(Value::as_str))
    .bind(data.get("notes").and_then(Value::as_str))
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create_accessory(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_accessory(&payload);
    match insert_accessory(&state.pool, &data).await {
        Ok(id) => {
            log_operation(
                &state.pool,
                "CREATE",
                "Accessory",
                &id.to_string(),
                json!({"name": data.get("name"), "sku": data.get("sku"), "stock": data.get("stock")}),
            )
            .await;
            get_accessory(State(state), _c, Path(id)).await
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_accessory(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_accessory WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_accessory(&payload);
    let now = now_dt();
    let _ = sqlx::query(
        "UPDATE core_accessory SET
            name = COALESCE(?, name), sku = COALESCE(?, sku),
            category = COALESCE(?, category), stock = COALESCE(?, stock),
            reorder_level = COALESCE(?, reorder_level),
            location = COALESCE(?, location), notes = COALESCE(?, notes),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(data.get("name").and_then(Value::as_str))
    .bind(data.get("sku").and_then(Value::as_str))
    .bind(data.get("category").and_then(Value::as_str))
    .bind(data.get("stock").and_then(Value::as_i64))
    .bind(data.get("reorder_level").and_then(Value::as_i64))
    .bind(data.get("location").and_then(Value::as_str))
    .bind(data.get("notes").and_then(Value::as_str))
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let stock = accessory_json(&state.pool, id).await.and_then(|v| v.get("stock").cloned());
    log_operation(
        &state.pool,
        "UPDATE",
        "Accessory",
        &id.to_string(),
        json!({"updated_fields": keys, "stock": stock}),
    )
    .await;
    get_accessory(State(state), _c, Path(id)).await
}

async fn delete_accessory(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_accessory WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let name = accessory_json(&state.pool, id)
        .await
        .and_then(|v| v.get("name").cloned())
        .unwrap_or(Value::Null);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_accessory SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(&state.pool, "DELETE", "Accessory", &id.to_string(), json!({"name": name})).await;
    axum::Json(json!({ "success": true })).into_response()
}

async fn dispatch(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let qty = payload.get("quantity").and_then(Value::as_i64).unwrap_or(0);
    let stock: Option<i64> = sqlx::query_scalar("SELECT stock FROM core_accessory WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(stock) = stock else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    if qty > stock {
        return err(
            StatusCode::BAD_REQUEST,
            &format!("Insufficient stock. Available: {stock}"),
        );
    }
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_accessory SET stock = stock - ?, updated_at = ? WHERE id = ?")
        .bind(qty)
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(
        &state.pool,
        "DISPATCH",
        "Accessory",
        &id.to_string(),
        json!({"quantity": qty, "notes": payload.get("notes")}),
    )
    .await;
    get_accessory(State(state), _c, Path(id)).await
}

async fn restock(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let qty = payload.get("quantity").and_then(Value::as_i64).unwrap_or(0);
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_accessory WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_accessory SET stock = stock + ?, updated_at = ? WHERE id = ?")
        .bind(qty)
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(
        &state.pool,
        "RESTOCK",
        "Accessory",
        &id.to_string(),
        json!({"quantity": qty}),
    )
    .await;
    get_accessory(State(state), _c, Path(id)).await
}

// ─── Software Licenses ─────────────────────────────────────────────────────────

fn normalize_software(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    for k in ["name", "version", "vendor", "status"] {
        if let Some(v) = pick(p, &[k]) {
            if !v.is_null() {
                data.insert(k.to_string(), v.clone());
            }
        }
    }
    for (keys, col) in [
        (&["total_seats", "totalSeats"][..], "total_seats"),
        (&["assigned_seats", "assignedSeats"][..], "assigned_seats"),
    ] {
        if let Some(v) = pick(p, keys) {
            if let Some(n) = v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())) {
                data.insert(col.to_string(), Value::from(n));
            }
        }
    }
    if let Some(v) = pick(p, &["expiry_date", "expiryDate"]) {
        if !v.is_null() {
            data.insert("expiry_date".into(), if v.as_str() == Some("") { Value::Null } else { v.clone() });
        }
    }
    if let Some(v) = pick(p, &["license_key", "licenseKey"]) {
        if !v.is_null() {
            data.insert("license_key".into(), v.clone());
        }
    }
    Value::Object(data)
}

async fn software_json(pool: &sqlx::SqlitePool, id: i64) -> Option<Value> {
    let row = sqlx::query("SELECT * FROM core_softwarelicense WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    Some(v)
}

async fn software_kpis(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query(
        "SELECT total_seats, assigned_seats, status FROM core_softwarelicense WHERE is_active = 1",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let mut total_seats = 0i64;
    let mut assigned = 0i64;
    let mut expiring = 0i64;
    let mut expired = 0i64;
    for r in &rows {
        total_seats += r.try_get::<i64, _>("total_seats").unwrap_or(0);
        assigned += r.try_get::<i64, _>("assigned_seats").unwrap_or(0);
        let st: String = r.try_get("status").unwrap_or_default();
        if st == "EXPIRING" {
            expiring += 1;
        } else if st == "EXPIRED" {
            expired += 1;
        }
    }
    let pct = if total_seats > 0 {
        ((assigned as f64 / total_seats as f64) * 100.0 * 10.0).round() / 10.0
    } else {
        0.0
    };
    axum::Json(json!({
        "totalLicenses": rows.len(),
        "totalSeats": total_seats,
        "assignedSeats": assigned,
        "availableSeats": total_seats - assigned,
        "expiringSoon": expiring,
        "expired": expired,
        "utilizationPct": pct,
    }))
    .into_response()
}

async fn list_software(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_softwarelicense WHERE is_active = 1 ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(row_to_json).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn get_software(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match software_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn insert_software(pool: &sqlx::SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_softwarelicense (name, version, vendor, total_seats, assigned_seats, expiry_date, license_key, status, notes, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, 1, ?, ?)",
    )
    .bind(data.get("name").and_then(Value::as_str).unwrap_or(""))
    .bind(data.get("version").and_then(Value::as_str))
    .bind(data.get("vendor").and_then(Value::as_str))
    .bind(data.get("total_seats").and_then(Value::as_i64).unwrap_or(1))
    .bind(data.get("assigned_seats").and_then(Value::as_i64).unwrap_or(0))
    .bind(data.get("expiry_date").and_then(Value::as_str))
    .bind(data.get("license_key").and_then(Value::as_str))
    .bind(data.get("status").and_then(Value::as_str).unwrap_or("ACTIVE"))
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create_software(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_software(&payload);
    match insert_software(&state.pool, &data).await {
        Ok(id) => {
            log_operation(
                &state.pool,
                "CREATE",
                "SoftwareLicense",
                &id.to_string(),
                json!({"name": data.get("name"), "vendor": data.get("vendor"), "total_seats": data.get("total_seats")}),
            )
            .await;
            get_software(State(state), _c, Path(id)).await
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_software(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_softwarelicense WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_software(&payload);
    let now = now_dt();
    let _ = sqlx::query(
        "UPDATE core_softwarelicense SET
            name = COALESCE(?, name), version = COALESCE(?, version),
            vendor = COALESCE(?, vendor), total_seats = COALESCE(?, total_seats),
            assigned_seats = COALESCE(?, assigned_seats),
            expiry_date = COALESCE(?, expiry_date), license_key = COALESCE(?, license_key),
            status = COALESCE(?, status), updated_at = ?
         WHERE id = ?",
    )
    .bind(data.get("name").and_then(Value::as_str))
    .bind(data.get("version").and_then(Value::as_str))
    .bind(data.get("vendor").and_then(Value::as_str))
    .bind(data.get("total_seats").and_then(Value::as_i64))
    .bind(data.get("assigned_seats").and_then(Value::as_i64))
    .bind(data.get("expiry_date").and_then(Value::as_str))
    .bind(data.get("license_key").and_then(Value::as_str))
    .bind(data.get("status").and_then(Value::as_str))
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    log_operation(
        &state.pool,
        "UPDATE",
        "SoftwareLicense",
        &id.to_string(),
        json!({"updated_fields": keys, "name": software_json(&state.pool, id).await.and_then(|v| v.get("name").cloned())}),
    )
    .await;
    get_software(State(state), _c, Path(id)).await
}

async fn delete_software(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_softwarelicense WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let name = software_json(&state.pool, id)
        .await
        .and_then(|v| v.get("name").cloned())
        .unwrap_or(Value::Null);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_softwarelicense SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(&state.pool, "DELETE", "SoftwareLicense", &id.to_string(), json!({"name": name})).await;
    axum::Json(json!({ "success": true })).into_response()
}
