//! Port of routers/employees.py — employee CRUD + profile.

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};

use crate::auth::Claims;
use crate::db::{alias_fk_keys, err, log_operation, now_dt, pick, row_to_json, safe_fk_id};
use crate::rel::{employee_json, employee_profile_json};
use crate::state::AppState;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/employees", axum::routing::get(list).post(create))
        .route(
            "/employees/{id}",
            axum::routing::get(get_one).patch(update).delete(remove),
        )
        .route("/employees/{id}/profile", axum::routing::get(profile))
}

async fn emp_rows(state: &AppState) -> Vec<sqlx::sqlite::SqliteRow> {
    sqlx::query("SELECT * FROM core_employee ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default()
}

async fn list(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = emp_rows(&state).await;
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn get_one(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match employee_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(axum::http::StatusCode::NOT_FOUND, "Not found"),
    }
}

fn normalize_employee(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    // name: explicit or first+last
    let name = pick(p, &["name"]).and_then(Value::as_str).filter(|s| !s.is_empty());
    if let Some(n) = name {
        data.insert("name".into(), Value::String(n.to_string()));
    } else {
        let first = pick(p, &["first_name", "firstName"]).and_then(Value::as_str).unwrap_or("");
        let last = pick(p, &["last_name", "lastName"]).and_then(Value::as_str).unwrap_or("");
        let combined = format!("{first} {last}").trim().to_string();
        if !combined.is_empty() {
            data.insert("name".into(), Value::String(combined));
        }
    }
    for (keys, col) in [
        (&["email"][..], "email"),
        (&["department"][..], "department"),
        (&["role"][..], "role"),
    ] {
        if let Some(v) = pick(p, keys) {
            if !v.is_null() {
                data.insert(col.to_string(), v.clone());
            }
        }
    }
    // phone_number / phoneNumber -> phone_number column if exists? Django model has no phone field.
    // location FK
    if let Some(v) = pick(p, &["location_id", "locationId", "location"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("location_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("location_id".into(), Value::Null);
        }
    }
    // is_active passthrough handled by caller for update
    Value::Object(data)
}

async fn insert_employee(pool: &sqlx::SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let res = sqlx::query(
        "INSERT INTO core_employee (name, email, department, department_fk_id, role, user_id, location_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, NULL, ?, NULL, ?, 1, ?, ?)",
    )
    .bind(get("name").as_str().unwrap_or("").to_string())
    .bind(get("email").as_str().unwrap_or("").to_string())
    .bind(get("department").as_str().map(str::to_string))
    .bind(get("role").as_str().unwrap_or("EMPLOYEE").to_string())
    .bind(get("location_id").as_i64())
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_employee(&payload);
    match insert_employee(&state.pool, &data).await {
        Ok(id) => {
            log_operation(
                &state.pool,
                "CREATE",
                "Employee",
                &id.to_string(),
                json!({
                    "name": data.get("name"),
                    "email": data.get("email"),
                    "role": data.get("role"),
                }),
            )
            .await;
            get_one(State(state), _c, Path(id)).await
        }
        Err(e) => err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_employee WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_employee(&payload);
    // is_active passthrough
    let is_active = pick(&payload, &["is_active", "isActive"]).and_then(Value::as_bool);

    let now = now_dt();
    let _ = sqlx::query(
        "UPDATE core_employee SET
            name = COALESCE(?, name),
            email = COALESCE(?, email),
            department = COALESCE(?, department),
            role = COALESCE(?, role),
            location_id = CASE WHEN ? THEN ? ELSE location_id END,
            is_active = COALESCE(?, is_active),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(data.get("name").and_then(Value::as_str))
    .bind(data.get("email").and_then(Value::as_str))
    .bind(data.get("department").and_then(Value::as_str))
    .bind(data.get("role").and_then(Value::as_str))
    .bind(data.get("location_id").is_some())
    .bind(data.get("location_id").and_then(Value::as_i64))
    .bind(is_active)
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;

    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    log_operation(
        &state.pool,
        "UPDATE",
        "Employee",
        &id.to_string(),
        json!({"updated_fields": keys, "name": employee_json(&state.pool, id).await.and_then(|v| v.get("name").cloned())}),
    )
    .await;
    get_one(State(state), _c, Path(id)).await
}

async fn remove(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let name = employee_json(&state.pool, id)
        .await
        .and_then(|v| v.get("name").cloned())
        .unwrap_or(Value::Null);
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_employee WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(axum::http::StatusCode::NOT_FOUND, "Not found");
    }
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_employee SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(&state.pool, "DELETE", "Employee", &id.to_string(), json!({"name": name})).await;
    axum::Json(json!({ "success": true })).into_response()
}

async fn profile(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match employee_profile_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(axum::http::StatusCode::NOT_FOUND, "Not found"),
    }
}
