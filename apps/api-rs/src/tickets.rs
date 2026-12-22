//! Port of routers/tickets_repairs.py — tickets, comments, public helpdesk,
//! and repairs.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::auth::Claims;
use crate::db::{alias_fk_keys, err, log_operation, now_dt, pick, row_to_json, safe_fk_id};
use crate::rel::{employee_json, enrich_repair, enrich_ticket};
use crate::state::AppState;

/// Public (auth=None) endpoints — mounted outside the auth middleware.
pub fn public_router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/tickets/public", axum::routing::post(submit_public_ticket))
        .route("/tickets/track/{code}", axum::routing::get(track_ticket))
        .route(
            "/tickets/track/{code}/comments",
            axum::routing::post(add_anonymous_comment),
        )
}

/// Protected endpoints — mounted behind require_auth.
pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/tickets", axum::routing::get(list_tickets).post(create_ticket))
        .route(
            "/tickets/{id}",
            axum::routing::get(get_ticket)
                .patch(update_ticket)
                .delete(delete_ticket),
        )
        .route("/tickets/{id}/assign", axum::routing::post(assign_ticket))
        .route(
            "/tickets/{id}/comments",
            axum::routing::get(list_comments).post(add_comment),
        )
        .route(
            "/tickets/{id}/create-repair",
            axum::routing::post(create_repair_from_ticket),
        )
        .route("/repairs", axum::routing::get(list_repairs).post(create_repair))
        .route(
            "/repairs/{id}",
            axum::routing::get(get_repair)
                .patch(update_repair)
                .delete(delete_repair),
        )
        .route("/repairs/{id}/link-ticket", axum::routing::post(link_repair_ticket))
}

// ─── Shared row helpers ───────────────────────────────────────────────────────

async fn ticket_json(pool: &sqlx::SqlitePool, id: i64) -> Option<Value> {
    let row = sqlx::query("SELECT * FROM core_ticket WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    enrich_ticket(pool, &mut v).await;
    Some(v)
}

async fn repair_json(pool: &sqlx::SqlitePool, id: i64) -> Option<Value> {
    let row = sqlx::query("SELECT * FROM core_repair WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    enrich_repair(pool, &mut v).await;
    Some(v)
}

// ─── Public anonymous helpdesk ────────────────────────────────────────────────

async fn generate_tracking_code(pool: &sqlx::SqlitePool) -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    for _ in 0..10 {
        // ThreadRng is !Send — keep it scoped away from .await
        let code = {
            let mut rng = rand::thread_rng();
            let suffix: String = (0..6)
                .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
                .collect();
            format!("TIK-{suffix}")
        };
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM core_ticket WHERE tracking_code = ? LIMIT 1",
        )
        .bind(&code)
        .fetch_optional(pool)
        .await
        .unwrap_or(None);
        if exists.is_none() {
            return code;
        }
    }
    let suffix: String = {
        let mut rng = rand::thread_rng();
        (0..8)
            .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
            .collect()
    };
    format!("TIK-{suffix}")
}

async fn public_ticket_json(pool: &sqlx::SqlitePool, id: i64) -> Value {
    let row = sqlx::query("SELECT * FROM core_ticket WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let v = row.map(|r| {
        let mut j = row_to_json(&r);
        alias_fk_keys(&mut j);
        j
    });
    let empty = || {
        let mut m = serde_json::Map::new();
        m.insert("id".into(), json!(id));
        Value::Object(m)
    };
    let v = v.unwrap_or_else(empty);
    // Build PublicTicketOutSchema shape
    let comments = public_comments(pool, id).await;
    let assigned_name = obj_assigned_name(pool, &v).await;
    json!({
        "id": v.get("id").cloned().unwrap_or(json!(id)),
        "tracking_code": v.get("tracking_code").cloned().unwrap_or(Value::Null),
        "title": v.get("title").cloned().unwrap_or(Value::Null),
        "description": v.get("description").cloned().unwrap_or(Value::Null),
        "status": v.get("status").cloned().unwrap_or(Value::Null),
        "priority": v.get("priority").cloned().unwrap_or(Value::Null),
        "category": v.get("category").cloned().unwrap_or(Value::Null),
        "reporter_name": v.get("reporter_name").cloned().unwrap_or(Value::Null),
        "reporter_email": v.get("reporter_email").cloned().unwrap_or(Value::Null),
        "location_details": v.get("location_details").cloned().unwrap_or(Value::Null),
        "created_at": v.get("created_at").cloned().unwrap_or(Value::Null),
        "assigned_to_name": assigned_name,
        "comments": comments,
    })
}

async fn obj_assigned_name(pool: &sqlx::SqlitePool, v: &Value) -> Value {
    let id = v.get("assigned_to_id").and_then(Value::as_i64);
    match id {
        Some(i) => employee_json(pool, i)
            .await
            .and_then(|e| e.get("name").cloned())
            .unwrap_or(Value::Null),
        None => Value::Null,
    }
}

async fn public_comments(pool: &sqlx::SqlitePool, ticket_id: i64) -> Vec<Value> {
    let rows = sqlx::query(
        "SELECT c.*, e.name AS author_name FROM core_ticketcomment c
         LEFT JOIN core_employee e ON e.id = c.author_id
         WHERE c.ticket_id = ? AND c.is_internal = 0 ORDER BY c.created_at",
    )
    .bind(ticket_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.iter()
        .map(|r| {
            let content: String = r.try_get("content").unwrap_or_default();
            let author_name: Option<String> = r.try_get("author_name").unwrap_or(None);
            let (an, content_out) = match author_name {
                Some(n) => (n, content),
                None => {
                    if content.starts_with('[') {
                        if let Some(idx) = content.find("]: ") {
                            let name = content[1..idx].to_string();
                            (name, content[idx + 3..].to_string())
                        } else {
                            ("Support Staff".to_string(), content)
                        }
                    } else {
                        ("Support Staff".to_string(), content)
                    }
                }
            };
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or(0),
                "author_name": an,
                "content": content_out,
                "created_at": r.try_get::<String, _>("created_at").unwrap_or_default(),
            })
        })
        .collect()
}

async fn submit_public_ticket(State(state): State<AppState>, axum::Json(payload): axum::Json<Value>) -> Response {
    let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
    let desc = payload.get("description").and_then(Value::as_str).unwrap_or("");
    let reporter_name = payload.get("reporter_name").and_then(Value::as_str).unwrap_or("");
    let reporter_email = payload.get("reporter_email").and_then(Value::as_str).unwrap_or("");
    if title.is_empty() || desc.is_empty() || reporter_name.is_empty() || reporter_email.is_empty() {
        return err(StatusCode::BAD_REQUEST, "title, description, reporter_name and reporter_email are required");
    }
    let tracking = generate_tracking_code(&state.pool).await;
    let now = now_dt();
    let category = payload.get("category").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("Other");
    let priority = payload.get("priority").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("Medium");
    let loc_details = payload.get("location_details").and_then(Value::as_str);
    let asset_id = payload.get("asset_id").and_then(Value::as_str).filter(|s| !s.is_empty());

    let res = sqlx::query(
        "INSERT INTO core_ticket (title, description, status, priority, category, asset_id,
            created_at, department, location, assigned_to_id, due_date, is_active,
            requester_id, updated_at, is_anonymous, location_details, reporter_email,
            reporter_name, reporter_phone, tracking_code)
         VALUES (?, ?, 'NEW', ?, ?, ?, ?, NULL, ?, NULL, NULL, 1, NULL, ?, 1, ?, ?, ?, ?, ?)",
    )
    .bind(title)
    .bind(desc)
    .bind(priority)
    .bind(category)
    .bind(asset_id)
    .bind(&now)
    .bind(loc_details.unwrap_or(""))
    .bind(&now)
    .bind(loc_details)
    .bind(reporter_email)
    .bind(reporter_name)
    .bind(payload.get("reporter_phone").and_then(Value::as_str))
    .bind(&tracking)
    .execute(&state.pool)
    .await;

    let Ok(r) = res else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create ticket");
    };
    let id = r.last_insert_rowid();
    log_operation(
        &state.pool,
        "PUBLIC_SUBMIT",
        "Ticket",
        &id.to_string(),
        json!({"tracking_code": tracking, "reporter": reporter_name, "email": reporter_email}),
    )
    .await;
    axum::Json(public_ticket_json(&state.pool, id).await).into_response()
}

async fn track_ticket(State(state): State<AppState>, Path(code): Path<String>) -> Response {
    let code = code.trim().to_string();
    let row = sqlx::query("SELECT id FROM core_ticket WHERE UPPER(tracking_code) = UPPER(?) LIMIT 1")
        .bind(&code)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    match row {
        Some(r) => {
            let id: i64 = r.try_get("id").unwrap_or(0);
            axum::Json(public_ticket_json(&state.pool, id).await).into_response()
        }
        None => err(StatusCode::NOT_FOUND, &format!("No ticket found matching tracking code '{code}'.")),
    }
}

async fn add_anonymous_comment(State(state): State<AppState>, Path(code): Path<String>, axum::Json(payload): axum::Json<Value>) -> Response {
    let code = code.trim().to_string();
    let row = sqlx::query("SELECT id, reporter_name FROM core_ticket WHERE UPPER(tracking_code) = UPPER(?) LIMIT 1")
        .bind(&code)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(r) = row else {
        return err(StatusCode::NOT_FOUND, &format!("No ticket found matching tracking code '{code}'."));
    };
    let tid: i64 = r.try_get("id").unwrap_or(0);
    let reporter: Option<String> = r.try_get("reporter_name").unwrap_or(None);
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let name = payload
        .get("reporter_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(reporter)
        .unwrap_or_else(|| "Reporter".into());
    let body = format!("[{name}]: {content}");
    let res = sqlx::query(
        "INSERT INTO core_ticketcomment (ticket_id, author_id, content, is_internal, created_at)
         VALUES (?, NULL, ?, 0, ?)",
    )
    .bind(tid)
    .bind(&body)
    .bind(now_dt())
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let row = sqlx::query("SELECT * FROM core_ticketcomment WHERE id = ?")
                .bind(r.last_insert_rowid())
                .fetch_one(&state.pool)
                .await;
            match row {
                Ok(row) => {
                    let mut v = row_to_json(&row);
                    alias_fk_keys(&mut v);
                    axum::Json(v).into_response()
                }
                Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
            }
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

// ─── Tickets CRUD ─────────────────────────────────────────────────────────────

fn normalize_ticket(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    for k in ["title", "description", "status", "priority", "category", "department", "location"] {
        if let Some(v) = pick(p, &[k]) {
            if !v.is_null() {
                data.insert(k.to_string(), v.clone());
            }
        }
    }
    if let Some(v) = pick(p, &["asset_id", "assetId"]) {
        if !v.is_null() {
            data.insert(
                "asset_id".into(),
                match v.as_str() {
                    Some(s) if s.is_empty() => Value::Null,
                    _ => v.clone(),
                },
            );
        }
    }
    if let Some(v) = pick(p, &["requester_id", "requesterId"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("requester_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("requester_id".into(), Value::Null);
        }
    }
    if let Some(v) = pick(p, &["assigned_to_id", "assignedToId", "assigneeId"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("assigned_to_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("assigned_to_id".into(), Value::Null);
        }
    }
    if let Some(v) = pick(p, &["due_date", "dueDate"]) {
        if !v.is_null() {
            data.insert(
                "due_date".into(),
                if v.as_str() == Some("") { Value::Null } else { v.clone() },
            );
        }
    }
    for (keys, col) in [
        (&["is_anonymous", "isAnonymous"][..], "is_anonymous"),
        (&["tracking_code", "trackingCode"][..], "tracking_code"),
        (&["reporter_name", "reporterName"][..], "reporter_name"),
        (&["reporter_email", "reporterEmail"][..], "reporter_email"),
        (&["reporter_phone", "reporterPhone"][..], "reporter_phone"),
        (&["location_details", "locationDetails"][..], "location_details"),
    ] {
        if let Some(v) = pick(p, keys) {
            if !v.is_null() {
                data.insert(col.to_string(), v.clone());
            }
        }
    }
    Value::Object(data)
}

async fn list_tickets(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_ticket WHERE is_active = 1 ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
        enrich_ticket(&state.pool, v).await;
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn get_ticket(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match ticket_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn insert_ticket(pool: &sqlx::SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let s = |k: &str| get(k).as_str().map(str::to_string);
    let i = |k: &str| get(k).as_i64();
    let res = sqlx::query(
        "INSERT INTO core_ticket (title, description, status, priority, category, asset_id,
            created_at, department, location, assigned_to_id, due_date, is_active,
            requester_id, updated_at, is_anonymous, location_details, reporter_email,
            reporter_name, reporter_phone, tracking_code)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(s("title").unwrap_or_default())
    .bind(s("description").unwrap_or_default())
    .bind(s("status").unwrap_or_else(|| "NEW".into()))
    .bind(s("priority").unwrap_or_else(|| "Medium".into()))
    .bind(s("category").unwrap_or_else(|| "Other".into()))
    .bind(s("asset_id"))
    .bind(&now)
    .bind(s("department"))
    .bind(s("location"))
    .bind(i("assigned_to_id"))
    .bind(s("due_date"))
    .bind(i("requester_id"))
    .bind(&now)
    .bind(get("is_anonymous").as_bool().unwrap_or(false))
    .bind(s("location_details"))
    .bind(s("reporter_email"))
    .bind(s("reporter_name"))
    .bind(s("reporter_phone"))
    .bind(s("tracking_code"))
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create_ticket(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_ticket(&payload);
    match insert_ticket(&state.pool, &data).await {
        Ok(id) => {
            log_operation(
                &state.pool,
                "CREATE",
                "Ticket",
                &id.to_string(),
                json!({
                    "title": data.get("title"),
                    "priority": data.get("priority"),
                    "status": data.get("status"),
                }),
            )
            .await;
            get_ticket(State(state), _c, Path(id)).await
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_ticket(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_ticket WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_ticket(&payload);
    let now = now_dt();
    let has = |k: &str| data.get(k).is_some();
    let s = |k: &str| data.get(k).and_then(Value::as_str).map(str::to_string);
    let _ = sqlx::query(
        "UPDATE core_ticket SET
            title = COALESCE(?, title), description = COALESCE(?, description),
            status = COALESCE(?, status), priority = COALESCE(?, priority),
            category = COALESCE(?, category), department = COALESCE(?, department),
            location = COALESCE(?, location),
            asset_id = CASE WHEN ? THEN ? ELSE asset_id END,
            requester_id = CASE WHEN ? THEN ? ELSE requester_id END,
            assigned_to_id = CASE WHEN ? THEN ? ELSE assigned_to_id END,
            due_date = CASE WHEN ? THEN ? ELSE due_date END,
            is_anonymous = COALESCE(?, is_anonymous),
            location_details = COALESCE(?, location_details),
            reporter_email = COALESCE(?, reporter_email),
            reporter_name = COALESCE(?, reporter_name),
            reporter_phone = COALESCE(?, reporter_phone),
            tracking_code = COALESCE(?, tracking_code),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(s("title"))
    .bind(s("description"))
    .bind(s("status"))
    .bind(s("priority"))
    .bind(s("category"))
    .bind(s("department"))
    .bind(s("location"))
    .bind(has("asset_id"))
    .bind(s("asset_id"))
    .bind(has("requester_id"))
    .bind(data.get("requester_id").and_then(Value::as_i64))
    .bind(has("assigned_to_id"))
    .bind(data.get("assigned_to_id").and_then(Value::as_i64))
    .bind(has("due_date"))
    .bind(s("due_date"))
    .bind(data.get("is_anonymous").and_then(Value::as_bool))
    .bind(s("location_details"))
    .bind(s("reporter_email"))
    .bind(s("reporter_name"))
    .bind(s("reporter_phone"))
    .bind(s("tracking_code"))
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let status = ticket_json(&state.pool, id).await.and_then(|v| v.get("status").cloned());
    log_operation(
        &state.pool,
        "UPDATE",
        "Ticket",
        &id.to_string(),
        json!({"updated_fields": keys, "status": status}),
    )
    .await;
    get_ticket(State(state), _c, Path(id)).await
}

async fn delete_ticket(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_ticket WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let title = ticket_json(&state.pool, id)
        .await
        .and_then(|v| v.get("title").cloned())
        .unwrap_or(Value::Null);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_ticket SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(&state.pool, "DELETE", "Ticket", &id.to_string(), json!({"title": title})).await;
    axum::Json(json!({ "success": true })).into_response()
}

async fn assign_ticket(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_ticket WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let assign_id = pick(&payload, &["assigneeId", "assignee_id", "assigned_to_id", "assignedToId"])
        .and_then(safe_fk_id);
    if let Some(emp_id) = assign_id {
        let emp_exists: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM core_employee WHERE id = ? AND is_active = 1",
        )
        .bind(emp_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
        if emp_exists.is_none() {
            return err(StatusCode::NOT_FOUND, "Not found");
        }
    }
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_ticket SET assigned_to_id = ?, updated_at = ? WHERE id = ?")
        .bind(assign_id)
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(
        &state.pool,
        "ASSIGN",
        "Ticket",
        &id.to_string(),
        json!({"assignee": assign_id}),
    )
    .await;
    get_ticket(State(state), _c, Path(id)).await
}

// ─── Comments ─────────────────────────────────────────────────────────────────

async fn comment_json(pool: &sqlx::SqlitePool, id: i64) -> Option<Value> {
    let row = sqlx::query("SELECT * FROM core_ticketcomment WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    Some(v)
}

async fn list_comments(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let rows = sqlx::query(
        "SELECT * FROM core_ticketcomment WHERE ticket_id = ? ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(row_to_json).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn add_comment(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_ticket WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let now = now_dt();
    let author_id = pick(&payload, &["author_id", "authorId"]).and_then(safe_fk_id);
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let is_internal = payload.get("is_internal").and_then(Value::as_bool).unwrap_or(false);
    let res = sqlx::query(
        "INSERT INTO core_ticketcomment (ticket_id, author_id, content, is_internal, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(author_id)
    .bind(content)
    .bind(is_internal)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let cid = r.last_insert_rowid();
            log_operation(
                &state.pool,
                "COMMENT",
                "Ticket",
                &id.to_string(),
                json!({"comment_id": cid}),
            )
            .await;
            match comment_json(&state.pool, cid).await {
                Some(v) => axum::Json(v).into_response(),
                None => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
            }
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn create_repair_from_ticket(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let ticket = sqlx::query("SELECT id, asset_id FROM core_ticket WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(t) = ticket else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let tid: i64 = t.try_get("id").unwrap_or(0);
    let asset_raw: Option<String> = t.try_get("asset_id").unwrap_or(None);
    let asset_id = asset_raw.and_then(|s| s.parse::<i64>().ok()).filter(|n| *n > 0);

    let repair_type = payload
        .get("repair_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Ticket #{tid} Repair"));
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("SCHEDULED");
    let notes = payload.get("notes").and_then(Value::as_str).unwrap_or("");
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_repair (hardware_id, repair_type, scheduled_date, completed_date,
            photo_url, notes, asset_id, ticket_id, created_at, is_active, updated_at, status)
         VALUES (NULL, ?, NULL, NULL, NULL, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(&repair_type)
    .bind(notes)
    .bind(asset_id)
    .bind(tid)
    .bind(&now)
    .bind(&now)
    .bind(status)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let rid = r.last_insert_rowid();
            log_operation(
                &state.pool,
                "CREATE_REPAIR",
                "Ticket",
                &id.to_string(),
                json!({"repair_id": rid}),
            )
            .await;
            match repair_json(&state.pool, rid).await {
                Some(v) => axum::Json(v).into_response(),
                None => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
            }
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

// ─── Repairs CRUD ─────────────────────────────────────────────────────────────

fn normalize_repair(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    for k in ["status", "description", "issue", "notes", "repair_type", "hardware_id", "photo_url"] {
        if let Some(v) = pick(p, &[k]) {
            if !v.is_null() {
                data.insert(k.to_string(), v.clone());
            }
        }
    }
    if let Some(v) = pick(p, &["repairType"]) {
        if !v.is_null() {
            data.insert("repair_type".into(), v.clone());
        }
    }
    // repair_type fallback from description/issue
    if !data.get("repair_type").is_some() {
        if let Some(v) = pick(p, &["description", "issue"]).and_then(Value::as_str) {
            if !v.is_empty() {
                data.insert("repair_type".into(), Value::String(v.to_string()));
            }
        }
    }
    if let Some(v) = pick(p, &["hardwareId"]) {
        if !v.is_null() {
            data.insert(
                "hardware_id".into(),
                match v.as_str() {
                    Some(s) => Value::String(s.to_string()),
                    _ => v.clone(),
                },
            );
        }
    }
    if let Some(v) = pick(p, &["photoUrl"]) {
        if !v.is_null() {
            data.insert("photo_url".into(), v.clone());
        }
    }
    if let Some(v) = pick(p, &["asset_id", "assetId", "asset", "hardware_id", "hardwareId"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("asset_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("asset_id".into(), Value::Null);
        }
    }
    if let Some(v) = pick(p, &["ticket_id", "ticketId", "ticket"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("ticket_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("ticket_id".into(), Value::Null);
        }
    }
    for (keys, col) in [
        (&["scheduled_date", "scheduledDate", "started_at", "startedAt"][..], "scheduled_date"),
        (&["completed_date", "completedDate", "completed_at", "completedAt"][..], "completed_date"),
    ] {
        if let Some(v) = pick(p, keys) {
            if !v.is_null() {
                data.insert(
                    col.to_string(),
                    if v.as_str() == Some("") { Value::Null } else { v.clone() },
                );
            }
        }
    }
    Value::Object(data)
}

async fn list_repairs(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_repair WHERE is_active = 1 ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
        enrich_repair(&state.pool, v).await;
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn get_repair(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match repair_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn insert_repair(pool: &sqlx::SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let s = |k: &str| get(k).as_str().map(str::to_string);
    let res = sqlx::query(
        "INSERT INTO core_repair (hardware_id, repair_type, scheduled_date, completed_date,
            photo_url, notes, asset_id, ticket_id, created_at, is_active, updated_at, status)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(s("hardware_id"))
    .bind(s("repair_type").unwrap_or_else(|| "General Repair".into()))
    .bind(s("scheduled_date"))
    .bind(s("completed_date"))
    .bind(s("photo_url"))
    .bind(s("notes"))
    .bind(get("asset_id").as_i64())
    .bind(get("ticket_id").as_i64())
    .bind(&now)
    .bind(&now)
    .bind(s("status").unwrap_or_else(|| "SCHEDULED".into()))
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create_repair(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_repair(&payload);
    match insert_repair(&state.pool, &data).await {
        Ok(id) => {
            log_operation(
                &state.pool,
                "CREATE",
                "Repair",
                &id.to_string(),
                json!({"status": data.get("status"), "description": data.get("description")}),
            )
            .await;
            get_repair(State(state), _c, Path(id)).await
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_repair(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_repair WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_repair(&payload);
    let now = now_dt();
    let has = |k: &str| data.get(k).is_some();
    let s = |k: &str| data.get(k).and_then(Value::as_str).map(str::to_string);
    let _ = sqlx::query(
        "UPDATE core_repair SET
            hardware_id = CASE WHEN ? THEN ? ELSE hardware_id END,
            repair_type = COALESCE(?, repair_type),
            status = COALESCE(?, status),
            scheduled_date = CASE WHEN ? THEN ? ELSE scheduled_date END,
            completed_date = CASE WHEN ? THEN ? ELSE completed_date END,
            photo_url = CASE WHEN ? THEN ? ELSE photo_url END,
            notes = COALESCE(?, notes),
            asset_id = CASE WHEN ? THEN ? ELSE asset_id END,
            ticket_id = CASE WHEN ? THEN ? ELSE ticket_id END,
            updated_at = ?
         WHERE id = ?",
    )
    .bind(has("hardware_id"))
    .bind(s("hardware_id"))
    .bind(s("repair_type"))
    .bind(s("status"))
    .bind(has("scheduled_date"))
    .bind(s("scheduled_date"))
    .bind(has("completed_date"))
    .bind(s("completed_date"))
    .bind(has("photo_url"))
    .bind(s("photo_url"))
    .bind(s("notes"))
    .bind(has("asset_id"))
    .bind(data.get("asset_id").and_then(Value::as_i64))
    .bind(has("ticket_id"))
    .bind(data.get("ticket_id").and_then(Value::as_i64))
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let status = repair_json(&state.pool, id).await.and_then(|v| v.get("status").cloned());
    log_operation(
        &state.pool,
        "UPDATE",
        "Repair",
        &id.to_string(),
        json!({"updated_fields": keys, "status": status}),
    )
    .await;
    get_repair(State(state), _c, Path(id)).await
}

async fn delete_repair(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_repair WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let status = repair_json(&state.pool, id)
        .await
        .and_then(|v| v.get("status").cloned())
        .unwrap_or(Value::Null);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_repair SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(&state.pool, "DELETE", "Repair", &id.to_string(), json!({"status": status})).await;
    axum::Json(json!({ "success": true })).into_response()
}

async fn link_repair_ticket(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_repair WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let ticket_id = pick(&payload, &["ticket_id", "ticketId", "ticket"]).and_then(safe_fk_id);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_repair SET ticket_id = ?, updated_at = ? WHERE id = ?")
        .bind(ticket_id)
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(
        &state.pool,
        "LINK_TICKET",
        "Repair",
        &id.to_string(),
        json!({"ticket_id": ticket_id}),
    )
    .await;
    get_repair(State(state), _c, Path(id)).await
}
