//! Port of routers/assets.py — asset CRUD + reassign/retire/log sub-actions.

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::auth::Claims;
use crate::db::{alias_fk_keys, err, log_operation, now_dt, pick, row_to_json, safe_fk_id};
use crate::rel::{asset_json, enrich_assets};
use crate::state::AppState;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/assets", axum::routing::get(list).post(create))
        .route(
            "/assets/{id}",
            axum::routing::get(get_one)
                .patch(update)
                .delete(remove),
        )
        .route("/assets/{id}/reassign", axum::routing::post(reassign))
        .route("/assets/{id}/retire", axum::routing::post(retire))
        .route("/assets/{id}/log", axum::routing::post(log_event))
}

const ASSET_COLS: &str = "id, name, category, status, make, model, serial_number, asset_tag,
    ip_address, mac_address, assigned_to_id, location_id, purchase_date, warranty_expiry,
    notes, specs, is_active, created_at, updated_at";

async fn asset_rows(pool: &SqlitePool, where_sql: &str) -> Vec<sqlx::sqlite::SqliteRow> {
    let sql = format!("SELECT {ASSET_COLS} FROM core_asset {where_sql} ORDER BY id");
    sqlx::query(&sql).fetch_all(pool).await.unwrap_or_default()
}

async fn list(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = asset_rows(&state.pool, "").await;
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
    }
    enrich_assets(&state.pool, &mut items).await;
    axum::Json(Value::Array(items)).into_response()
}

async fn get_one(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match asset_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(axum::http::StatusCode::NOT_FOUND, "Not found"),
    }
}

/// normalize_asset_payload — accepts snake/camel aliases.
fn normalize_asset(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    for k in ["name", "category", "status", "notes", "specs"] {
        if let Some(v) = pick(p, &[k]) {
            if !v.is_null() {
                data.insert(k.to_string(), v.clone());
            }
        }
    }
    if let Some(v) = pick(p, &["make", "manufacturer"]) {
        if !v.is_null() {
            data.insert("make".into(), v.clone());
        }
    }
    if let Some(v) = pick(p, &["model"]) {
        if !v.is_null() {
            data.insert("model".into(), v.clone());
        }
    }
    if let Some(v) = pick(p, &["serial_number", "serialNumber"]) {
        if !v.is_null() {
            data.insert("serial_number".into(), v.clone());
        }
    }
    if let Some(v) = pick(p, &["asset_tag", "assetTag", "tag"]) {
        if !v.is_null() {
            data.insert("asset_tag".into(), v.clone());
        }
    }
    if let Some(v) = pick(p, &["ip_address", "ipAddress"]) {
        if !v.is_null() {
            data.insert(
                "ip_address".into(),
                if v.as_str().map(str::is_empty).unwrap_or(false) {
                    Value::Null
                } else {
                    v.clone()
                },
            );
        }
    }
    if let Some(v) = pick(p, &["mac_address", "macAddress"]) {
        if !v.is_null() {
            data.insert(
                "mac_address".into(),
                if v.as_str().map(str::is_empty).unwrap_or(false) {
                    Value::Null
                } else {
                    v.clone()
                },
            );
        }
    }
    if let Some(v) = pick(p, &["purchase_date", "purchaseDate"]) {
        if !v.is_null() {
            data.insert(
                "purchase_date".into(),
                if v.as_str().map(str::is_empty).unwrap_or(false) {
                    Value::Null
                } else {
                    v.clone()
                },
            );
        }
    }
    if let Some(v) = pick(p, &["warranty_expiry", "warrantyExpiry"]) {
        if !v.is_null() {
            data.insert(
                "warranty_expiry".into(),
                if v.as_str().map(str::is_empty).unwrap_or(false) {
                    Value::Null
                } else {
                    v.clone()
                },
            );
        }
    }
    if let Some(v) = pick(p, &["location_id", "locationId"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("location_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("location_id".into(), Value::Null);
        }
    }
    if let Some(v) = pick(p, &["assigned_to_id", "assigneeId"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("assigned_to_id".into(), Value::from(id));
        } else if v.is_null() || v.as_str() == Some("") {
            data.insert("assigned_to_id".into(), Value::Null);
        }
    }
    Value::Object(data)
}

async fn insert_asset(pool: &SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let strv = |k: &str| get(k).as_str().map(str::to_string);
    let specs = get("specs");
    let specs_str = match &specs {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    };
    let res = sqlx::query(
        "INSERT INTO core_asset (name, category, status, make, model, serial_number, asset_tag,
            ip_address, mac_address, assigned_to_id, location_id, purchase_date, warranty_expiry,
            notes, specs, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(strv("name").unwrap_or_default())
    .bind(strv("category").unwrap_or_default())
    .bind(strv("status").unwrap_or_else(|| "ACTIVE".into()))
    .bind(strv("make"))
    .bind(strv("model"))
    .bind(strv("serial_number"))
    .bind(strv("asset_tag"))
    .bind(strv("ip_address"))
    .bind(strv("mac_address"))
    .bind(data.get("assigned_to_id").and_then(Value::as_i64))
    .bind(data.get("location_id").and_then(Value::as_i64))
    .bind(strv("purchase_date"))
    .bind(strv("warranty_expiry"))
    .bind(strv("notes"))
    .bind(specs_str)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_asset(&payload);
    match insert_asset(&state.pool, &data).await {
        Ok(id) => get_one(State(state.clone()), _c, Path(id)).await,
        Err(e) => err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_asset WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_asset(&payload);
    let now = now_dt();
    let _ = sqlx::query(
        "UPDATE core_asset SET
            name = COALESCE(?, name), category = COALESCE(?, category),
            status = COALESCE(?, status), make = COALESCE(?, make),
            model = COALESCE(?, model), serial_number = COALESCE(?, serial_number),
            asset_tag = COALESCE(?, asset_tag), ip_address = COALESCE(?, ip_address),
            mac_address = COALESCE(?, mac_address),
            assigned_to_id = CASE WHEN ? THEN ? ELSE assigned_to_id END,
            location_id = CASE WHEN ? THEN ? ELSE location_id END,
            purchase_date = COALESCE(?, purchase_date),
            warranty_expiry = COALESCE(?, warranty_expiry),
            notes = COALESCE(?, notes), specs = COALESCE(?, specs),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(data.get("name").and_then(Value::as_str))
    .bind(data.get("category").and_then(Value::as_str))
    .bind(data.get("status").and_then(Value::as_str))
    .bind(data.get("make").and_then(Value::as_str))
    .bind(data.get("model").and_then(Value::as_str))
    .bind(data.get("serial_number").and_then(Value::as_str))
    .bind(data.get("asset_tag").and_then(Value::as_str))
    .bind(data.get("ip_address").and_then(Value::as_str))
    .bind(data.get("mac_address").and_then(Value::as_str))
    .bind(data.get("assigned_to_id").is_some())
    .bind(data.get("assigned_to_id").and_then(Value::as_i64))
    .bind(data.get("location_id").is_some())
    .bind(data.get("location_id").and_then(Value::as_i64))
    .bind(data.get("purchase_date").and_then(Value::as_str))
    .bind(data.get("warranty_expiry").and_then(Value::as_str))
    .bind(data.get("notes").and_then(Value::as_str))
    .bind(match data.get("specs") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) if !other.is_null() => Some(other.to_string()),
        _ => None,
    })
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    get_one(State(state), _c, Path(id)).await
}

async fn remove(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let row = asset_json(&state.pool, id).await;
    let Some(mut asset) = row else {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    };
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_asset SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    let _ = &mut asset;
    axum::Json(json!({ "success": true })).into_response()
}

async fn reassign(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
    axum::Json(payload): axum::Json<Value>,
) -> Response {
    let Some(asset) = asset_json(&state.pool, id).await else {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    };
    let prev_name = asset
        .get("assigned_to")
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("Unassigned")
        .to_string();

    let assignee_raw = pick(&payload, &["assigneeId", "assignee_id", "assigned_to_id"]);
    let mut new_emp_id: Option<i64> = None;
    let mut new_emp_name: Option<String> = None;
    if let Some(v) = assignee_raw {
        if let Some(emp_id) = safe_fk_id(v) {
            // employee must exist
            let exists: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM core_employee WHERE id = ? AND is_active = 1",
            )
            .bind(emp_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
            if exists.is_none() {
                return err(axum::http::StatusCode::NOT_FOUND, "Not found");
            }
            new_emp_id = Some(emp_id);
            new_emp_name = sqlx::query_scalar::<_, Option<String>>(
                "SELECT name FROM core_employee WHERE id = ?",
            )
            .bind(emp_id)
            .fetch_one(&state.pool)
            .await
            .ok()
            .flatten();
        }
    }

    let status = asset.get("status").and_then(Value::as_str).unwrap_or("").to_string();
    let mut new_status: Option<String> = None;
    if new_emp_id.is_some() {
        if ["IN_STOCK", "UNASSIGNED", "STORED", "NEW", "RETIRED"].contains(&status.as_str()) {
            new_status = Some("ACTIVE".into());
        }
    } else if status == "ACTIVE" {
        new_status = Some("IN_STOCK".into());
    }

    let now = now_dt();
    let _ = sqlx::query(
        "UPDATE core_asset SET assigned_to_id = ?, status = COALESCE(?, status), updated_at = ? WHERE id = ?",
    )
    .bind(new_emp_id)
    .bind(&new_status)
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;

    let desc = payload
        .get("notes")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "Reassigned asset from {} to {}",
                prev_name,
                new_emp_name.clone().unwrap_or_else(|| "Unassigned".into())
            )
        });
    let now2 = now_dt();
    let _ = sqlx::query(
        "INSERT INTO core_assethistory (asset_id, event_type, description, performed_by_id, timestamp)
         VALUES (?, 'REASSIGN', ?, NULL, ?)",
    )
    .bind(id)
    .bind(&desc)
    .bind(&now2)
    .execute(&state.pool)
    .await;

    log_operation(
        &state.pool,
        "UPDATE",
        "Asset",
        &id.to_string(),
        json!({"event": "reassign", "assignee": assignee_raw.map(|v| v.clone())}),
    )
    .await;

    get_one(State(state), _c, Path(id)).await
}

async fn retire(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
    axum::Json(payload): axum::Json<Value>,
) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_asset WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    let notes = payload.get("notes").and_then(Value::as_str).unwrap_or("");
    let desc = format!("Retired: {reason}. {notes}").trim().to_string();
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_asset SET status = 'RETIRED', updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    let _ = sqlx::query(
        "INSERT INTO core_assethistory (asset_id, event_type, description, performed_by_id, timestamp)
         VALUES (?, 'RETIRE', ?, NULL, ?)",
    )
    .bind(id)
    .bind(&desc)
    .bind(&now_dt())
    .execute(&state.pool)
    .await;
    log_operation(
        &state.pool,
        "UPDATE",
        "Asset",
        &id.to_string(),
        json!({"event": "retire", "reason": reason}),
    )
    .await;
    get_one(State(state), _c, Path(id)).await
}

async fn log_event(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
    axum::Json(payload): axum::Json<Value>,
) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_asset WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let event_type = payload.get("event_type").and_then(Value::as_str).unwrap_or("");
    let description = payload.get("description").and_then(Value::as_str).unwrap_or("");
    let res = sqlx::query(
        "INSERT INTO core_assethistory (asset_id, event_type, description, performed_by_id, timestamp)
         VALUES (?, ?, ?, NULL, ?)",
    )
    .bind(id)
    .bind(event_type)
    .bind(description)
    .bind(now_dt())
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let row = sqlx::query("SELECT * FROM core_assethistory WHERE id = ?")
                .bind(r.last_insert_rowid())
                .fetch_one(&state.pool)
                .await;
            match row {
                Ok(row) => {
                    let mut v = row_to_json(&row);
                    alias_fk_keys(&mut v);
                    axum::Json(v).into_response()
                }
                Err(_) => err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
            }
        }
        Err(e) => err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}
