use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Json, Router,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::auth::{jwt_secret, require_auth, Claims};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    // Public endpoints (auth=None in Django)
    let public = Router::new()
        .route("/health", get(health))
        .route("/settings", get(get_settings))
        .route("/setup/check", get(setup_check))
        .route("/setup/initialize", post(initialize_setup))
        .route("/auth/login", post(login));

    // Protected endpoints
    let protected = Router::new()
        .route("/settings", patch(update_settings))
        .route("/inventory", get(list_inventory).post(create_inventory))
        .route(
            "/inventory/{id}",
            get(get_inventory_item)
                .patch(update_inventory_item)
                .delete(delete_inventory_item),
        )
        .route("/inventory/{id}/issue-consumable", post(issue_consumable))
        .route("/inventory/{id}/issue-asset", post(issue_asset))
        .route_layer(axum::middleware::from_fn(require_auth));

    // Domain routers (Django routers/*.py ports)
    let protected = protected
        .merge(crate::assets::router())
        .merge(crate::employees::router())
        .merge(crate::locations::router())
        .merge(crate::accessories::router())
        .merge(crate::tickets::router())
        .merge(crate::network::router())
        .merge(crate::racks::router())
        .merge(crate::maintenance::router())
        .merge(crate::reports::router())
        .merge(crate::portal::router())
        .merge(crate::system::router());

    // Public (auth=None) domain endpoints
    let public = public
        .merge(crate::tickets::public_router())
        .merge(crate::portal::public_router());

    public.merge(protected)
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "version": "0.4.0",
        "service": "Duffle IT Operations API (rust)",
    }))
}

// ─── Settings (JSON file-backed, mirrors Django _load/_save_settings) ─────────

pub(crate) fn settings_path() -> std::path::PathBuf {
    std::env::var("DUFFLE_SETTINGS_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../api/settings_data.json")
        })
}

pub(crate) fn default_settings() -> Value {
    json!({
        "general": {
            "orgName": "Duffle Infrastructure",
            "platformName": "Duffle IT Ops",
            "defaultCurrency": "USD ($)",
            "dateFormat": "YYYY-MM-DD",
            "maintenanceMode": false,
        },
        "security": {
            "mfa": false,
            "auditLog": true,
            "sessionTimeout": true,
            "passwordMinLength": 12,
            "allowedIpRanges": "0.0.0.0/0",
        },
        "notifications": {
            "emailAlerts": false,
            "smsAlerts": false,
            "smtpServer": "",
            "alertEmailSender": "",
        },
        "database": {
            "autoBackup": false,
            "backupRetention": "30 days",
        },
        "taxonomies": {
            "categories": ["Laptops", "Desktops", "Servers", "Monitors", "Printers", "Network Switches"],
            "locations": [],
        },
        "AUTH_ENABLED": true,
    })
}

fn deep_merge(base: &mut Value, overlay: &Value) {
    if let (Some(b), Some(o)) = (base.as_object_mut(), overlay.as_object()) {
        for (k, v) in o {
            match b.get_mut(k) {
                Some(existing) if existing.is_object() && v.is_object() => {
                    deep_merge(existing, v)
                }
                _ => {
                    b.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

pub(crate) fn load_settings() -> Value {
    let path = settings_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(stored) = serde_json::from_str::<Value>(&text) {
            let mut result = default_settings();
            deep_merge(&mut result, &stored);
            return result;
        }
    }
    default_settings()
}

pub(crate) fn save_settings(data: &Value) {
    let _ = std::fs::write(
        settings_path(),
        serde_json::to_string_pretty(data).unwrap_or_default(),
    );
}

async fn get_settings(State(state): State<AppState>) -> Json<Value> {
    let settings = load_settings();
    let db_path = std::env::var("DUFFLE_DB_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../api/db.sqlite3")
        });
    let (db_size, db_version) = match std::fs::metadata(&db_path) {
        Ok(m) => {
            let size = format!("{:.1} MB", m.len() as f64 / (1024.0 * 1024.0));
            let version = sqlx::query_scalar::<_, String>("SELECT sqlite_version()")
                .fetch_one(&state.pool)
                .await
                .unwrap_or_else(|_| "SQLite".to_string());
            (size, format!("SQLite {}", version))
        }
        Err(_) => ("N/A".to_string(), "SQLite".to_string()),
    };
    Json(json!({
        "settings": settings,
        "dbStatus": {
            "version": db_version,
            "size": db_size,
            "connections": "1 Active Connection",
        }
    }))
}

#[derive(Deserialize)]
struct SettingsPatch {
    #[serde(flatten)]
    sections: std::collections::HashMap<String, Value>,
}

async fn update_settings(
    State(_state): State<AppState>,
    _claims: Claims,
    Json(payload): Json<SettingsPatch>,
) -> Json<Value> {
    let mut current = load_settings();
    for (section, values) in payload.sections {
        match (current.get_mut(&section), values) {
            (Some(Value::Object(cur)), Value::Object(new)) => {
                for (k, v) in new {
                    cur.insert(k, v);
                }
            }
            (_, v) => {
                current[section] = v;
            }
        }
    }
    save_settings(&current);
    Json(json!({ "success": true, "settings": current }))
}

async fn setup_check(State(state): State<AppState>) -> Json<Value> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_user")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    Json(json!({ "authEnabled": true, "isSetupComplete": count > 0, "initialized": count > 0 }))
}

#[derive(Deserialize)]
struct InitializeIn {
    name: Option<String>,
    username: Option<String>,
    email: String,
    password: String,
    #[serde(rename = "orgName")]
    org_name: Option<String>,
}

/// POST /setup/initialize — first-run superuser provisioning (auth=None).
async fn initialize_setup(
    State(state): State<AppState>,
    Json(payload): Json<InitializeIn>,
) -> Response {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_user")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    if count > 0 {
        return err(StatusCode::BAD_REQUEST, "Already initialized");
    }
    let mut username = payload.username.clone().unwrap_or_default();
    if username.is_empty() {
        username = if let Some(name) = &payload.name {
            name.to_lowercase().replace(' ', "")
        } else {
            payload.email.split('@').next().unwrap_or("admin").to_string()
        };
    }
    let (first_name, last_name) = payload
        .name
        .as_deref()
        .map(|n| {
            let parts: Vec<&str> = n.trim().split_whitespace().collect();
            (
                parts.first().copied().unwrap_or("").to_string(),
                parts[1..].join(" "),
            )
        })
        .unwrap_or_default();

    let password_hash = crate::system::hash_password(&payload.password);
    let now = Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string();
    let res = sqlx::query(
        "INSERT INTO auth_user (password, last_login, is_superuser, username, last_name, email,
            is_staff, is_active, date_joined, first_name)
         VALUES (?, NULL, 1, ?, ?, ?, 1, 1, ?, ?)",
    )
    .bind(&password_hash)
    .bind(&username)
    .bind(&last_name)
    .bind(&payload.email)
    .bind(&now)
    .bind(&first_name)
    .execute(&state.pool)
    .await;
    let Ok(r) = res else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create user");
    };
    let uid = r.last_insert_rowid();
    let emp_name = payload.name.clone().unwrap_or_else(|| username.clone());
    let now2 = now_dt_api();
    let _ = sqlx::query(
        "INSERT INTO core_employee (name, email, department, role, user_id, is_active, created_at, updated_at)
         VALUES (?, ?, NULL, 'ADMIN', ?, 1, ?, ?)",
    )
    .bind(&emp_name)
    .bind(&payload.email)
    .bind(uid)
    .bind(&now2)
    .bind(&now2)
    .execute(&state.pool)
    .await;

    if let Some(org) = payload.org_name.filter(|s| !s.is_empty()) {
        let mut s = load_settings();
        if let Some(g) = s.get_mut("general").and_then(Value::as_object_mut) {
            g.insert("orgName".into(), json!(org));
        }
        save_settings(&s);
    }
    Json(json!({ "success": true })).into_response()
}

fn now_dt_api() -> String {
    Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

// ─── Auth ─────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct LoginIn {
    username: String,
    password: String,
}

#[derive(Serialize, sqlx::FromRow)]
struct UserRow {
    id: i64,
    username: String,
    email: String,
    first_name: String,
    last_name: String,
    password: String,
    is_superuser: bool,
    is_active: bool,
}

#[derive(sqlx::FromRow)]
struct EmployeeClaims {
    name: Option<String>,
    role: Option<String>,
    department: Option<String>,
    department_fk_id: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct DeptRow {
    name: String,
    code: String,
}

async fn login(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<LoginIn>,
) -> Response {
    let user: Option<UserRow> = sqlx::query_as(
        "SELECT id, username, email, first_name, last_name, password, is_superuser, is_active
         FROM auth_user WHERE username = ? OR email = ? LIMIT 1",
    )
    .bind(&payload.username)
    .bind(&payload.username)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);

    let Some(user) = user else {
        return err(StatusCode::UNAUTHORIZED, "Invalid credentials");
    };
    if !user.is_active || !verify_django_password(&payload.password, &user.password) {
        return err(StatusCode::UNAUTHORIZED, "Invalid credentials");
    }

    // Employee profile -> role/name/department claims (mirrors auth_controller)
    let emp: Option<EmployeeClaims> = sqlx::query_as(
        "SELECT name, role, department, department_fk_id FROM core_employee WHERE user_id = ? AND is_active = 1 LIMIT 1",
    )
    .bind(user.id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);

    let (role, full_name, dept_name, dept_code) = if user.is_superuser {
        (
            "SUPER_ADMIN".to_string(),
            format!("{} {}", user.first_name, user.last_name)
                .trim()
                .to_string(),
            String::new(),
            String::new(),
        )
    } else if let Some(e) = &emp {
        let name = e.name.clone().unwrap_or_else(|| user.username.clone());
        let (dn, dc) = if let Some(did) = e.department_fk_id {
            sqlx::query_as::<_, DeptRow>("SELECT name, code FROM core_department WHERE id = ?")
                .bind(did)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten()
                .map(|d| (d.name, d.code))
                .unwrap_or_else(|| (String::new(), String::new()))
        } else {
            (e.department.clone().unwrap_or_default(), String::new())
        };
        let r = e.role.clone().unwrap_or_else(|| "EMPLOYEE".into());
        let r = if r == "ADMIN" {
            "SUPER_ADMIN".into()
        } else {
            r
        };
        (r, name, dn, dc)
    } else {
        (
            "EMPLOYEE".to_string(),
            user.username.clone(),
            String::new(),
            String::new(),
        )
    };

    let now = Utc::now().timestamp();
    let claims = json!({
        "token_type": "access",
        "user_id": user.id,
        "username": user.username,
        "exp": now + 7 * 24 * 3600,
        "iat": now,
        "jti": Uuid::new_v4().to_string(),
        "role": role,
        "name": full_name,
        "department": dept_name,
        "department_code": dept_code,
    });
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(jwt_secret().as_bytes()),
    )
    .unwrap_or_default();

    let ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("Web Browser");
    // Record live session (mirrors session_manager.record_session on login)
    {
        use crate::state::Session;
        let sid = format!("sess-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let now = Utc::now().to_rfc3339();
        let ua_lower = ua.to_lowercase();
        let device = if ua_lower.contains("tauri") || ua_lower.contains("duffle-desktop") {
            "Duffle Desktop (Tauri)"
        } else if ua_lower.contains("windows") {
            "Windows Desktop"
        } else if ua_lower.contains("macintosh") || ua_lower.contains("mac os") {
            "macOS Desktop"
        } else if ua_lower.contains("iphone") || ua_lower.contains("ipad") {
            "iOS Device"
        } else if ua_lower.contains("android") {
            "Android Mobile"
        } else if ua_lower.contains("linux") {
            "Linux Workstation"
        } else {
            "Web Browser"
        };
        let key = sid.clone();
        state.sessions.lock().unwrap().insert(
            key,
            Session {
                session_id: sid,
                user_id: user.id,
                username: user.username.clone(),
                ip_address: ip.to_string(),
                user_agent: ua.to_string(),
                device_info: device.to_string(),
                created_at: now.clone(),
                last_active: now,
                is_revoked: false,
            },
        );
    }

    Json(json!({
        "access_token": token,
        "user": {
            "id": user.id,
            "username": user.username,
            "email": user.email,
            "first_name": user.first_name,
            "last_name": user.last_name,
        }
    }))
    .into_response()
}

// ─── Inventory (ported from routers/inventory.py) ─────────────────────────────

#[derive(Serialize, sqlx::FromRow)]
struct InventoryRow {
    id: i64,
    name: String,
    category: String,
    quantity: i64,
    min_stock: i64,
    created_at: String,
    updated_at: String,
    is_active: bool,
}

const INV_COLS: &str =
    "id, name, category, quantity, min_stock, created_at, updated_at, is_active";

async fn list_inventory(State(state): State<AppState>, _c: Claims) -> Json<Value> {
    let rows: Vec<InventoryRow> = sqlx::query_as(&format!(
        "SELECT {INV_COLS} FROM core_inventoryitem WHERE is_active = 1 ORDER BY id"
    ))
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    Json(json!(rows))
}

async fn fetch_inventory_item(state: &AppState, id: i64) -> Response {
    let row: Option<InventoryRow> = sqlx::query_as(&format!(
        "SELECT {INV_COLS} FROM core_inventoryitem WHERE id = ? AND is_active = 1"
    ))
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    match row {
        Some(r) => Json(json!(r)).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn get_inventory_item(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
) -> Response {
    fetch_inventory_item(&state, id).await
}

#[derive(Deserialize)]
struct InventoryIn {
    name: Option<String>,
    category: Option<String>,
    quantity: Option<i64>,
    min_stock: Option<i64>,
    #[serde(rename = "minStock")]
    min_stock_camel: Option<i64>,
}

fn normalize_inventory(p: &InventoryIn) -> (Option<String>, Option<String>, Option<i64>, Option<i64>) {
    let min_stock = p.min_stock.or(p.min_stock_camel);
    (
        p.name.clone().filter(|s| !s.is_empty()),
        p.category.clone().filter(|s| !s.is_empty()),
        p.quantity,
        min_stock,
    )
}

async fn create_inventory(
    State(state): State<AppState>,
    _c: Claims,
    Json(payload): Json<InventoryIn>,
) -> Response {
    let (name, category, quantity, min_stock) = normalize_inventory(&payload);
    let (Some(name), Some(category), Some(quantity), Some(min_stock)) =
        (name, category, quantity, min_stock)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "name, category, quantity and min_stock are required",
        );
    };
    let now = Utc::now().to_rfc3339();
    let res = sqlx::query(
        "INSERT INTO core_inventoryitem (name, category, quantity, min_stock, created_at, updated_at, is_active)
         VALUES (?, ?, ?, ?, ?, ?, 1)",
    )
    .bind(&name)
    .bind(&category)
    .bind(quantity)
    .bind(min_stock)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => fetch_inventory_item(&state, r.last_insert_rowid()).await,
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_inventory_item(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
    Json(payload): Json<InventoryIn>,
) -> Response {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_inventoryitem WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let (name, category, quantity, min_stock) = normalize_inventory(&payload);
    let _ = sqlx::query(
        "UPDATE core_inventoryitem SET
            name = COALESCE(?, name),
            category = COALESCE(?, category),
            quantity = COALESCE(?, quantity),
            min_stock = COALESCE(?, min_stock),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(name)
    .bind(category)
    .bind(quantity)
    .bind(min_stock)
    .bind(Utc::now().to_rfc3339())
    .bind(id)
    .execute(&state.pool)
    .await;
    fetch_inventory_item(&state, id).await
}

async fn delete_inventory_item(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<i64>,
) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_inventoryitem WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let _ = sqlx::query(
        "UPDATE core_inventoryitem SET is_active = 0, updated_at = ? WHERE id = ?",
    )
    .bind(Utc::now().to_rfc3339())
    .bind(id)
    .execute(&state.pool)
    .await;
    Json(json!({ "success": true })).into_response()
}

// ─── Inventory lifecycle (issue-consumable / issue-asset) ─────────────────────

#[derive(Deserialize)]
struct IssueConsumableIn {
    #[serde(rename = "consumptionType")]
    consumption_type: Option<String>,
    #[serde(rename = "targetId")]
    target_id: Option<String>,
    quantity: Option<i64>,
    notes: Option<String>,
    #[serde(rename = "useCableMarking")]
    use_cable_marking: Option<bool>,
    #[serde(rename = "newMeterMark")]
    new_meter_mark: Option<i64>,
}

async fn issue_consumable(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
    Json(p): Json<IssueConsumableIn>,
) -> Response {
    let item = sqlx::query(
        "SELECT id, name, quantity FROM core_inventoryitem WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some(it) = item else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let qty: i64 = it.try_get("quantity").unwrap_or(0);
    let use_mark = p.use_cable_marking.unwrap_or(false) && p.new_meter_mark.is_some();
    let deducted;
    if use_mark {
        // no meter-mark column exists; current mark treated as 0 (Django getattr fallback)
        let qty_used = p.new_meter_mark.unwrap_or(0);
        if qty_used <= 0 {
            return err(
                StatusCode::BAD_REQUEST,
                "New meter mark must be greater than the current mark.",
            );
        }
        deducted = qty_used;
    } else {
        let q = p.quantity.unwrap_or(1);
        if q > qty {
            return err(
                StatusCode::BAD_REQUEST,
                &format!("Insufficient stock. Available: {qty}"),
            );
        }
        deducted = q;
    }
    let remaining = (qty - deducted).max(0);
    let _ = sqlx::query("UPDATE core_inventoryitem SET quantity = ?, updated_at = ? WHERE id = ?")
        .bind(remaining)
        .bind(now_dt_api())
        .bind(id)
        .execute(&state.pool)
        .await;
    let _ = sqlx::query(
        "INSERT INTO core_operationlog (action, resource_type, resource_id, details, performed_by_id, timestamp)
         VALUES ('ISSUE', 'InventoryItem', ?, ?, NULL, ?)",
    )
    .bind(id.to_string())
    .bind(json!({
        "consumptionType": p.consumption_type,
        "targetId": p.target_id,
        "quantity": p.quantity,
        "notes": p.notes,
    }).to_string())
    .bind(now_dt_api())
    .execute(&state.pool)
    .await;
    Json(json!({ "success": true, "remaining": remaining })).into_response()
}

#[derive(Deserialize)]
struct IssueAssetIn {
    #[serde(rename = "assigneeId")]
    assignee_id: Option<Value>,
    notes: Option<String>,
}

async fn issue_asset(
    State(state): State<AppState>,
    _c: Claims,
    Path(id): Path<i64>,
    Json(p): Json<IssueAssetIn>,
) -> Response {
    let item = sqlx::query(
        "SELECT id, name, category, quantity FROM core_inventoryitem WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some(it) = item else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let name: String = it.try_get("name").unwrap_or_default();
    let category: String = it.try_get("category").unwrap_or_default();
    let qty: i64 = it.try_get("quantity").unwrap_or(0);

    let emp_id = p.assignee_id.as_ref().and_then(crate::db::safe_fk_id);
    let now = now_dt_api();
    let notes = p
        .notes
        .clone()
        .unwrap_or_else(|| format!("Issued from inventory item #{id}"));
    let res = sqlx::query(
        "INSERT INTO core_asset (name, category, status, assigned_to_id, location_id, notes,
            is_active, created_at, updated_at)
         VALUES (?, ?, 'ACTIVE', ?, NULL, ?, 1, ?, ?)",
    )
    .bind(&name)
    .bind(&category)
    .bind(emp_id)
    .bind(&notes)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    let Ok(r) = res else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create asset");
    };
    let asset_id = r.last_insert_rowid();
    let remaining = (qty - 1).max(0);
    let _ = sqlx::query("UPDATE core_inventoryitem SET quantity = ?, updated_at = ? WHERE id = ?")
        .bind(remaining)
        .bind(now_dt_api())
        .bind(id)
        .execute(&state.pool)
        .await;
    let _ = sqlx::query(
        "INSERT INTO core_operationlog (action, resource_type, resource_id, details, performed_by_id, timestamp)
         VALUES ('ISSUE_ASSET', 'InventoryItem', ?, ?, NULL, ?)",
    )
    .bind(id.to_string())
    .bind(json!({
        "asset_id": asset_id,
        "assignee": p.assignee_id,
        "notes": p.notes,
    }).to_string())
    .bind(now_dt_api())
    .execute(&state.pool)
    .await;
    Json(json!({ "success": true, "assetId": asset_id, "remaining": remaining })).into_response()
}

// ─── Django password hash verification (pbkdf2_sha256) ────────────────────────

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

fn verify_django_password(password: &str, encoded: &str) -> bool {
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2_sha256" {
        return false;
    }
    let iterations: u32 = parts[1].parse().unwrap_or(0);
    // Django stores the salt as a raw random string; only the dk is base64.
    let salt = parts[2].as_bytes();
    let Some(expected) = b64_decode(parts[3]) else {
        return false;
    };
    if iterations == 0 || iterations > 5_000_000 {
        return false;
    }
    let mut dk = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), &salt, iterations, &mut dk);
    let n = dk.len().min(expected.len());
    dk[..n].ct_eq(&expected[..n]).into()
}

fn err(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

// keep SqlitePool import used in signatures via state.pool
#[allow(dead_code)]
fn _pool_ref(_: &SqlitePool) {}
