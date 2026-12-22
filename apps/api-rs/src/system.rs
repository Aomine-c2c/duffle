//! Port of routers/system.py — dashboard stats, global search, knowledge base,
//! operations engine, RBAC matrix, user provisioning, departments,
//! database backups/integrity, live sessions, notification testers,
//! taxonomies, version.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::HashMap;

use crate::auth::{is_admin, is_super_admin, Claims};
use crate::db::{alias_fk_keys, err, log_operation, now_dt, pick, row_to_json, safe_fk_id};
use crate::state::{AppState, OperationJob};

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        // auth=None stubs / misc
        .route("/auth/cache/invalidate", axum::routing::post(cache_invalidate))
        .route("/dashboard/stats", axum::routing::get(dashboard_stats))
        .route("/search", axum::routing::get(global_search))
        .route("/knowledge", axum::routing::get(list_knowledge).post(create_knowledge))
        .route(
            "/knowledge/{id}",
            axum::routing::get(get_knowledge).patch(update_knowledge).delete(delete_knowledge),
        )
        // operations
        .route("/operations/presets", axum::routing::get(op_presets))
        .route("/operations/jobs", axum::routing::get(op_jobs_list))
        .route("/operations/jobs/{id}", axum::routing::get(op_job_get))
        .route("/operations/execute", axum::routing::post(op_execute))
        .route("/operations", axum::routing::get(op_logs))
        .route("/operations/history", axum::routing::get(op_history))
        // misc stubs
        .route("/system/sidebar-badges", axum::routing::get(sidebar_badges))
        .route("/reports/kpis", axum::routing::get(kpis))
        .route("/reports", axum::routing::get(reports_stub))
        .route("/timeline", axum::routing::get(timeline))
        .route("/history", axum::routing::get(history_stub))
        .route("/ai/ask", axum::routing::post(ai_ask))
        // RBAC
        .route("/system/permissions", axum::routing::get(get_permissions).put(update_permissions))
        // users
        .route("/system/users", axum::routing::get(list_users).post(create_user))
        .route("/system/users/{id}", axum::routing::patch(update_user))
        // departments
        .route("/system/departments", axum::routing::get(list_departments).post(create_department))
        // database
        .route("/system/database/status", axum::routing::get(db_status))
        .route("/system/database/backups", axum::routing::get(list_backups).post(create_backup))
        .route("/system/database/backups/restore", axum::routing::post(restore_backup))
        .route("/system/database/migrate-safe", axum::routing::post(migrate_safe))
        .route("/system/database/integrity-check", axum::routing::get(integrity_check))
        .route(
            "/system/database/backups/{filename}/download",
            axum::routing::get(download_backup),
        )
        // sessions
        .route("/system/sessions", axum::routing::get(list_sessions))
        .route("/system/sessions/revoke-others", axum::routing::post(revoke_others))
        .route("/system/sessions/{id}/revoke", axum::routing::post(revoke_session))
        // notification testers
        .route("/settings/notifications/test-email", axum::routing::post(test_email))
        .route("/settings/notifications/test-webhook", axum::routing::post(test_webhook))
        // taxonomies + version
        .route("/system/taxonomies", axum::routing::get(get_taxonomies).patch(update_taxonomies))
        .route("/system/version", axum::routing::get(system_version))
}

// ─── Password hashing (Django pbkdf2_sha256$1000000$<salt>$<b64>) ──────────────

/// Django-compatible password hash for newly provisioned users.
pub fn hash_password(password: &str) -> String {
    use base64::Engine;
    use pbkdf2::pbkdf2_hmac;
    use sha2::Sha256;
    // Django get_random_string(12): letters+digits
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut seed = [0u8; 12];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut seed);
    let salt: String = seed
        .iter()
        .map(|b| CHARSET[(*b as usize) % CHARSET.len()] as char)
        .collect();
    let mut dk = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt.as_bytes(), 1_000_000, &mut dk);
    format!(
        "pbkdf2_sha256$1000000${}${}",
        salt,
        base64::engine::general_purpose::STANDARD.encode(dk)
    )
}

// ─── Dashboard ────────────────────────────────────────────────────────────────

async fn count(pool: &sqlx::SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql).fetch_one(pool).await.unwrap_or(0)
}

async fn dashboard_stats(State(state): State<AppState>, _c: Claims) -> Response {
    let pool = &state.pool;
    let total_hardware = count(pool, "SELECT COUNT(*) FROM core_asset WHERE is_active = 1").await;
    let at_risk = count(
        pool,
        "SELECT COUNT(*) FROM core_asset WHERE is_active = 1 AND status IN ('MAINTENANCE','RETIRED')",
    )
    .await;
    let low_stock = count(
        pool,
        "SELECT COUNT(*) FROM core_inventoryitem WHERE is_active = 1 AND quantity <= 5",
    )
    .await;
    let active_net = count(
        pool,
        "SELECT COUNT(*) FROM core_networkdevice WHERE is_active = 1 AND status = 'ONLINE'",
    )
    .await;

    // 7-day trend from OperationLog (timestamp stored as "YYYY-MM-DD HH:MM:SS.ffffff")
    let now = chrono::Utc::now();
    let mut trend = Vec::new();
    for i in (0..7).rev() {
        let day = now - chrono::Duration::days(i);
        let start = day.date_naive().format("%Y-%m-%d 00:00:00").to_string();
        let end = (day.date_naive() + chrono::Duration::days(1))
            .format("%Y-%m-%d 00:00:00")
            .to_string();
        let received = count(
            pool,
            &format!(
                "SELECT COUNT(*) FROM core_operationlog WHERE timestamp >= '{start}' AND timestamp < '{end}' AND action = 'CREATE'"
            ),
        )
        .await;
        let issued = count(
            pool,
            &format!(
                "SELECT COUNT(*) FROM core_operationlog WHERE timestamp >= '{start}' AND timestamp < '{end}' AND action IN ('UPDATE','DELETE','ISSUE','DISPATCH')"
            ),
        )
        .await;
        trend.push(json!({
            "day": day.format("%a").to_string(),
            "received": received,
            "issued": issued,
        }));
    }

    let open_tickets = count(
        pool,
        "SELECT COUNT(*) FROM core_ticket WHERE is_active = 1 AND status IN ('NEW','OPEN','IN_PROGRESS')",
    )
    .await;
    let system_status = json!([
        {"name": "Assets", "uptime": "100%", "latency": format!("{total_hardware} total"), "status": "healthy"},
        {"name": "Network", "uptime": "100%", "latency": format!("{active_net} active"), "status": "healthy"},
        {"name": "Help Desk", "uptime": "100%", "latency": format!("{open_tickets} open"),
         "status": if open_tickets > 10 { "warning" } else { "healthy" }},
        {"name": "Inventory", "uptime": "100%", "latency": format!("{low_stock} low stock"),
         "status": if low_stock > 0 { "warning" } else { "healthy" }},
    ]);

    // Recent activity
    let logs = sqlx::query("SELECT * FROM core_operationlog ORDER BY timestamp DESC LIMIT 10")
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let mut recent_activity = Vec::new();
    for l in &logs {
        let action: String = l.try_get("action").unwrap_or_default();
        let rtype: String = l.try_get("resource_type").unwrap_or_default();
        let details_raw: Option<String> = l.try_get("details").unwrap_or(None);
        let meta = details_raw
            .and_then(|d| serde_json::from_str::<Value>(&d).ok())
            .map(|v| match v {
                Value::Object(m) => m
                    .iter()
                    .map(|(k, val)| format!("{k}: {val}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let ts: String = l.try_get("timestamp").unwrap_or_default();
        let time = ts.get(11..16).unwrap_or("").to_string();
        recent_activity.push(json!({
            "action": format!("{action} {rtype}"),
            "meta": meta,
            "type": action.to_lowercase(),
            "time": time,
        }));
    }

    // Active repairs
    let repairs = sqlx::query(
        "SELECT r.id, r.notes, r.repair_type, r.scheduled_date,
                a.name AS asset_name, e.name AS tech_name
         FROM core_repair r
         LEFT JOIN core_asset a ON a.id = r.asset_id
         LEFT JOIN core_employee e ON e.id = a.assigned_to_id
         WHERE r.status IN ('SCHEDULED','IN_PROGRESS')
         ORDER BY r.id LIMIT 5",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let active_repairs: Vec<Value> = repairs
        .iter()
        .map(|r| {
            let notes: Option<String> = r.try_get("notes").unwrap_or(None);
            let rtype: String = r.try_get("repair_type").unwrap_or_default();
            let sched: Option<String> = r.try_get("scheduled_date").unwrap_or(None);
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or(0).to_string(),
                "asset": r.try_get::<Option<String>, _>("asset_name").unwrap_or(None).unwrap_or_else(|| "Unknown".into()),
                "issue": notes.filter(|s| !s.is_empty()).unwrap_or(rtype),
                "eta": sched.map(|s| s[..10.min(s.len())].to_string()).unwrap_or_else(|| "TBD".into()),
                "tech": r.try_get::<Option<String>, _>("tech_name").unwrap_or(None).unwrap_or_else(|| "Unassigned".into()),
            })
        })
        .collect();

    axum::Json(json!({
        "kpis": {
            "totalHardware": total_hardware,
            "atRiskHardware": at_risk,
            "lowStockItems": low_stock,
            "activeNetworkDevices": active_net,
        },
        "transactionTrend": trend,
        "systemStatus": system_status,
        "recentActivity": recent_activity,
        "activeRepairs": active_repairs,
    }))
    .into_response()
}

// ─── Global search ────────────────────────────────────────────────────────────

async fn global_search(
    State(state): State<AppState>,
    _c: Claims,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let term = q.get("q").cloned().unwrap_or_default();
    let term = term.trim().to_string();
    if term.len() < 2 {
        return axum::Json(json!({"assets": [], "tickets": [], "employees": []})).into_response();
    }
    let like = format!("%{term}%");
    let pool = &state.pool;
    let assets = sqlx::query(
        "SELECT id, name, category, status, asset_tag FROM core_asset
         WHERE is_active = 1 AND (name LIKE ? OR asset_tag LIKE ? OR serial_number LIKE ?)
         LIMIT 20",
    )
    .bind(&like)
    .bind(&like)
    .bind(&like)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let tickets = sqlx::query(
        "SELECT id, title, status, priority FROM core_ticket
         WHERE is_active = 1 AND (title LIKE ? OR description LIKE ?) LIMIT 20",
    )
    .bind(&like)
    .bind(&like)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let employees = sqlx::query(
        "SELECT id, name, email, department, role FROM core_employee
         WHERE is_active = 1 AND (name LIKE ? OR email LIKE ? OR department LIKE ?) LIMIT 20",
    )
    .bind(&like)
    .bind(&like)
    .bind(&like)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    axum::Json(json!({
        "assets": assets.iter().map(row_to_json).collect::<Vec<_>>(),
        "tickets": tickets.iter().map(row_to_json).collect::<Vec<_>>(),
        "employees": employees.iter().map(row_to_json).collect::<Vec<_>>(),
    }))
    .into_response()
}

// ─── Knowledge base ───────────────────────────────────────────────────────────

const KNOWLEDGE_COLS: &str =
    "id, title, content, tags, author_id, is_active, created_at, updated_at";

fn knowledge_json(row: &sqlx::sqlite::SqliteRow) -> Value {
    let mut v = row_to_json(row);
    alias_fk_keys(&mut v);
    v
}

async fn list_knowledge(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query(&format!(
        "SELECT {KNOWLEDGE_COLS} FROM core_knowledgearticle WHERE is_active = 1 ORDER BY id"
    ))
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    axum::Json(Value::Array(rows.iter().map(knowledge_json).collect()))
        .into_response()
}

async fn get_knowledge(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let row = sqlx::query(&format!(
        "SELECT {KNOWLEDGE_COLS} FROM core_knowledgearticle WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    match row {
        Some(r) => axum::Json(knowledge_json(&r)).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn create_knowledge(
    State(state): State<AppState>,
    _c: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    let now = now_dt();
    let tags = p.get("tags").map(|t| t.to_string()).unwrap_or_else(|| "[]".into());
    let res = sqlx::query(
        "INSERT INTO core_knowledgearticle (title, content, tags, author_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(p.get("title").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("content").and_then(Value::as_str).unwrap_or(""))
    .bind(&tags)
    .bind(safe_fk_id(p.get("author").unwrap_or(&Value::Null)).or_else(|| safe_fk_id(p.get("author_id").unwrap_or(&Value::Null))))
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => get_knowledge(State(state), _c, Path(r.last_insert_rowid())).await,
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_knowledge(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_knowledgearticle WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    for (field, col) in [
        ("title", "title"),
        ("content", "content"),
        ("tags", "tags"),
        ("author_id", "author_id"),
    ] {
        if let Some(v) = p.get(field) {
            let val = if col == "tags" {
                if v.is_string() { v.as_str().unwrap_or("[]").to_string() } else { v.to_string() }
            } else if col == "author_id" {
                match safe_fk_id(v) {
                    Some(n) => n.to_string(),
                    None => continue,
                }
            } else {
                v.as_str().unwrap_or_default().to_string()
            };
            let _ = sqlx::query(&format!(
                "UPDATE core_knowledgearticle SET {col} = ?, updated_at = ? WHERE id = ?"
            ))
            .bind(val)
            .bind(now_dt())
            .bind(id)
            .execute(&state.pool)
            .await;
        }
    }
    get_knowledge(State(state), _c, Path(id)).await
}

async fn delete_knowledge(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<i64>,
) -> Response {
    if !is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_knowledgearticle WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let _ = sqlx::query("UPDATE core_knowledgearticle SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(now_dt())
        .bind(id)
        .execute(&state.pool)
        .await;
    axum::Json(json!({ "success": true })).into_response()
}

// ─── Operations engine ────────────────────────────────────────────────────────

fn operation_presets() -> Vec<Value> {
    vec![
    json!({"id": "BULK_REASSIGN_ASSETS", "name": "Fleet Reassignment",
        "description": "Bulk transfer custody of multiple hardware assets to an employee or return to unassigned pool.",
        "category": "Assets", "icon": "Users", "recommended_async": false}),
    json!({"id": "BULK_RELOCATE_ASSETS", "name": "Bulk Fleet Relocation",
        "description": "Move a batch of physical assets to a new campus, building, room, or rack cabinet.",
        "category": "Assets", "icon": "MapPin", "recommended_async": false}),
    json!({"id": "BULK_STATUS_CHANGE", "name": "Bulk Status Transition",
        "description": "Update lifecycle states (Active, In Repair, Reserved, Retired) across selected hardware assets.",
        "category": "Assets", "icon": "Tag", "recommended_async": false}),
    json!({"id": "BULK_RESTOCK", "name": "Inventory Restock Batch",
        "description": "Add quantities to low-stock spare parts, cables, or consumables in one operation.",
        "category": "Inventory", "icon": "Boxes", "recommended_async": false}),
    json!({"id": "DIAGNOSTIC_SWEEP", "name": "System & Fleet Diagnostic Sweep",
        "description": "Audit hardware health, unassigned devices, low-stock alerts, and network infrastructure status.",
        "category": "Diagnostics", "icon": "Activity", "recommended_async": true}),
    ]
}

async fn op_presets(_s: State<AppState>, _c: Claims) -> Response {
    axum::Json(Value::Array(operation_presets())).into_response()
}

async fn op_logs(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_operationlog ORDER BY timestamp DESC LIMIT 100")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(|r| {
        let mut v = row_to_json(r);
        alias_fk_keys(&mut v);
        v
    }).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn op_history(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_operationlog ORDER BY timestamp DESC LIMIT 50")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(|r| {
        let mut v = row_to_json(r);
        alias_fk_keys(&mut v);
        v
    }).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn op_jobs_list(State(state): State<AppState>, _c: Claims) -> Response {
    let jobs = state.op_jobs.lock().unwrap();
    let mut list: Vec<Value> = jobs.values().map(|j| j.to_json()).collect();
    drop(jobs);
    list.sort_by(|a, b| {
        b["created_at"].as_str().unwrap_or("").cmp(a["created_at"].as_str().unwrap_or(""))
    });
    list.truncate(50);
    axum::Json(Value::Array(list)).into_response()
}

async fn op_job_get(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<String>,
) -> Response {
    match state.op_jobs.lock().unwrap().get(&id) {
        Some(j) => axum::Json(j.to_json()).into_response(),
        None => err(StatusCode::NOT_FOUND, &format!("Operation job {id} not found")),
    }
}

// ─── Bulk operation runners (port of operations_engine.py) ────────────────────

async fn run_bulk_reassign(pool: &sqlx::SqlitePool, asset_ids: &[i64], assignee_id: Option<i64>, notes: &str) -> Value {
    let emp_name: Option<String> = match assignee_id {
        Some(eid) => sqlx::query_scalar::<_, String>(
            "SELECT name FROM core_employee WHERE id = ? AND is_active = 1",
        )
        .bind(eid)
        .fetch_optional(pool)
        .await
        .unwrap_or(None),
        None => None,
    };
    let mut updated = 0i64;
    for &aid in asset_ids {
        let asset = sqlx::query("SELECT id FROM core_asset WHERE id = ? AND is_active = 1")
            .bind(aid)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
        if asset.is_none() {
            continue;
        }
        let _ = sqlx::query("UPDATE core_asset SET assigned_to_id = ?, updated_at = ? WHERE id = ?")
            .bind(assignee_id)
            .bind(now_dt())
            .bind(aid)
            .execute(pool)
            .await;
        let desc = format!(
            "Bulk Reassigned to {}. Notes: {}",
            emp_name.clone().unwrap_or_else(|| "Unassigned".into()),
            notes
        );
        let _ = sqlx::query(
            "INSERT INTO core_assethistory (asset_id, event_type, description, timestamp)
             VALUES (?, 'REASSIGNMENT', ?, ?)",
        )
        .bind(aid)
        .bind(desc.trim())
        .bind(now_dt())
        .execute(pool)
        .await;
        updated += 1;
    }
    log_operation(
        pool,
        "BULK_REASSIGN",
        "Asset",
        &format!("count:{updated}"),
        json!({"asset_ids": asset_ids, "assignee_id": assignee_id, "assignee_name": emp_name, "notes": notes}),
    )
    .await;
    json!({
        "success": true,
        "updated_count": updated,
        "assignee": emp_name.unwrap_or_else(|| "Unassigned".into()),
    })
}

async fn run_bulk_relocate(pool: &sqlx::SqlitePool, asset_ids: &[i64], location_id: Option<i64>, notes: &str) -> Value {
    let loc_name: Option<String> = match location_id {
        Some(lid) => sqlx::query_scalar::<_, String>(
            "SELECT name FROM core_location WHERE id = ? AND is_active = 1",
        )
        .bind(lid)
        .fetch_optional(pool)
        .await
        .unwrap_or(None),
        None => None,
    };
    let mut updated = 0i64;
    for &aid in asset_ids {
        let asset = sqlx::query("SELECT id FROM core_asset WHERE id = ? AND is_active = 1")
            .bind(aid)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
        if asset.is_none() {
            continue;
        }
        let _ = sqlx::query("UPDATE core_asset SET location_id = ?, updated_at = ? WHERE id = ?")
            .bind(location_id)
            .bind(now_dt())
            .bind(aid)
            .execute(pool)
            .await;
        let desc = format!(
            "Bulk Relocated to {}. Notes: {}",
            loc_name.clone().unwrap_or_else(|| "No Location".into()),
            notes
        );
        let _ = sqlx::query(
            "INSERT INTO core_assethistory (asset_id, event_type, description, timestamp)
             VALUES (?, 'RELOCATION', ?, ?)",
        )
        .bind(aid)
        .bind(desc.trim())
        .bind(now_dt())
        .execute(pool)
        .await;
        updated += 1;
    }
    log_operation(
        pool,
        "BULK_RELOCATE",
        "Asset",
        &format!("count:{updated}"),
        json!({"asset_ids": asset_ids, "location_id": location_id, "location_name": loc_name, "notes": notes}),
    )
    .await;
    json!({
        "success": true,
        "updated_count": updated,
        "location": loc_name.unwrap_or_else(|| "Unassigned".into()),
    })
}

async fn run_bulk_status_change(pool: &sqlx::SqlitePool, asset_ids: &[i64], new_status: &str, reason: &str) -> Value {
    let mut updated = 0i64;
    for &aid in asset_ids {
        let asset = sqlx::query("SELECT id FROM core_asset WHERE id = ? AND is_active = 1")
            .bind(aid)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
        if asset.is_none() {
            continue;
        }
        let _ = sqlx::query("UPDATE core_asset SET status = ?, updated_at = ? WHERE id = ?")
            .bind(new_status)
            .bind(now_dt())
            .bind(aid)
            .execute(pool)
            .await;
        let desc = format!("Bulk Status updated to {new_status}. Reason: {reason}").trim().to_string();
        let _ = sqlx::query(
            "INSERT INTO core_assethistory (asset_id, event_type, description, timestamp)
             VALUES (?, 'STATUS_CHANGE', ?, ?)",
        )
        .bind(aid)
        .bind(&desc)
        .bind(now_dt())
        .execute(pool)
        .await;
        updated += 1;
    }
    log_operation(
        pool,
        "BULK_STATUS_CHANGE",
        "Asset",
        &format!("count:{updated}"),
        json!({"asset_ids": asset_ids, "new_status": new_status, "reason": reason}),
    )
    .await;
    json!({"success": true, "updated_count": updated, "new_status": new_status})
}

async fn run_bulk_restock(pool: &sqlx::SqlitePool, item_ids: &[i64], quantity: i64, notes: &str) -> Value {
    let mut updated = 0i64;
    for &iid in item_ids {
        let item = sqlx::query("SELECT id, quantity FROM core_inventoryitem WHERE id = ? AND is_active = 1")
            .bind(iid)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
        if let Some(it) = item {
            let q: i64 = it.try_get("quantity").unwrap_or(0);
            let _ = sqlx::query("UPDATE core_inventoryitem SET quantity = ?, updated_at = ? WHERE id = ?")
                .bind(q + quantity)
                .bind(now_dt())
                .bind(iid)
                .execute(pool)
                .await;
            updated += 1;
        }
    }
    log_operation(
        pool,
        "BULK_RESTOCK",
        "InventoryItem",
        &format!("count:{updated}"),
        json!({"item_ids": item_ids, "quantity_added": quantity, "notes": notes}),
    )
    .await;
    json!({"success": true, "updated_count": updated, "quantity_added": quantity})
}

async fn run_diagnostic_sweep(pool: &sqlx::SqlitePool) -> Value {
    let total_assets = count(pool, "SELECT COUNT(*) FROM core_asset WHERE is_active = 1").await;
    let unassigned = count(
        pool,
        "SELECT COUNT(*) FROM core_asset WHERE is_active = 1 AND assigned_to_id IS NULL",
    )
    .await;
    let active_assets = count(
        pool,
        "SELECT COUNT(*) FROM core_asset WHERE is_active = 1 AND status = 'ACTIVE'",
    )
    .await;
    let total_items = count(
        pool,
        "SELECT COUNT(*) FROM core_inventoryitem WHERE is_active = 1",
    )
    .await;
    let low_stock = count(
        pool,
        "SELECT COUNT(*) FROM core_inventoryitem WHERE is_active = 1 AND quantity <= 5",
    )
    .await;
    let total_devices = count(
        pool,
        "SELECT COUNT(*) FROM core_networkdevice WHERE is_active = 1",
    )
    .await;
    let staged = count(
        pool,
        "SELECT COUNT(*) FROM core_networkdevice WHERE is_active = 1 AND is_staged = 1",
    )
    .await;
    let summary = json!({
        "assets": {"total": total_assets, "active": active_assets, "unassigned": unassigned},
        "inventory": {"total": total_items, "low_stock": low_stock},
        "network": {"total": total_devices, "staged": staged},
        "sweep_timestamp": chrono::Utc::now().to_rfc3339(),
    });
    log_operation(pool, "DIAGNOSTIC_SWEEP", "System", "fleet_health", summary.clone()).await;
    summary
}

fn ids_from(v: Option<&Value>) -> Vec<i64> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

async fn op_execute(
    State(state): State<AppState>,
    _c: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    let op_type = pick(&p, &["operation_type", "operationType"])
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let target_ids = ids_from(pick(&p, &["target_ids", "targetIds"]));
    let params = p.get("params").cloned().unwrap_or_else(|| json!({}));
    let is_async = pick(&p, &["is_async", "isAsync"])
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if is_async || target_ids.len() > 25 || op_type == "DIAGNOSTIC_SWEEP" {
        let job_id = format!("op-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let job = OperationJob {
            job_id: job_id.clone(),
            op_type: op_type.clone(),
            status: "RUNNING".into(),
            progress_percent: 0,
            total_items: target_ids.len().max(1) as i64,
            processed_items: 0,
            message: format!("Starting operation {op_type}..."),
            details: json!({}),
            error: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
        };
        state.op_jobs.lock().unwrap().insert(job_id.clone(), job);

        // Spawn background worker
        let pool = state.pool.clone();
        let jobs = state.op_jobs.clone();
        let jid = job_id.clone();
        let op = op_type.clone();
        let tids = target_ids.clone();
        let prm = params.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let result = match op.as_str() {
                "BULK_REASSIGN_ASSETS" => {
                    let aid = safe_fk_id(pick(&prm, &["assigneeId", "assignee_id"]).unwrap_or(&Value::Null));
                    let notes = prm.get("notes").and_then(Value::as_str).unwrap_or("");
                    run_bulk_reassign(&pool, &tids, aid, notes).await
                }
                "BULK_RELOCATE_ASSETS" => {
                    let lid = safe_fk_id(pick(&prm, &["locationId", "location_id"]).unwrap_or(&Value::Null));
                    let notes = prm.get("notes").and_then(Value::as_str).unwrap_or("");
                    run_bulk_relocate(&pool, &tids, lid, notes).await
                }
                "BULK_STATUS_CHANGE" => {
                    let st = prm
                        .get("status")
                        .or_else(|| prm.get("new_status"))
                        .and_then(Value::as_str)
                        .unwrap_or("ACTIVE");
                    let reason = prm.get("reason").and_then(Value::as_str).unwrap_or("");
                    run_bulk_status_change(&pool, &tids, st, reason).await
                }
                "BULK_RESTOCK" => {
                    let qty = prm.get("quantity").and_then(Value::as_i64).unwrap_or(10);
                    let notes = prm.get("notes").and_then(Value::as_str).unwrap_or("");
                    run_bulk_restock(&pool, &tids, qty, notes).await
                }
                "DIAGNOSTIC_SWEEP" => run_diagnostic_sweep(&pool).await,
                _ => json!({"success": true, "message": format!("Operation {op} executed")}),
            };
            if let Some(j) = jobs.lock().unwrap().get_mut(&jid) {
                j.status = "COMPLETED".into();
                j.progress_percent = 100;
                j.completed_at = Some(chrono::Utc::now().to_rfc3339());
                j.details = result;
                j.message = format!("Operation {op} completed successfully.");
            }
        });

        return axum::Json(json!({
            "success": true,
            "job_id": job_id,
            "status": "RUNNING",
            "is_async": true,
            "message": format!("Operation {op_type} started in background."),
        }))
        .into_response();
    }

    // Synchronous execution
    let result = match op_type.as_str() {
        "BULK_REASSIGN_ASSETS" => {
            let aid = safe_fk_id(pick(&params, &["assigneeId", "assignee_id"]).unwrap_or(&Value::Null));
            let notes = params.get("notes").and_then(Value::as_str).unwrap_or("");
            run_bulk_reassign(&state.pool, &target_ids, aid, notes).await
        }
        "BULK_RELOCATE_ASSETS" => {
            let lid = safe_fk_id(pick(&params, &["locationId", "location_id"]).unwrap_or(&Value::Null));
            let notes = params.get("notes").and_then(Value::as_str).unwrap_or("");
            run_bulk_relocate(&state.pool, &target_ids, lid, notes).await
        }
        "BULK_STATUS_CHANGE" => {
            let st = params
                .get("status")
                .or_else(|| params.get("new_status"))
                .and_then(Value::as_str)
                .unwrap_or("ACTIVE");
            let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
            run_bulk_status_change(&state.pool, &target_ids, st, reason).await
        }
        "BULK_RESTOCK" => {
            let qty = params.get("quantity").and_then(Value::as_i64).unwrap_or(10);
            let notes = params.get("notes").and_then(Value::as_str).unwrap_or("");
            run_bulk_restock(&state.pool, &target_ids, qty, notes).await
        }
        "DIAGNOSTIC_SWEEP" => run_diagnostic_sweep(&state.pool).await,
        _ => json!({"success": true, "message": format!("Custom operation {op_type} executed")}),
    };

    axum::Json(json!({
        "success": true,
        "is_async": false,
        "result": result,
        "message": format!("Operation {op_type} completed successfully."),
    }))
    .into_response()
}

// ─── Misc stubs ───────────────────────────────────────────────────────────────

async fn cache_invalidate(_s: State<AppState>, _c: Claims) -> Response {
    axum::Json(json!({"success": true})).into_response()
}

async fn sidebar_badges(State(state): State<AppState>, _c: Claims) -> Response {
    let open = count(
        &state.pool,
        "SELECT COUNT(*) FROM core_ticket WHERE is_active = 1 AND status IN ('NEW','OPEN')",
    )
    .await;
    let low = count(
        &state.pool,
        "SELECT COUNT(*) FROM core_inventoryitem WHERE is_active = 1 AND quantity <= 5",
    )
    .await;
    axum::Json(json!({"tickets": open, "alerts": low})).into_response()
}

async fn kpis(State(state): State<AppState>, _c: Claims) -> Response {
    let pool = &state.pool;
    let total_assets = count(pool, "SELECT COUNT(*) FROM core_asset WHERE is_active = 1").await;
    let total_inv = count(pool, "SELECT COUNT(*) FROM core_inventoryitem WHERE is_active = 1").await;
    let total_tickets = count(pool, "SELECT COUNT(*) FROM core_ticket WHERE is_active = 1").await;
    let resolved = count(
        pool,
        "SELECT COUNT(*) FROM core_ticket WHERE is_active = 1 AND status IN ('RESOLVED','CLOSED')",
    )
    .await;
    let active_repairs = count(
        pool,
        "SELECT COUNT(*) FROM core_repair WHERE is_active = 1 AND status IN ('SCHEDULED','IN_PROGRESS')",
    )
    .await;
    let sla = if total_tickets > 0 {
        ((resolved as f64 / total_tickets as f64) * 1000.0).round() / 10.0
    } else {
        100.0
    };
    axum::Json(json!({
        "totalAssetValue": total_assets as f64 * 1200.0,
        "monthlyMaintenance": active_repairs as f64 * 250.0,
        "slaResolutionRate": sla,
        "inventoryItems": total_inv,
    }))
    .into_response()
}

async fn reports_stub(_s: State<AppState>, _c: Claims) -> Response {
    axum::Json(json!({"data": []})).into_response()
}

async fn timeline(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_operationlog ORDER BY timestamp DESC LIMIT 50")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut v = row_to_json(r);
            // rename snake -> camel for this endpoint's shape
            let obj = v.as_object_mut().unwrap();
            if let Some(rt) = obj.remove("resource_type") {
                obj.insert("resourceType".into(), rt);
            }
            if let Some(ri) = obj.remove("resource_id") {
                obj.insert("resourceId".into(), ri);
            }
            if let Some(pb) = obj.remove("performed_by_id") {
                obj.insert("performedBy".into(), pb);
            }
            v
        })
        .collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn history_stub(_s: State<AppState>, _c: Claims) -> Response {
    axum::Json(json!([])).into_response()
}

async fn ai_ask(_s: State<AppState>, _c: Claims, axum::Json(_p): axum::Json<Value>) -> Response {
    axum::Json(json!({"response": "AI Assistant is offline."})).into_response()
}

// ─── RBAC matrix ──────────────────────────────────────────────────────────────

const ROLES: &[&str] = &["SUPER_ADMIN", "HOD", "TECHNICIAN", "EMPLOYEE", "STUDENT"];
const MODULES: &[&str] = &[
    "assets", "inventory", "tickets", "repairs", "network", "locations", "employees",
    "reports", "settings",
];

// role -> module -> (read, write, delete, approve)
fn default_perm(role: &str, module: &str) -> (bool, bool, bool, bool) {
    use std::collections::HashMap;
    let mut m: HashMap<(&str, &str), (bool, bool, bool, bool)> = HashMap::new();
    let all = (true, true, true, true);
    for &mod_ in MODULES {
        m.insert(("SUPER_ADMIN", mod_), all);
        m.insert(("HOD", mod_), match mod_ {
            "assets" => (true, true, false, true),
            "inventory" => (true, false, false, true),
            "tickets" => (true, true, false, true),
            "repairs" => (true, false, false, true),
            "employees" => (true, false, false, true),
            "reports" => (true, false, false, true),
            "settings" => (false, false, false, false),
            _ => (true, false, false, false),
        });
        m.insert(("TECHNICIAN", mod_), match mod_ {
            "assets" | "inventory" | "tickets" | "repairs" | "network" | "locations" => {
                (true, true, false, false)
            }
            "employees" | "reports" => (true, false, false, false),
            _ => (false, false, false, false),
        });
        m.insert(("EMPLOYEE", mod_), match mod_ {
            "assets" | "locations" | "employees" => (true, false, false, false),
            "tickets" => (true, true, false, false),
            _ => (false, false, false, false),
        });
        m.insert(("STUDENT", mod_), if mod_ == "tickets" {
            (true, true, false, false)
        } else {
            (false, false, false, false)
        });
    }
    m.get(&(role, module)).copied().unwrap_or((false, false, false, false))
}

async fn get_permissions(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT role, module, can_read, can_write, can_delete, can_approve FROM core_rolepermission")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let mut db: HashMap<(String, String), (bool, bool, bool, bool)> = HashMap::new();
    for r in &rows {
        db.insert(
            (
                r.try_get::<String, _>("role").unwrap_or_default(),
                r.try_get::<String, _>("module").unwrap_or_default(),
            ),
            (
                r.try_get::<bool, _>("can_read").unwrap_or(false),
                r.try_get::<bool, _>("can_write").unwrap_or(false),
                r.try_get::<bool, _>("can_delete").unwrap_or(false),
                r.try_get::<bool, _>("can_approve").unwrap_or(false),
            ),
        );
    }
    let mut matrix = Vec::new();
    for role in ROLES {
        for module in MODULES {
            let (cr, cw, cd, ca) = db
                .get(&((*role).to_string(), (*module).to_string()))
                .copied()
                .unwrap_or_else(|| default_perm(role, module));
            matrix.push(json!({
                "role": role,
                "module": module,
                "can_read": cr,
                "can_write": cw,
                "can_delete": cd,
                "can_approve": ca,
            }));
        }
    }
    axum::Json(json!({"matrix": matrix, "roles": ROLES, "modules": MODULES}))
        .into_response()
}

async fn update_permissions(
    State(state): State<AppState>,
    claims: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    if !is_super_admin(&claims) {
        return crate::auth::forbidden();
    }
    let items = p.get("permissions").and_then(Value::as_array).cloned().unwrap_or_default();
    for item in items {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "SUPER_ADMIN" {
            continue;
        }
        let module = item.get("module").and_then(Value::as_str).unwrap_or("");
        let cr = item.get("can_read").and_then(Value::as_bool).unwrap_or(false);
        let cw = item.get("can_write").and_then(Value::as_bool).unwrap_or(false);
        let cd = item.get("can_delete").and_then(Value::as_bool).unwrap_or(false);
        let ca = item.get("can_approve").and_then(Value::as_bool).unwrap_or(false);
        // update_or_create on (role, module) unique pair
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM core_rolepermission WHERE role = ? AND module = ?",
        )
        .bind(role)
        .bind(module)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
        if let Some(pid) = exists {
            let _ = sqlx::query(
                "UPDATE core_rolepermission SET can_read=?, can_write=?, can_delete=?, can_approve=? WHERE id=?",
            )
            .bind(cr as i64)
            .bind(cw as i64)
            .bind(cd as i64)
            .bind(ca as i64)
            .bind(pid)
            .execute(&state.pool)
            .await;
        } else {
            let _ = sqlx::query(
                "INSERT INTO core_rolepermission (role, module, can_read, can_write, can_delete, can_approve)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(role)
            .bind(module)
            .bind(cr as i64)
            .bind(cw as i64)
            .bind(cd as i64)
            .bind(ca as i64)
            .execute(&state.pool)
            .await;
        }
    }
    axum::Json(json!({"success": true, "message": "Permissions matrix updated successfully"}))
        .into_response()
}

// ─── User provisioning ────────────────────────────────────────────────────────

fn user_detail(row: &sqlx::sqlite::SqliteRow) -> Value {
    let is_super: bool = row.try_get("is_superuser").unwrap_or(false);
    let username: String = row.try_get("username").unwrap_or_default();
    let first: String = row.try_get("first_name").unwrap_or_default();
    let last: String = row.try_get("last_name").unwrap_or_default();
    let full = format!("{first} {last}").trim().to_string();
    json!({
        "id": row.try_get::<i64, _>("id").unwrap_or(0),
        "username": username,
        "email": row.try_get::<String, _>("email").unwrap_or_default(),
        "name": if full.is_empty() { username } else { full },
        "role": if is_super { "SUPER_ADMIN".to_string() } else { row.try_get::<String, _>("emp_role").unwrap_or_else(|_| "EMPLOYEE".into()) },
        "department": row.try_get::<Option<String>, _>("dept_name").unwrap_or(None),
        "department_id": row.try_get::<Option<i64>, _>("dept_id").unwrap_or(None),
        "is_active": row.try_get::<bool, _>("is_active").unwrap_or(true),
        "date_joined": row.try_get::<String, _>("date_joined").unwrap_or_default(),
    })
}

const USER_SELECT: &str = "SELECT u.id, u.username, u.email, u.first_name, u.last_name,
        u.is_superuser, u.is_active, u.date_joined,
        e.role AS emp_role, e.name AS emp_name,
        d.name AS dept_name, d.id AS dept_id
     FROM auth_user u
     LEFT JOIN core_employee e ON e.user_id = u.id
     LEFT JOIN core_department d ON d.id = e.department_fk_id";

async fn list_users(State(state): State<AppState>, claims: Claims) -> Response {
    if !is_super_admin(&claims) {
        return crate::auth::forbidden();
    }
    let rows = sqlx::query(&format!("{USER_SELECT} ORDER BY u.date_joined DESC"))
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(|r| {
        let mut v = user_detail(r);
        // prefer employee profile name when present
        if let Some(n) = r.try_get::<Option<String>, _>("emp_name").unwrap_or(None) {
            if !n.is_empty() {
                v["name"] = json!(n);
            }
        }
        // role: superuser wins, else employee role (normalize ADMIN)
        let is_super: bool = r.try_get("is_superuser").unwrap_or(false);
        if !is_super {
            let role: String = r.try_get("emp_role").unwrap_or_else(|_| "EMPLOYEE".into());
            v["role"] = json!(if role == "ADMIN" { "SUPER_ADMIN" } else { role.as_str() });
        }
        v
    }).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn create_user(
    State(state): State<AppState>,
    claims: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    if !is_super_admin(&claims) {
        return crate::auth::forbidden();
    }
    let username = p.get("username").and_then(Value::as_str).unwrap_or("");
    let email = p.get("email").and_then(Value::as_str).unwrap_or("");
    let password = p.get("password").and_then(Value::as_str).unwrap_or("");
    let name = p.get("name").and_then(Value::as_str).unwrap_or("");
    let role = p.get("role").and_then(Value::as_str).unwrap_or("EMPLOYEE");

    let taken_u: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM auth_user WHERE LOWER(username) = LOWER(?) LIMIT 1",
    )
    .bind(username)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if taken_u.is_some() {
        return err(StatusCode::BAD_REQUEST, &format!("Username '{username}' is already taken."));
    }
    let taken_e: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM auth_user WHERE LOWER(email) = LOWER(?) LIMIT 1",
    )
    .bind(email)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if taken_e.is_some() {
        return err(StatusCode::BAD_REQUEST, &format!("Email '{email}' is already registered."));
    }

    let is_super = role == "SUPER_ADMIN";
    let (first, last) = {
        let parts: Vec<&str> = name.split_whitespace().collect();
        (parts.first().copied().unwrap_or("").to_string(), parts[1..].join(" "))
    };
    let now = now_dt();
    let hash = hash_password(password);
    let res = sqlx::query(
        "INSERT INTO auth_user (password, last_login, is_superuser, username, last_name, email,
            is_staff, is_active, date_joined, first_name)
         VALUES (?, NULL, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(&hash)
    .bind(is_super as i64)
    .bind(username)
    .bind(&last)
    .bind(email)
    .bind(is_super as i64)
    .bind(&now)
    .bind(&first)
    .execute(&state.pool)
    .await;
    let Ok(r) = res else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create user");
    };
    let uid = r.last_insert_rowid();

    // department
    let dept_id = pick(&p, &["department_id", "departmentId"]).and_then(safe_fk_id);
    let dept_name: Option<String> = match dept_id {
        Some(did) => sqlx::query_scalar::<_, String>(
            "SELECT name FROM core_department WHERE id = ?",
        )
        .bind(did)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None),
        None => p.get("department").and_then(Value::as_str).map(str::to_string),
    };

    let emp_exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_employee WHERE user_id = ?",
    )
    .bind(uid)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if let Some(eid) = emp_exists {
        let _ = sqlx::query(
            "UPDATE core_employee SET name=?, email=?, role=?, department=?, department_fk_id=?, updated_at=? WHERE id=?",
        )
        .bind(if name.is_empty() { username } else { name })
        .bind(email)
        .bind(role)
        .bind(&dept_name)
        .bind(dept_id)
        .bind(now_dt())
        .bind(eid)
        .execute(&state.pool)
        .await;
    } else {
        let loc_id = pick(&p, &["location_id", "locationId"]).and_then(safe_fk_id);
        let _ = sqlx::query(
            "INSERT INTO core_employee (name, email, department, role, user_id, location_id, department_fk_id, is_active, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
        )
        .bind(if name.is_empty() { username } else { name })
        .bind(email)
        .bind(&dept_name)
        .bind(role)
        .bind(uid)
        .bind(loc_id)
        .bind(dept_id)
        .bind(now_dt())
        .bind(now_dt())
        .execute(&state.pool)
        .await;
    }

    axum::Json(json!({
        "id": uid,
        "username": username,
        "email": email,
        "name": name,
        "role": role,
        "department": dept_name,
        "department_id": dept_id,
        "is_active": true,
        "date_joined": now,
    }))
    .into_response()
}

async fn update_user(
    State(state): State<AppState>,
    claims: Claims,
    Path(user_id): Path<i64>,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    if !is_super_admin(&claims) {
        return crate::auth::forbidden();
    }
    let user = sqlx::query("SELECT * FROM auth_user WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(u) = user else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let cur_email: String = u.try_get("email").unwrap_or_default();
    let is_superuser: bool = u.try_get("is_superuser").unwrap_or(false);

    // email uniqueness
    if let Some(new_email) = p.get("email").and_then(Value::as_str) {
        if !new_email.eq_ignore_ascii_case(&cur_email) {
            let dup: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM auth_user WHERE LOWER(email) = LOWER(?) AND id != ? LIMIT 1",
            )
            .bind(new_email)
            .bind(user_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
            if dup.is_some() {
                return err(StatusCode::BAD_REQUEST, &format!("Email '{new_email}' already exists."));
            }
        }
    }

    // role -> superuser flags
    let mut new_super = is_superuser;
    if let Some(role) = p.get("role").and_then(Value::as_str) {
        if role == "SUPER_ADMIN" {
            new_super = true;
        } else if is_superuser {
            // prevent downgrading last active superadmin (self)
            let super_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM auth_user WHERE is_superuser = 1 AND is_active = 1",
            )
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);
            let is_active: bool = u.try_get("is_active").unwrap_or(true);
            let _ = is_active;
            if super_count <= 1 && user_id == claims.user_id {
                return err(
                    StatusCode::BAD_REQUEST,
                    "Cannot revoke Super Admin role from the last active Super Admin.",
                );
            }
            new_super = false;
        }
    }

    let email_v = p.get("email").and_then(Value::as_str).unwrap_or(&cur_email);
    let is_active_v = p
        .get("is_active")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| u.try_get::<bool, _>("is_active").unwrap_or(true));
    let _ = sqlx::query(
        "UPDATE auth_user SET email=?, is_active=?, is_superuser=?, is_staff=? WHERE id=?",
    )
    .bind(email_v)
    .bind(is_active_v as i64)
    .bind(new_super as i64)
    .bind(new_super as i64)
    .bind(user_id)
    .execute(&state.pool)
    .await;
    if let Some(pw) = p.get("password").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let _ = sqlx::query("UPDATE auth_user SET password=? WHERE id=?")
            .bind(hash_password(pw))
            .bind(user_id)
            .execute(&state.pool)
            .await;
    }
    if let Some(name) = p.get("name").and_then(Value::as_str) {
        let parts: Vec<&str> = name.split_whitespace().collect();
        let _ = sqlx::query("UPDATE auth_user SET first_name=?, last_name=? WHERE id=?")
            .bind(parts.first().copied().unwrap_or(""))
            .bind(parts[1..].join(" "))
            .bind(user_id)
            .execute(&state.pool)
            .await;
    }

    // employee profile sync
    let emp = sqlx::query("SELECT id FROM core_employee WHERE user_id = ?")
        .bind(user_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let dept_id = if p.get("department_id").is_some() || p.get("departmentId").is_some() {
        pick(&p, &["department_id", "departmentId"]).and_then(safe_fk_id)
    } else {
        None
    };
    let dept_explicit = p.get("department_id").is_some() || p.get("departmentId").is_some();
    let dept_name: Option<String> = if dept_explicit {
        match dept_id {
            Some(did) => sqlx::query_scalar::<_, String>(
                "SELECT name FROM core_department WHERE id = ?",
            )
            .bind(did)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None),
            None => Some(String::new()),
        }
    } else {
        p.get("department").and_then(Value::as_str).map(str::to_string)
    };
    let role_v = p.get("role").and_then(Value::as_str);
    let name_v = p.get("name").and_then(Value::as_str);

    if let Some(e) = emp {
        let eid: i64 = e.try_get("id").unwrap_or(0);
        let _ = sqlx::query(
            "UPDATE core_employee SET
                name = COALESCE(?, name),
                role = COALESCE(?, role),
                department = CASE WHEN ? THEN ? ELSE department END,
                department_fk_id = CASE WHEN ? THEN ? ELSE department_fk_id END,
                updated_at = ?
             WHERE id = ?",
        )
        .bind(name_v)
        .bind(role_v)
        .bind(dept_name.is_some() || dept_explicit)
        .bind(dept_name.clone().unwrap_or_default())
        .bind(dept_explicit)
        .bind(dept_id)
        .bind(now_dt())
        .bind(eid)
        .execute(&state.pool)
        .await;
    } else {
        let username: String = u.try_get("username").unwrap_or_default();
        let _ = sqlx::query(
            "INSERT INTO core_employee (name, email, department, role, user_id, is_active, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, 1, ?, ?)",
        )
        .bind(name_v.unwrap_or(&username))
        .bind(email_v)
        .bind(dept_name.clone().unwrap_or_default())
        .bind(role_v.unwrap_or("EMPLOYEE"))
        .bind(user_id)
        .bind(now_dt())
        .bind(now_dt())
        .execute(&state.pool)
        .await;
    }

    // return fresh detail
    let row = sqlx::query(&format!("{USER_SELECT} WHERE u.id = ?"))
        .bind(user_id)
        .fetch_one(&state.pool)
        .await;
    match row {
        Ok(r) => axum::Json(user_detail(&r)).into_response(),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "update failed"),
    }
}

// ─── Departments ──────────────────────────────────────────────────────────────

async fn list_departments(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query(
        "SELECT d.id, d.name, d.code, d.description, u.first_name, u.last_name, u.username
         FROM core_department d
         LEFT JOIN auth_user u ON u.id = d.hod_id
         WHERE d.is_active = 1 ORDER BY d.id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let hod_name = r
                .try_get::<Option<String>, _>("username")
                .unwrap_or(None)
                .map(|u| {
                    let f: String = r.try_get("first_name").unwrap_or_default();
                    let l: String = r.try_get("last_name").unwrap_or_default();
                    let full = format!("{f} {l}").trim().to_string();
                    if full.is_empty() { u } else { full }
                });
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or(0),
                "name": r.try_get::<String, _>("name").unwrap_or_default(),
                "code": r.try_get::<String, _>("code").unwrap_or_default(),
                "description": r.try_get::<Option<String>, _>("description").unwrap_or(None),
                "hod_name": hod_name,
            })
        })
        .collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn create_department(
    State(state): State<AppState>,
    claims: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    if !is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let name = p.get("name").and_then(Value::as_str).unwrap_or("");
    let code = p.get("code").and_then(Value::as_str).unwrap_or("").to_uppercase();
    let desc = p.get("description").and_then(Value::as_str);
    let hod_id = pick(&p, &["hod_id", "hodId"]).and_then(safe_fk_id);
    let loc_id = pick(&p, &["location_id", "locationId"]).and_then(safe_fk_id);

    let dup_code: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_department WHERE LOWER(code) = LOWER(?) AND is_active = 1 LIMIT 1",
    )
    .bind(&code)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if dup_code.is_some() {
        return err(StatusCode::BAD_REQUEST, &format!("Department code '{code}' already exists."));
    }
    let dup_name: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_department WHERE LOWER(name) = LOWER(?) AND is_active = 1 LIMIT 1",
    )
    .bind(name)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if dup_name.is_some() {
        return err(StatusCode::BAD_REQUEST, &format!("Department name '{name}' already exists."));
    }

    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_department (name, code, description, hod_id, location_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(name)
    .bind(&code)
    .bind(desc)
    .bind(hod_id)
    .bind(loc_id)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let did = r.last_insert_rowid();
            let hod_name = match hod_id {
                Some(h) => sqlx::query(
                    "SELECT first_name, last_name, username FROM auth_user WHERE id = ?",
                )
                .bind(h)
                .fetch_optional(&state.pool)
                .await
                .unwrap_or(None)
                .map(|u| {
                    let f: String = u.try_get("first_name").unwrap_or_default();
                    let l: String = u.try_get("last_name").unwrap_or_default();
                    let full = format!("{f} {l}").trim().to_string();
                    if full.is_empty() {
                        u.try_get::<String, _>("username").unwrap_or_default()
                    } else {
                        full
                    }
                }),
                None => None,
            };
            axum::Json(json!({
                "id": did,
                "name": name,
                "code": code,
                "description": desc,
                "hod_name": hod_name,
            }))
            .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

// ─── Database status / backups ────────────────────────────────────────────────

async fn db_status(State(state): State<AppState>, claims: Claims) -> Response {
    if !is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let integrity = crate::backups::check_database_integrity(&state.pool).await;
    let db = crate::backups::db_path_pub();
    let size_mb = std::fs::metadata(&db)
        .map(|m| (m.len() as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0)
        .unwrap_or(0.0);
    axum::Json(json!({
        "is_healthy": integrity["is_healthy"],
        "size_mb": size_mb,
        "total_tables": integrity["total_tables"],
        "table_counts": integrity["table_counts"],
        "errors": integrity["errors"],
        "db_path": db.file_name().unwrap_or_default().to_string_lossy(),
    }))
    .into_response()
}

async fn list_backups(State(_state): State<AppState>, claims: Claims) -> Response {
    if !is_admin(&claims) {
        return crate::auth::forbidden();
    }
    axum::Json(Value::Array(crate::backups::list_backups())).into_response()
}

async fn create_backup(
    State(_state): State<AppState>,
    claims: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    if !is_super_admin(&claims) {
        return crate::auth::forbidden();
    }
    let reason = p
        .get("trigger_reason")
        .and_then(Value::as_str)
        .unwrap_or("manual");
    match crate::backups::create_backup(reason, 30) {
        Ok(snap) => axum::Json(snap).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &format!("Backup creation failed: {e}")),
    }
}

async fn restore_backup(
    State(state): State<AppState>,
    claims: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    if !is_super_admin(&claims) {
        return crate::auth::forbidden();
    }
    let filename = p.get("filename").and_then(Value::as_str).unwrap_or("");
    match crate::backups::restore_backup(&state.pool, filename).await {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &format!("Restore failed: {e}")),
    }
}

async fn migrate_safe(State(state): State<AppState>, claims: Claims) -> Response {
    if !is_super_admin(&claims) {
        return crate::auth::forbidden();
    }
    let result = crate::backups::run_safe_migration(&state.pool).await;
    if result["success"] != json!(true) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            result["message"].as_str().unwrap_or("Migration failed"),
        );
    }
    axum::Json(result).into_response()
}

async fn integrity_check(State(state): State<AppState>, claims: Claims) -> Response {
    if !is_admin(&claims) {
        return crate::auth::forbidden();
    }
    axum::Json(crate::backups::check_database_integrity(&state.pool).await).into_response()
}

async fn download_backup(Path(filename): Path<String>) -> Response {
    let safe = std::path::Path::new(&filename)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let path = crate::backups::backup_file_path(&safe);
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [
                (axum::http::header::CONTENT_TYPE, "application/x-sqlite3"),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    &format!("attachment; filename=\"{safe}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => err(StatusCode::NOT_FOUND, &format!("Backup file {safe} not found.")),
    }
}

// ─── Sessions ─────────────────────────────────────────────────────────────────

async fn list_sessions(State(state): State<AppState>, _c: Claims) -> Response {
    let mut sessions: Vec<_> = state
        .sessions
        .lock()
        .unwrap()
        .values()
        .filter(|s| !s.is_revoked)
        .cloned()
        .collect();
    sessions.sort_by(|a, b| b.last_active.cmp(&a.last_active));
    axum::Json(Value::Array(sessions.iter().map(|s| s.to_json()).collect()))
        .into_response()
}

async fn revoke_session(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<String>,
) -> Response {
    let mut sessions = state.sessions.lock().unwrap();
    match sessions.get_mut(&id) {
        Some(s) => {
            s.is_revoked = true;
            axum::Json(json!({"success": true, "message": format!("Session {id} revoked.")}))
                .into_response()
        }
        None => err(StatusCode::NOT_FOUND, &format!("Session {id} not found.")),
    }
}

async fn revoke_others(
    State(state): State<AppState>,
    claims: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    let current = p.get("session_id").and_then(Value::as_str);
    let mut count = 0i64;
    {
        let mut sessions = state.sessions.lock().unwrap();
        for s in sessions.values_mut() {
            if s.user_id == claims.user_id
                && Some(s.session_id.as_str()) != current
                && !s.is_revoked
            {
                s.is_revoked = true;
                count += 1;
            }
        }
    }
    axum::Json(json!({
        "success": true,
        "revoked_count": count,
        "message": format!("Revoked {count} other sessions."),
    }))
    .into_response()
}

// ─── Notification testers ─────────────────────────────────────────────────────

async fn test_email(
    _s: State<AppState>,
    _c: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    let server = p.get("smtp_server").and_then(Value::as_str).unwrap_or("");
    let port: u16 = p.get("smtp_port").and_then(Value::as_u64).unwrap_or(587) as u16;
    let sender = p.get("sender_email").and_then(Value::as_str).unwrap_or("");
    let recipient = p.get("recipient_email").and_then(Value::as_str).unwrap_or("");
    let start = std::time::Instant::now();
    let mut logs = vec![format!(
        "Initiating TCP handshake with SMTP host {server}:{port}..."
    )];
    let addr = format!("{server}:{port}");
    match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    {
        Ok(Ok(_sock)) => {
            let latency = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            logs.push(format!("TCP socket handshake established in {latency}ms."));
            logs.push(format!(
                "Sender {sender} verified for outbound transmission to {recipient}."
            ));
            axum::Json(json!({
                "success": true,
                "latency_ms": latency,
                "status_code": 250,
                "message": format!("SMTP host {server}:{port} responded successfully ({latency}ms)."),
                "diagnostic_logs": logs,
            }))
            .into_response()
        }
        res => {
            let latency = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            let msg = match res {
                Err(_) => "connection timed out".to_string(),
                Ok(Err(e)) => e.to_string(),
                _ => unreachable!(),
            };
            logs.push(format!("Connection error: {msg}"));
            axum::Json(json!({
                "success": false,
                "latency_ms": latency,
                "status_code": 500,
                "message": format!("SMTP probe failed for {server}:{port}: {msg}"),
                "diagnostic_logs": logs,
            }))
            .into_response()
        }
    }
}

async fn test_webhook(
    _s: State<AppState>,
    _c: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    let url = p.get("webhook_url").and_then(Value::as_str).unwrap_or("");
    let start = std::time::Instant::now();
    let mut logs = vec![format!("Dispatching test JSON event to {url}...")];
    let body = json!({
        "text": "Duffle IT Ops Test Alert: Webhook integration verified successfully.",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "source": "Duffle Infrastructure",
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .user_agent("Duffle/1.0")
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    match client.post(url).json(&body).send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let latency = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            logs.push(format!(
                "Webhook endpoint acknowledged payload with HTTP {code} ({latency}ms)."
            ));
            axum::Json(json!({
                "success": code < 400,
                "latency_ms": latency,
                "status_code": code,
                "message": format!("Webhook delivered successfully (HTTP {code}, {latency}ms)."),
                "diagnostic_logs": logs,
            }))
            .into_response()
        }
        Err(e) => {
            let latency = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            logs.push(format!("Network transport error: {e}"));
            axum::Json(json!({
                "success": false,
                "latency_ms": latency,
                "status_code": 500,
                "message": format!("Webhook transmission failed: {e}"),
                "diagnostic_logs": logs,
            }))
            .into_response()
        }
    }
}

// ─── Taxonomies & version ─────────────────────────────────────────────────────

fn taxonomies_json(s: &Value) -> Value {
    let tax = s.get("taxonomies").cloned().unwrap_or_else(|| json!({}));
    let get_arr = |k: &str, default: Value| tax.get(k).cloned().unwrap_or(default);
    json!({
        "categories": get_arr("categories", json!(["Laptops", "Desktops", "Servers", "Monitors", "Printers", "Network Switches"])),
        "locations": get_arr("locations", json!(["HQ Floor 1", "HQ Floor 2", "Data Center Alpha", "Remote Office"])),
        "departments": get_arr("departments", json!(["IT", "Engineering", "Finance", "Administration", "Academic Operations"])),
        "statuses": get_arr("statuses", json!(["ACTIVE", "IN_REPAIR", "IN_STOCK", "RESERVED", "RETIRED"])),
        "priorities": get_arr("priorities", json!([
            {"id": "CRITICAL", "name": "Critical", "sla_hours": 2},
            {"id": "HIGH", "name": "High", "sla_hours": 8},
            {"id": "MEDIUM", "name": "Medium", "sla_hours": 24},
            {"id": "LOW", "name": "Low", "sla_hours": 72},
        ])),
    })
}

async fn get_taxonomies(_s: State<AppState>, _c: Claims) -> Response {
    axum::Json(taxonomies_json(&crate::api::load_settings())).into_response()
}

async fn update_taxonomies(
    _s: State<AppState>,
    _c: Claims,
    axum::Json(p): axum::Json<Value>,
) -> Response {
    let mut s = crate::api::load_settings();
    let mut tax = s.get("taxonomies").cloned().unwrap_or_else(|| json!({}));
    for key in ["categories", "locations", "departments", "statuses", "priorities"] {
        if let Some(v) = p.get(key) {
            tax[key] = v.clone();
        }
    }
    s["taxonomies"] = tax;
    crate::api::save_settings(&s);
    axum::Json(taxonomies_json(&s)).into_response()
}

async fn system_version(_s: State<AppState>, _c: Claims) -> Response {
    axum::Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "git_commit": std::env::var("GIT_COMMIT").unwrap_or_else(|_| "development".into()),
        "build_timestamp": chrono::Utc::now().to_rfc3339(),
        "environment": std::env::var("ENVIRONMENT").unwrap_or_else(|_| "development".into()),
    }))
    .into_response()
}
