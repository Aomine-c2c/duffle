//! Port of routers/portal.py — equipment loans, diagnostics ping,
//! knowledge search/suggest. Mixed public (auth=None) + protected routes.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::auth::Claims;
use crate::db::{err, now_dt};
use crate::state::AppState;

fn loan_json(row: &sqlx::sqlite::SqliteRow, pool_asset: Option<(&str, Option<String>)>) -> Value {
    let _ = pool_asset;
    json!({
        "id": row.try_get::<i64, _>("id").unwrap_or(0),
        "tracking_code": row.try_get::<String, _>("tracking_code").unwrap_or_default(),
        "requester_name": row.try_get::<String, _>("requester_name").unwrap_or_default(),
        "requester_email": row.try_get::<String, _>("requester_email").unwrap_or_default(),
        "requester_id": row.try_get::<String, _>("requester_id").unwrap_or_default(),
        "requester_phone": row.try_get::<Option<String>, _>("requester_phone").unwrap_or(None),
        "department": row.try_get::<Option<String>, _>("department").unwrap_or(None),
        "purpose": row.try_get::<String, _>("purpose").unwrap_or_default(),
        "equipment_category": row.try_get::<String, _>("equipment_category").unwrap_or_default(),
        "specific_asset_name": row.try_get::<Option<String>, _>("specific_asset_name").unwrap_or(None),
        "specific_asset_tag": row.try_get::<Option<String>, _>("specific_asset_tag").unwrap_or(None),
        "start_date": row.try_get::<String, _>("start_date").unwrap_or_default(),
        "expected_return_date": row.try_get::<String, _>("expected_return_date").unwrap_or_default(),
        "actual_return_date": row.try_get::<Option<String>, _>("actual_return_date").unwrap_or(None),
        "status": row.try_get::<String, _>("status").unwrap_or_default(),
        "technician_notes": row.try_get::<Option<String>, _>("technician_notes").unwrap_or(None),
        "created_at": row.try_get::<String, _>("created_at").unwrap_or_default(),
    })
}

const LOAN_SELECT: &str = "SELECT l.*,
    a.name AS specific_asset_name, a.asset_tag AS specific_asset_tag
    FROM core_equipmentloan l
    LEFT JOIN core_asset a ON a.id = l.specific_asset_id";

/// Public (auth=None) endpoints.
pub fn public_router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/portal/loans/available-equipment", axum::routing::get(available_equipment))
        .route("/portal/loans/request", axum::routing::post(request_loan))
        .route("/portal/loans/track/{code}", axum::routing::get(track_loan))
        .route("/portal/loans/{id}/cancel", axum::routing::post(cancel_loan))
        .route("/portal/diagnostics/ping", axum::routing::get(diagnostics_ping))
        .route("/portal/knowledge/search", axum::routing::get(search_knowledge))
        .route("/portal/knowledge/suggest", axum::routing::get(suggest_knowledge))
}

/// Protected endpoints (technician loan review).
pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/portal/loans", axum::routing::get(list_loans))
        .route("/portal/loans/{id}/status", axum::routing::post(update_loan_status))
}

async fn available_equipment(State(state): State<AppState>) -> Response {
    let count = |sql: &str| {
        let pool = state.pool.clone();
        let sql = sql.to_string();
        async move {
            sqlx::query_scalar::<_, i64>(&sql)
                .fetch_one(&pool)
                .await
                .unwrap_or(0)
        }
    };
    let laptop = count(
        "SELECT COUNT(*) FROM core_asset WHERE is_active = 1 AND status = 'ACTIVE' AND assigned_to_id IS NULL AND LOWER(category) LIKE '%laptop%'",
    ).await;
    let projector = count(
        "SELECT COUNT(*) FROM core_asset WHERE is_active = 1 AND status = 'ACTIVE' AND assigned_to_id IS NULL AND (LOWER(category) LIKE '%projector%' OR LOWER(category) LIKE '%monitor%' OR LOWER(category) LIKE '%av%')",
    ).await;
    let network = count(
        "SELECT COUNT(*) FROM core_asset WHERE is_active = 1 AND status = 'ACTIVE' AND (LOWER(category) LIKE '%switch%' OR LOWER(category) LIKE '%network%' OR LOWER(category) LIKE '%router%')",
    ).await;
    let accessory = count("SELECT COUNT(*) FROM core_accessory WHERE is_active = 1 AND stock > 0").await;

    axum::Json(json!([
        {"category": "Laptops & Mobile Workstations", "available_count": laptop.max(1), "icon": "Laptop",
         "description": "Standard engineering and office laptops for coursework, presentations, and remote testing."},
        {"category": "Projectors & AV Displays", "available_count": projector.max(1), "icon": "Projector",
         "description": "High-lumen portable classroom projectors, HDMI cables, and wireless presentation clickers."},
        {"category": "Network Testing & Lab Kits", "available_count": network.max(1), "icon": "Network",
         "description": "Ethernet cable testers, managed lab switches, and Wi-Fi diagnostic analyzer dongles."},
        {"category": "Peripherals & Power Adapters", "available_count": accessory.max(1), "icon": "Cable",
         "description": "USB-C charging bricks, multi-port dongles, headsets, and scientific lab sensor adapters."},
    ]))
    .into_response()
}

fn generate_loan_code() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    format!("LOAN-{}", rng.gen_range(10000..=99999))
}

fn parse_dt(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
                .ok()
                .map(|n| n.and_utc())
        })
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(&s[..10.min(s.len())], "%Y-%m-%d")
                .ok()
                .map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc())
        })
}

async fn request_loan(State(state): State<AppState>, axum::Json(p): axum::Json<Value>) -> Response {
    let req_name = p.get("requester_name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let req_email = p.get("requester_email").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let req_id = p.get("requester_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if req_name.is_empty() || req_email.is_empty() || req_id.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Student/Staff ID, Name, and Email are required.");
    }
    let expected_str = p.get("expected_return_date").and_then(Value::as_str).unwrap_or("");
    let Some(expected_ret) = parse_dt(expected_str) else {
        return err(StatusCode::BAD_REQUEST, "Invalid expected return date format. Use ISO format (YYYY-MM-DD).");
    };
    let now = chrono::Utc::now();
    if expected_ret > now + chrono::Duration::days(14) + chrono::Duration::hours(2) {
        return err(StatusCode::BAD_REQUEST, "Maximum self-service loan duration is 14 days. Please select an earlier return date.");
    }
    let start_dt = p
        .get("start_date")
        .and_then(Value::as_str)
        .and_then(parse_dt)
        .unwrap_or(now);

    // unique tracking code
    let mut code = generate_loan_code();
    for _ in 0..10 {
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM core_equipmentloan WHERE tracking_code = ? LIMIT 1",
        )
        .bind(&code)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
        if exists.is_none() {
            break;
        }
        code = generate_loan_code();
    }

    let phone = p.get("requester_phone").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let dept = p.get("department").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let purpose = p.get("purpose").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let category = p.get("equipment_category").and_then(Value::as_str).unwrap_or("Laptop");
    let now_s = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_equipmentloan (tracking_code, requester_name, requester_email, requester_id,
            requester_phone, department, purpose, equipment_category, specific_asset_id,
            start_date, expected_return_date, actual_return_date, status, technician_notes,
            approved_by_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, NULL, 'PENDING_APPROVAL', NULL, NULL, 1, ?, ?)",
    )
    .bind(&code)
    .bind(&req_name)
    .bind(&req_email)
    .bind(&req_id)
    .bind(phone)
    .bind(dept)
    .bind(&purpose)
    .bind(category)
    .bind(start_dt.format("%Y-%m-%d %H:%M:%S%.6f").to_string())
    .bind(expected_ret.format("%Y-%m-%d %H:%M:%S%.6f").to_string())
    .bind(&now_s)
    .bind(&now_s)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let id = r.last_insert_rowid();
            let row = sqlx::query(&format!("{LOAN_SELECT} WHERE l.id = ?"))
                .bind(id)
                .fetch_one(&state.pool)
                .await;
            match row {
                Ok(row) => axum::Json(loan_json(&row, None)).into_response(),
                Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
            }
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn track_loan(State(state): State<AppState>, Path(code): Path<String>) -> Response {
    let safe = code.trim().to_uppercase();
    let row = sqlx::query(&format!("{LOAN_SELECT} WHERE UPPER(l.tracking_code) = ? AND l.is_active = 1 LIMIT 1"))
        .bind(&safe)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    match row {
        Some(r) => axum::Json(loan_json(&r, None)).into_response(),
        None => err(StatusCode::NOT_FOUND, &format!("No equipment loan found with tracking code '{safe}'.")),
    }
}

async fn cancel_loan(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let row = sqlx::query("SELECT status FROM core_equipmentloan WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(r) = row else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let status: String = r.try_get("status").unwrap_or_default();
    if status != "PENDING_APPROVAL" {
        return err(
            StatusCode::BAD_REQUEST,
            &format!("Cannot cancel loan in '{status}' status. Contact the IT Helpdesk."),
        );
    }
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_equipmentloan SET status = 'CANCELLED', updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    axum::Json(json!({"success": true, "message": "Equipment loan request cancelled successfully."})).into_response()
}

async fn list_loans(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query(&format!("{LOAN_SELECT} WHERE l.is_active = 1 ORDER BY l.created_at DESC"))
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(|r| loan_json(r, None)).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn update_loan_status(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(p): axum::Json<Value>) -> Response {
    let row = sqlx::query("SELECT * FROM core_equipmentloan WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(_) = row else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let status = p.get("status").and_then(Value::as_str).unwrap_or("");
    let notes = p.get("technician_notes");
    let asset_id = p.get("asset_id").and_then(Value::as_i64);
    let now = now_dt();
    let actual_return = if status == "RETURNED" { Some(now.clone()) } else { None };
    let _ = sqlx::query(
        "UPDATE core_equipmentloan SET
            status = ?,
            technician_notes = CASE WHEN ? THEN ? ELSE technician_notes END,
            specific_asset_id = CASE WHEN ? THEN ? ELSE specific_asset_id END,
            actual_return_date = COALESCE(?, actual_return_date),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(status)
    .bind(notes.is_some())
    .bind(notes.and_then(Value::as_str))
    .bind(asset_id.is_some())
    .bind(asset_id)
    .bind(actual_return)
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    let row = sqlx::query(&format!("{LOAN_SELECT} WHERE l.id = ?"))
        .bind(id)
        .fetch_one(&state.pool)
        .await;
    match row {
        Ok(r) => axum::Json(loan_json(&r, None)).into_response(),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "update failed"),
    }
}

// ─── Diagnostics ──────────────────────────────────────────────────────────────

async fn diagnostics_ping(State(state): State<AppState>) -> Response {
    let start = std::time::Instant::now();
    let latency = sqlx::query("SELECT 1")
        .fetch_one(&state.pool)
        .await
        .map(|_| (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0)
        .unwrap_or(999.0);
    axum::Json(json!({
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "server_status": "ONLINE",
        "db_latency_ms": latency,
        "cluster_region": "Harare DC-1 (Production Edge)",
        "active_services": [
            {"name": "Eduroam & Campus Wi-Fi", "status": "OPERATIONAL", "latency": format!("{:.1}ms", (latency - 1.2).max(0.8))},
            {"name": "Lab Print Server", "status": "OPERATIONAL", "latency": format!("{:.1}ms", (latency + 0.5).max(1.2))},
            {"name": "Core Gigabit Switch Stack", "status": "OPERATIONAL", "latency": "0.4ms"},
            {"name": "Helpdesk Ticket Dispatcher", "status": "OPERATIONAL", "latency": format!("{latency:.1}ms")},
        ],
    }))
    .into_response()
}

// ─── Knowledge ────────────────────────────────────────────────────────────────

async fn search_knowledge(State(state): State<AppState>, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let term = q.get("q").cloned().unwrap_or_default();
    let term = term.trim().to_string();
    const BASE: &str = "SELECT k.*, e.name AS author_name FROM core_knowledgearticle k
         LEFT JOIN core_employee e ON e.id = k.author_id
         WHERE k.is_active = 1";
    let rows = if term.is_empty() {
        sqlx::query(&format!("{BASE} ORDER BY k.id LIMIT 20"))
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default()
    } else {
        let like = format!("%{term}%");
        sqlx::query(&format!(
            "{BASE} AND (k.title LIKE ? OR k.content LIKE ? OR k.tags LIKE ?) ORDER BY k.id LIMIT 20"
        ))
        .bind(&like)
        .bind(&like)
        .bind(&like)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default()
    };
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let tags_raw: Option<String> = r.try_get("tags").unwrap_or(None);
            let tags = tags_raw
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .unwrap_or_else(|| json!([]));
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or(0),
                "title": r.try_get::<String, _>("title").unwrap_or_default(),
                "content": r.try_get::<String, _>("content").unwrap_or_default(),
                "tags": tags,
                "author_name": r.try_get::<Option<String>, _>("author_name").unwrap_or(None)
                    .unwrap_or_else(|| "IT Support Team".into()),
                "created_at": r.try_get::<String, _>("created_at").unwrap_or_default(),
            })
        })
        .collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn suggest_knowledge(State(state): State<AppState>, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let title = q.get("title").cloned().unwrap_or_default();
    let desc = q.get("desc").cloned().unwrap_or_default();
    let combined = format!("{title} {desc}").to_lowercase();
    let trimmed = combined.trim();

    const BASE: &str = "SELECT k.*, e.name AS author_name FROM core_knowledgearticle k
         LEFT JOIN core_employee e ON e.id = k.author_id
         WHERE k.is_active = 1";

    let rows = if trimmed.is_empty() {
        sqlx::query(&format!("{BASE} ORDER BY k.id LIMIT 4"))
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default()
    } else {
        let words: Vec<String> = combined
            .split_whitespace()
            .filter(|w| w.len() > 3)
            .take(6)
            .map(str::to_string)
            .collect();
        let mut conds = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        for w in &words {
            let like = format!("%{w}%");
            conds.push("k.title LIKE ? OR k.content LIKE ? OR k.tags LIKE ?".to_string());
            binds.push(like.clone());
            binds.push(like.clone());
            binds.push(like);
        }
        let found = if conds.is_empty() {
            Vec::new()
        } else {
            let sql = format!("{BASE} AND ({}) ORDER BY k.id LIMIT 4", conds.join(" OR "));
            let mut query = sqlx::query(&sql);
            for b in &binds {
                query = query.bind(b);
            }
            query.fetch_all(&state.pool).await.unwrap_or_default()
        };
        if found.is_empty() {
            sqlx::query(&format!("{BASE} ORDER BY k.id LIMIT 4"))
                .fetch_all(&state.pool)
                .await
                .unwrap_or_default()
        } else {
            found
        }
    };

    let mut results: Vec<(f64, Value)> = Vec::new();
    for r in &rows {
        let title_s: String = r.try_get("title").unwrap_or_default();
        let content: String = r.try_get("content").unwrap_or_default();
        let tags_raw: Option<String> = r.try_get("tags").unwrap_or(None);
        let tags = tags_raw
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or_else(|| json!([]));
        let mut score = 0.5f64;
        for w in combined.split_whitespace() {
            if w.len() > 3
                && (title_s.to_lowercase().contains(w) || content.to_lowercase().contains(w))
            {
                score += 0.2;
            }
        }
        let score = ((score * 100.0).round() / 100.0).min(0.99);
        let summary = if content.len() > 160 {
            format!("{}...", &content[..160])
        } else {
            content.clone()
        };
        results.push((
            score,
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or(0),
                "title": title_s,
                "category": "Campus IT Guide",
                "summary": summary,
                "tags": tags,
                "match_score": score,
            }),
        ));
    }
    results.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let items: Vec<Value> = results.into_iter().map(|(_, v)| v).collect();
    axum::Json(Value::Array(items)).into_response()
}
