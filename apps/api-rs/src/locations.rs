//! Port of routers/locations_cameras.py — locations (incl. tree/details/rack-map)
//! and cameras CRUD.

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};

use crate::auth::Claims;
use crate::db::{alias_fk_keys, err, log_operation, now_dt, pick, row_to_json, safe_fk_id};
use crate::rel::location_json;
use crate::state::AppState;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/locations",
            axum::routing::get(list_locations).post(create_location),
        )
        .route("/locations/tree", axum::routing::get(location_tree))
        .route(
            "/locations/{id}",
            axum::routing::get(get_location)
                .patch(update_location)
                .delete(delete_location),
        )
        .route("/locations/{id}/rack-map", axum::routing::get(rack_map))
        .route("/locations/{id}/details", axum::routing::get(location_details))
        .route("/cameras", axum::routing::get(list_cameras).post(create_camera))
        .route(
            "/cameras/{id}",
            axum::routing::get(get_camera)
                .patch(update_camera)
                .delete(delete_camera),
        )
}

// ─── Locations ────────────────────────────────────────────────────────────────

fn normalize_location(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    if let Some(v) = pick(p, &["name"]) {
        if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
            data.insert("name".into(), Value::String(s.to_string()));
        }
    }
    if let Some(v) = pick(p, &["type"]) {
        if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
            data.insert("type".into(), Value::String(s.to_string()));
        }
    }
    if let Some(v) = pick(p, &[
        "parent_id",
        "parentId",
        "parent_location_id",
        "parentLocationId",
        "parent",
        "parent_location",
    ]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("parent_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("parent_id".into(), Value::Null);
        }
    }
    Value::Object(data)
}

async fn location_rows(state: &AppState) -> Vec<sqlx::sqlite::SqliteRow> {
    sqlx::query("SELECT * FROM core_location ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default()
}

async fn list_locations(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = location_rows(&state).await;
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
    }
    axum::Json(Value::Array(items)).into_response()
}

/// _build_tree — nested children; nodes whose parent is missing become roots.
fn build_tree(items: &[Value], parent_id: Option<i64>) -> Value {
    let known: std::collections::HashSet<i64> = items
        .iter()
        .filter_map(|v| v.get("id").and_then(Value::as_i64))
        .collect();
    let mut nodes = Vec::new();
    for loc in items {
        let id = loc.get("id").and_then(Value::as_i64).unwrap_or(0);
        let raw_pid = loc.get("parent_id").and_then(Value::as_i64);
        let pid = raw_pid.filter(|p| known.contains(p));
        if pid == parent_id {
            let children = build_tree(items, Some(id));
            nodes.push(json!({
                "id": id,
                "name": loc.get("name").cloned().unwrap_or(Value::Null),
                "type": loc.get("type").cloned().unwrap_or(Value::Null),
                "parentId": loc.get("parent_id").cloned().unwrap_or(Value::Null),
                "children": children,
            }));
        }
    }
    Value::Array(nodes)
}

async fn location_tree(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = location_rows(&state).await;
    let items: Vec<Value> = rows.iter().map(row_to_json).collect();
    axum::Json(build_tree(&items, None)).into_response()
}

async fn get_location(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match location_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(axum::http::StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn insert_location(pool: &sqlx::SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_location (name, type, parent_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, 1, ?, ?)",
    )
    .bind(data.get("name").and_then(Value::as_str).unwrap_or(""))
    .bind(data.get("type").and_then(Value::as_str).unwrap_or(""))
    .bind(data.get("parent_id").and_then(Value::as_i64))
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create_location(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_location(&payload);
    match insert_location(&state.pool, &data).await {
        Ok(id) => {
            log_operation(
                &state.pool,
                "CREATE",
                "Location",
                &id.to_string(),
                json!({"name": data.get("name"), "type": data.get("type")}),
            )
            .await;
            get_location(State(state), _c, Path(id)).await
        }
        Err(e) => err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_location(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_location WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_location(&payload);
    let now = now_dt();
    let _ = sqlx::query(
        "UPDATE core_location SET
            name = COALESCE(?, name),
            type = COALESCE(?, type),
            parent_id = CASE WHEN ? THEN ? ELSE parent_id END,
            updated_at = ?
         WHERE id = ?",
    )
    .bind(data.get("name").and_then(Value::as_str))
    .bind(data.get("type").and_then(Value::as_str))
    .bind(data.get("parent_id").is_some())
    .bind(data.get("parent_id").and_then(Value::as_i64))
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    log_operation(
        &state.pool,
        "UPDATE",
        "Location",
        &id.to_string(),
        json!({"updated_fields": keys, "name": location_json(&state.pool, id).await.and_then(|v| v.get("name").cloned())}),
    )
    .await;
    get_location(State(state), _c, Path(id)).await
}

async fn delete_location(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_location WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let name = location_json(&state.pool, id)
        .await
        .and_then(|v| v.get("name").cloned())
        .unwrap_or(Value::Null);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_location SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(&state.pool, "DELETE", "Location", &id.to_string(), json!({"name": name})).await;
    axum::Json(json!({ "success": true })).into_response()
}

async fn rack_map(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_location WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let rows = sqlx::query("SELECT * FROM core_rackassignment WHERE location_id = ? ORDER BY id")
        .bind(id)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn location_details(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let Some(loc) = location_json(&state.pool, id).await else {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    };
    let children = sqlx::query(
        "SELECT id, name, type FROM core_location WHERE parent_id = ? AND is_active = 1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let assets = sqlx::query(
        "SELECT id, name, category, status, asset_tag FROM core_asset
         WHERE location_id = ? AND is_active = 1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let asset_count = assets.len();
    axum::Json(json!({
        "id": loc.get("id").cloned().unwrap_or(Value::Null),
        "name": loc.get("name").cloned().unwrap_or(Value::Null),
        "type": loc.get("type").cloned().unwrap_or(Value::Null),
        "parentId": loc.get("parent_id").cloned().unwrap_or(Value::Null),
        "children": crate::db::rows_to_json(children),
        "assets": crate::db::rows_to_json(assets),
        "assetCount": asset_count,
    }))
    .into_response()
}

// ─── Cameras ──────────────────────────────────────────────────────────────────

async fn list_cameras(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_camera ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn get_camera(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let row = sqlx::query("SELECT * FROM core_camera WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    match row {
        Some(r) => {
            let mut v = row_to_json(&r);
            alias_fk_keys(&mut v);
            axum::Json(v).into_response()
        }
        None => err(axum::http::StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn create_camera(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let now = now_dt();
    let s = |keys: &[&str]| pick(&payload, keys).and_then(Value::as_str).map(str::to_string);
    let loc = pick(&payload, &["location_id", "locationId"]).and_then(safe_fk_id);
    let res = sqlx::query(
        "INSERT INTO core_camera (name, ip_address, mac_address, vendor, model, status, resolution, location_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(s(&["name"]).unwrap_or_default())
    .bind(s(&["ip_address", "ipAddress"]).unwrap_or_default())
    .bind(s(&["mac_address", "macAddress"]))
    .bind(s(&["vendor"]))
    .bind(s(&["model"]))
    .bind(s(&["status"]).unwrap_or_else(|| "ONLINE".into()))
    .bind(s(&["resolution"]))
    .bind(loc)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => get_camera(State(state), _c, Path(r.last_insert_rowid())).await,
        Err(e) => err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_camera(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_camera WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let now = now_dt();
    let ip = pick(&payload, &["ip_address", "ipAddress"]).and_then(Value::as_str);
    let mac = pick(&payload, &["mac_address", "macAddress"]).and_then(Value::as_str);
    let loc = pick(&payload, &["location_id", "locationId"]);
    let loc_id = loc.and_then(safe_fk_id);
    let loc_set = loc.map(|v| v.is_null() || loc_id.is_some() || safe_fk_id(v).is_none() && v.as_str() == Some(""));
    let is_active = pick(&payload, &["is_active", "isActive"]).and_then(Value::as_bool);

    let _ = sqlx::query(
        "UPDATE core_camera SET
            name = COALESCE(?, name),
            ip_address = COALESCE(?, ip_address),
            mac_address = COALESCE(?, mac_address),
            vendor = COALESCE(?, vendor),
            model = COALESCE(?, model),
            status = COALESCE(?, status),
            resolution = COALESCE(?, resolution),
            location_id = CASE WHEN ? THEN ? ELSE location_id END,
            is_active = COALESCE(?, is_active),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(pick(&payload, &["name"]).and_then(Value::as_str))
    .bind(ip)
    .bind(mac)
    .bind(pick(&payload, &["vendor"]).and_then(Value::as_str))
    .bind(pick(&payload, &["model"]).and_then(Value::as_str))
    .bind(pick(&payload, &["status"]).and_then(Value::as_str))
    .bind(pick(&payload, &["resolution"]).and_then(Value::as_str))
    .bind(loc_set.unwrap_or(false))
    .bind(loc_id)
    .bind(is_active)
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    get_camera(State(state), _c, Path(id)).await
}

async fn delete_camera(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_camera WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_camera SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    axum::Json(json!({ "success": true })).into_response()
}
