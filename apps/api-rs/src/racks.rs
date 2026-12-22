//! Port of routers/racks.py — racks, elevation, mounts, patch panels, cabling.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::auth::Claims;
use crate::db::{err, log_operation, now_dt};
use crate::state::AppState;

pub fn router() -> axum::Router<AppState> {
    // Mounted at root; Django mounts this router under "/racks".
    axum::Router::new()
        .route("/racks/cables/link", axum::routing::post(link_cable))
        .route("/racks/cables/unlink/{id}", axum::routing::delete(unlink_cable))
        .route("/racks", axum::routing::get(list_racks).post(create_rack))
        .route("/racks/{id}/elevation", axum::routing::get(elevation))
        .route("/racks/{id}/mount", axum::routing::post(mount))
        .route("/racks/{id}/unmount/{mount_id}", axum::routing::delete(unmount))
        .route("/racks/{id}/ports", axum::routing::get(rack_ports))
        .route("/racks/{id}/patch-panels", axum::routing::post(create_patch_panel))
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

async fn rack_json(state: &AppState, id: i64) -> Option<Value> {
    let row = sqlx::query(
        "SELECT r.*, l.name AS loc_name FROM core_rack r
         JOIN core_location l ON l.id = r.location_id
         WHERE r.id = ? AND r.is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .ok()??;
    Some(format_rack(state, &row).await)
}

async fn format_rack(state: &AppState, r: &sqlx::sqlite::SqliteRow) -> Value {
    let id: i64 = r.try_get("id").unwrap_or(0);
    let total_u: i64 = r.try_get("total_u").unwrap_or(42);
    let max_w: i64 = r.try_get("max_power_watts").unwrap_or(5000);
    let mounts = sqlx::query(
        "SELECT u_height, power_draw_watts FROM core_rackmount WHERE rack_id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let occupied: i64 = mounts.iter().map(|m| m.try_get::<i64, _>("u_height").unwrap_or(0)).sum();
    let power: i64 = mounts.iter().map(|m| m.try_get::<i64, _>("power_draw_watts").unwrap_or(0)).sum();
    let u_pct = if total_u > 0 { (occupied as f64 / total_u as f64 * 1000.0).round() / 10.0 } else { 0.0 };
    let p_pct = if max_w > 0 { (power as f64 / max_w as f64 * 1000.0).round() / 10.0 } else { 0.0 };
    let max_weight: f64 = r.try_get("max_weight_kg").unwrap_or(800.0);
    json!({
        "id": id,
        "location_id": r.try_get::<i64, _>("location_id").unwrap_or(0),
        "location_name": r.try_get::<String, _>("loc_name").unwrap_or_default(),
        "name": r.try_get::<String, _>("name").unwrap_or_default(),
        "total_u": total_u,
        "max_power_watts": max_w,
        "max_weight_kg": max_weight,
        "status": r.try_get::<String, _>("status").unwrap_or_default(),
        "notes": r.try_get::<String, _>("notes").unwrap_or_default(),
        "occupied_u": occupied,
        "u_utilization_pct": u_pct,
        "total_power_draw_watts": power,
        "power_utilization_pct": p_pct,
        "mount_count": mounts.len(),
    })
}

async fn format_mount(state: &AppState, m: &sqlx::sqlite::SqliteRow) -> Value {
    let asset_id: Option<i64> = m.try_get("asset_id").unwrap_or(None);
    let device_id: Option<i64> = m.try_get("device_id").unwrap_or(None);
    let (asset_tag, device_ip, device_type) = match (asset_id, device_id) {
        (Some(aid), _) => {
            let r = sqlx::query("SELECT asset_tag FROM core_asset WHERE id = ?")
                .bind(aid)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten();
            (
                r.and_then(|r| r.try_get::<Option<String>, _>("asset_tag").ok().flatten()),
                None,
                None,
            )
        }
        (None, Some(did)) => {
            let r = sqlx::query("SELECT ip_address, device_type FROM core_networkdevice WHERE id = ?")
                .bind(did)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten();
            match r {
                Some(r) => (
                    None,
                    r.try_get::<Option<String>, _>("ip_address").ok().flatten(),
                    r.try_get::<Option<String>, _>("device_type").ok().flatten(),
                ),
                None => (None, None, None),
            }
        }
        _ => (None, None, None),
    };
    json!({
        "id": m.try_get::<i64, _>("id").unwrap_or(0),
        "rack_id": m.try_get::<i64, _>("rack_id").unwrap_or(0),
        "name": m.try_get::<String, _>("name").unwrap_or_default(),
        "start_u": m.try_get::<i64, _>("start_u").unwrap_or(0),
        "u_height": m.try_get::<i64, _>("u_height").unwrap_or(1),
        "orientation": m.try_get::<String, _>("orientation").unwrap_or_else(|_| "FRONT".into()),
        "power_draw_watts": m.try_get::<i64, _>("power_draw_watts").unwrap_or(150),
        "asset_id": asset_id,
        "asset_tag": asset_tag,
        "device_id": device_id,
        "device_ip": device_ip,
        "device_type": device_type,
        "notes": m.try_get::<String, _>("notes").unwrap_or_default(),
    })
}

// ─── Cables ───────────────────────────────────────────────────────────────────

async fn link_cable(State(state): State<AppState>, claims: Claims, axum::Json(p): axum::Json<Value>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let src = p.get("source_port_id").and_then(Value::as_i64);
    let tgt = p.get("target_port_id").and_then(Value::as_i64);
    let (Some(s), Some(t)) = (src, tgt) else {
        return err(StatusCode::BAD_REQUEST, "source_port_id and target_port_id are required");
    };
    if s == t {
        return err(StatusCode::BAD_REQUEST, "Cannot link a port to itself.");
    }
    let p1 = sqlx::query("SELECT * FROM core_port WHERE id = ?")
        .bind(s)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let p2 = sqlx::query("SELECT * FROM core_port WHERE id = ?")
        .bind(t)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let (Some(p1), Some(p2)) = (p1, p2) else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    // Deactivate existing cables touching either port
    let _ = sqlx::query(
        "UPDATE core_cablelink SET is_active = 0, updated_at = ?
         WHERE is_active = 1 AND (source_port_id IN (?, ?) OR target_port_id IN (?, ?))",
    )
    .bind(now_dt())
    .bind(s)
    .bind(t)
    .bind(s)
    .bind(t)
    .execute(&state.pool)
    .await;

    let cable_type = p.get("cable_type").and_then(Value::as_str).unwrap_or("COPPER");
    let color = p.get("color").and_then(Value::as_str).unwrap_or("BLUE");
    let length: f64 = p.get("length_meters").and_then(Value::as_f64).unwrap_or(2.0);
    let notes = p.get("notes").and_then(Value::as_str).unwrap_or("");
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_cablelink (source_port_id, target_port_id, cable_type, color, length_meters, notes, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(s)
    .bind(t)
    .bind(cable_type)
    .bind(color)
    .bind(length)
    .bind(notes)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    let Ok(r) = res else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create cable");
    };
    let cid = r.last_insert_rowid();
    let _ = sqlx::query("UPDATE core_port SET status = 'CONNECTED' WHERE id IN (?, ?)")
        .bind(s)
        .bind(t)
        .execute(&state.pool)
        .await;
    let p1_label: String = p1.try_get("port_label").unwrap_or_default();
    let p2_label: String = p2.try_get("port_label").unwrap_or_default();
    axum::Json(json!({
        "id": cid,
        "source_port_id": s,
        "source_port_label": p1_label,
        "target_port_id": t,
        "target_port_label": p2_label,
        "cable_type": cable_type,
        "color": color,
        "length_meters": length,
        "notes": notes,
    }))
    .into_response()
}

async fn unlink_cable(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let cable = sqlx::query("SELECT * FROM core_cablelink WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(c) = cable else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let s: i64 = c.try_get("source_port_id").unwrap_or(0);
    let t: i64 = c.try_get("target_port_id").unwrap_or(0);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_cablelink SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    let _ = sqlx::query("UPDATE core_port SET status = 'EMPTY' WHERE id IN (?, ?)")
        .bind(s)
        .bind(t)
        .execute(&state.pool)
        .await;
    axum::Json(json!({ "success": true, "message": "Cable disconnected." })).into_response()
}

// ─── Racks ────────────────────────────────────────────────────────────────────

async fn list_racks(State(state): State<AppState>, _c: Claims, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let loc_id = q.get("location_id").and_then(|s| s.parse::<i64>().ok());
    let sql = if loc_id.is_some() {
        "SELECT r.*, l.name AS loc_name FROM core_rack r JOIN core_location l ON l.id = r.location_id
         WHERE r.is_active = 1 AND r.location_id = ? ORDER BY r.id"
    } else {
        "SELECT r.*, l.name AS loc_name FROM core_rack r JOIN core_location l ON l.id = r.location_id
         WHERE r.is_active = 1 ORDER BY r.id"
    };
    let query = sqlx::query(sql);
    let query = match loc_id {
        Some(l) => query.bind(l),
        None => query,
    };
    let rows = query.fetch_all(&state.pool).await.unwrap_or_default();
    let mut items = Vec::new();
    for r in &rows {
        items.push(format_rack(&state, r).await);
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn create_rack(State(state): State<AppState>, claims: Claims, axum::Json(p): axum::Json<Value>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let loc_id = p.get("location_id").and_then(Value::as_i64).unwrap_or(0);
    let loc_exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_location WHERE id = ?")
        .bind(loc_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if loc_exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let name = p.get("name").and_then(Value::as_str).unwrap_or("");
    let total_u = p.get("total_u").and_then(Value::as_i64).unwrap_or(42);
    let watts = p.get("max_power_watts").and_then(Value::as_i64).unwrap_or(5000);
    let weight = p.get("max_weight_kg").and_then(Value::as_f64).unwrap_or(800.0);
    let status = p.get("status").and_then(Value::as_str).unwrap_or("ONLINE");
    let notes = p.get("notes").and_then(Value::as_str).unwrap_or("");
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_rack (location_id, name, total_u, max_power_watts, max_weight_kg, status, notes, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(loc_id)
    .bind(name)
    .bind(total_u)
    .bind(watts)
    .bind(weight)
    .bind(status)
    .bind(notes)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => match rack_json(&state, r.last_insert_rowid()).await {
            Some(v) => axum::Json(v).into_response(),
            None => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
        },
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn elevation(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let Some(rack) = rack_json(&state, id).await else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let total_u = rack.get("total_u").and_then(Value::as_i64).unwrap_or(42);

    let mount_rows = sqlx::query(
        "SELECT * FROM core_rackmount WHERE rack_id = ? AND is_active = 1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let mut mounts = Vec::new();
    for m in &mount_rows {
        mounts.push(format_mount(&state, m).await);
    }

    // slot occupancy U1..Utotal
    let mut slot_map: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    for (idx, fm) in mounts.iter().enumerate() {
        let start = fm.get("start_u").and_then(Value::as_i64).unwrap_or(0);
        let h = fm.get("u_height").and_then(Value::as_i64).unwrap_or(1);
        for u in start..start + h {
            if u >= 1 && u <= total_u {
                slot_map.insert(u, idx);
            }
        }
    }
    let mut slots = Vec::new();
    for u in (1..=total_u).rev() {
        match slot_map.get(&u) {
            Some(&idx) => slots.push(json!({
                "u_slot": u,
                "is_occupied": true,
                "mount": mounts[idx],
            })),
            None => slots.push(json!({
                "u_slot": u,
                "is_occupied": false,
                "mount": Value::Null,
            })),
        }
    }

    // unmounted hardware candidates
    let mounted_assets: Vec<i64> = sqlx::query_scalar(
        "SELECT asset_id FROM core_rackmount WHERE is_active = 1 AND asset_id IS NOT NULL",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let mounted_devices: Vec<i64> = sqlx::query_scalar(
        "SELECT device_id FROM core_rackmount WHERE is_active = 1 AND device_id IS NOT NULL",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();

    let mut unmounted = Vec::new();
    let asset_rows = if mounted_assets.is_empty() {
        sqlx::query("SELECT id, name, category, asset_tag, serial_number FROM core_asset WHERE is_active = 1 ORDER BY id LIMIT 20")
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default()
    } else {
        let placeholders = mounted_assets.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, name, category, asset_tag, serial_number FROM core_asset
             WHERE is_active = 1 AND id NOT IN ({placeholders}) ORDER BY id LIMIT 20"
        );
        let mut q = sqlx::query(&sql);
        for a in &mounted_assets {
            q = q.bind(*a);
        }
        q.fetch_all(&state.pool).await.unwrap_or_default()
    };
    for a in &asset_rows {
        let name: String = a.try_get("name").unwrap_or_default();
        let lname = name.to_lowercase();
        let tag: String = a
            .try_get::<Option<String>, _>("asset_tag")
            .ok()
            .flatten()
            .or_else(|| {
                a.try_get::<Option<String>, _>("serial_number")
                    .ok()
                    .flatten()
            })
            .unwrap_or_else(|| format!("AST-{}", a.try_get::<i64, _>("id").unwrap_or(0)));
        unmounted.push(json!({
            "type": "ASSET",
            "id": a.try_get::<i64, _>("id").unwrap_or(0),
            "name": name,
            "category": a.try_get::<String, _>("category").unwrap_or_default(),
            "asset_tag": tag,
            "suggested_u": if lname.contains("server") || lname.contains("storage") { 2 } else { 1 },
            "suggested_watts": if lname.contains("server") { 350 } else { 120 },
        }));
    }
    let dev_rows = if mounted_devices.is_empty() {
        sqlx::query("SELECT id, hostname, ip_address, device_type FROM core_networkdevice WHERE is_active = 1 AND is_staged = 0 ORDER BY id LIMIT 20")
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default()
    } else {
        let placeholders = mounted_devices.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, hostname, ip_address, device_type FROM core_networkdevice
             WHERE is_active = 1 AND is_staged = 0 AND id NOT IN ({placeholders}) ORDER BY id LIMIT 20"
        );
        let mut q = sqlx::query(&sql);
        for d in &mounted_devices {
            q = q.bind(*d);
        }
        q.fetch_all(&state.pool).await.unwrap_or_default()
    };
    for d in &dev_rows {
        let hostname: Option<String> = d.try_get("hostname").unwrap_or(None);
        let ip: String = d.try_get("ip_address").unwrap_or_default();
        unmounted.push(json!({
            "type": "DEVICE",
            "id": d.try_get::<i64, _>("id").unwrap_or(0),
            "name": hostname.unwrap_or_else(|| format!("Network Device ({ip})")),
            "category": d.try_get::<String, _>("device_type").unwrap_or_default(),
            "asset_tag": ip,
            "suggested_u": 1,
            "suggested_watts": 150,
        }));
    }

    axum::Json(json!({
        "rack": rack,
        "slots": slots,
        "mounts": mounts,
        "unmounted_hardware": unmounted,
    }))
    .into_response()
}

async fn mount(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>, axum::Json(p): axum::Json<Value>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let Some(rack) = rack_json(&state, id).await else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let total_u = rack.get("total_u").and_then(Value::as_i64).unwrap_or(42);
    let start_u = p.get("start_u").and_then(Value::as_i64).unwrap_or(0);
    let u_height = p.get("u_height").and_then(Value::as_i64).unwrap_or(1);
    if start_u < 1 || start_u + u_height - 1 > total_u {
        return err(
            StatusCode::BAD_REQUEST,
            &format!("U-slot range U{start_u}-U{} is out of bounds for a {total_u}U rack.", start_u + u_height - 1),
        );
    }
    let target_end = start_u + u_height - 1;
    let existing = sqlx::query(
        "SELECT name, start_u, u_height FROM core_rackmount WHERE rack_id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    for em in &existing {
        let es: i64 = em.try_get("start_u").unwrap_or(0);
        let eh: i64 = em.try_get("u_height").unwrap_or(1);
        let ee = es + eh - 1;
        if start_u.max(es) <= target_end.min(ee) {
            let ename: String = em.try_get("name").unwrap_or_default();
            return err(
                StatusCode::BAD_REQUEST,
                &format!("Collision detected! Slot U{es}-U{ee} is already occupied by '{ename}'."),
            );
        }
    }

    let asset_id = p.get("asset_id").and_then(Value::as_i64);
    let device_id = p.get("device_id").and_then(Value::as_i64);
    let name = p.get("name").and_then(Value::as_str).unwrap_or("");
    let orientation = p.get("orientation").and_then(Value::as_str).unwrap_or("FRONT");
    let watts = p.get("power_draw_watts").and_then(Value::as_i64).unwrap_or(150);
    let notes = p.get("notes").and_then(Value::as_str).unwrap_or("");
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_rackmount (rack_id, asset_id, device_id, name, start_u, u_height,
            orientation, power_draw_watts, notes, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(id)
    .bind(asset_id)
    .bind(device_id)
    .bind(name)
    .bind(start_u)
    .bind(u_height)
    .bind(orientation)
    .bind(watts)
    .bind(notes)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let mid = r.last_insert_rowid();
            log_operation(
                &state.pool,
                "MOUNT_EQUIPMENT",
                "RACK_MOUNT",
                &mid.to_string(),
                json!({"rack_id": id, "name": name, "start_u": start_u, "u_height": u_height}),
            )
            .await;
            let row = sqlx::query("SELECT * FROM core_rackmount WHERE id = ?")
                .bind(mid)
                .fetch_one(&state.pool)
                .await;
            match row {
                Ok(m) => axum::Json(format_mount(&state, &m).await).into_response(),
                Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
            }
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn unmount(State(state): State<AppState>, claims: Claims, Path((rack_id, mount_id)): Path<(i64, i64)>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let mount = sqlx::query("SELECT * FROM core_rackmount WHERE id = ? AND rack_id = ? AND is_active = 1")
        .bind(mount_id)
        .bind(rack_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(m) = mount else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let name: String = m.try_get("name").unwrap_or_default();
    let start_u: i64 = m.try_get("start_u").unwrap_or(0);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_rackmount SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(mount_id)
        .execute(&state.pool)
        .await;
    log_operation(
        &state.pool,
        "UNMOUNT_EQUIPMENT",
        "RACK_MOUNT",
        &mount_id.to_string(),
        json!({"rack_id": rack_id, "name": name}),
    )
    .await;
    axum::Json(json!({
        "success": true,
        "message": format!("Unmounted '{name}' from U{start_u}."),
    }))
    .into_response()
}

async fn rack_ports(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_rack WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    // Patch panels with ports
    let panels = sqlx::query(
        "SELECT * FROM core_patchpanel WHERE rack_id = ? AND is_active = 1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let mut panels_data = Vec::new();
    for p in &panels {
        let pid: i64 = p.try_get("id").unwrap_or(0);
        let ports = sqlx::query("SELECT * FROM core_port WHERE patch_panel_id = ? ORDER BY port_number")
            .bind(pid)
            .fetch_all(&state.pool)
            .await
            .unwrap_or_default();
        let mut ports_list = Vec::new();
        for port in &ports {
            let port_id: i64 = port.try_get("id").unwrap_or(0);
            // find cable touching this port
            let cable = sqlx::query(
                "SELECT * FROM core_cablelink WHERE is_active = 1 AND (source_port_id = ? OR target_port_id = ?) LIMIT 1",
            )
            .bind(port_id)
            .bind(port_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
            let peer = match cable {
                Some(c) => {
                    let cid: i64 = c.try_get("id").unwrap_or(0);
                    let src: i64 = c.try_get("source_port_id").unwrap_or(0);
                    let other_id = if src == port_id {
                        c.try_get::<i64, _>("target_port_id").unwrap_or(0)
                    } else {
                        src
                    };
                    let label = sqlx::query_scalar::<_, String>(
                        "SELECT port_label FROM core_port WHERE id = ?",
                    )
                    .bind(other_id)
                    .fetch_optional(&state.pool)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                    Some(json!({
                        "cable_id": cid,
                        "peer_port_id": other_id,
                        "peer_label": label,
                        "cable_type": c.try_get::<String, _>("cable_type").unwrap_or_default(),
                        "color": c.try_get::<String, _>("color").unwrap_or_default(),
                        "length_m": c.try_get::<f64, _>("length_meters").unwrap_or(0.0),
                    }))
                }
                None => None,
            };
            ports_list.push(json!({
                "id": port_id,
                "port_number": port.try_get::<i64, _>("port_number").unwrap_or(0),
                "port_label": port.try_get::<String, _>("port_label").unwrap_or_default(),
                "port_type": port.try_get::<String, _>("port_type").unwrap_or_default(),
                "vlan_id": port.try_get::<i64, _>("vlan_id").unwrap_or(1),
                "speed_mbps": port.try_get::<i64, _>("speed_mbps").unwrap_or(1000),
                "status": port.try_get::<String, _>("status").unwrap_or_default(),
                "cable": peer,
            }));
        }
        panels_data.push(json!({
            "id": pid,
            "name": p.try_get::<String, _>("name").unwrap_or_default(),
            "start_u": p.try_get::<i64, _>("start_u").unwrap_or(40),
            "total_ports": p.try_get::<i64, _>("total_ports").unwrap_or(24),
            "category": p.try_get::<String, _>("category").unwrap_or_default(),
            "ports": ports_list,
        }));
    }

    // Cable links for this rack's panel ports
    let panel_ports: Vec<i64> = sqlx::query_scalar(
        "SELECT po.id FROM core_port po JOIN core_patchpanel pp ON pp.id = po.patch_panel_id
         WHERE pp.rack_id = ?",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let mut cables_data = Vec::new();
    for c in sqlx::query(
        "SELECT * FROM core_cablelink WHERE is_active = 1 ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default()
    {
        let src: i64 = c.try_get("source_port_id").unwrap_or(0);
        let tgt: i64 = c.try_get("target_port_id").unwrap_or(0);
        if panel_ports.contains(&src) || panel_ports.contains(&tgt) {
            let src_label = sqlx::query_scalar::<_, String>("SELECT port_label FROM core_port WHERE id = ?")
                .bind(src).fetch_optional(&state.pool).await.ok().flatten().unwrap_or_default();
            let tgt_label = sqlx::query_scalar::<_, String>("SELECT port_label FROM core_port WHERE id = ?")
                .bind(tgt).fetch_optional(&state.pool).await.ok().flatten().unwrap_or_default();
            cables_data.push(json!({
                "id": c.try_get::<i64, _>("id").unwrap_or(0),
                "source_port_id": src,
                "source_port_label": src_label,
                "target_port_id": tgt,
                "target_port_label": tgt_label,
                "cable_type": c.try_get::<String, _>("cable_type").unwrap_or_default(),
                "color": c.try_get::<String, _>("color").unwrap_or_default(),
                "length_meters": c.try_get::<f64, _>("length_meters").unwrap_or(0.0),
                "notes": c.try_get::<String, _>("notes").unwrap_or_default(),
            }));
        }
    }

    axum::Json(json!({
        "rack_id": id,
        "rack_name": rack_json(&state, id).await.and_then(|r| r.get("name").cloned()).unwrap_or(Value::Null),
        "patch_panels": panels_data,
        "cables": cables_data,
    }))
    .into_response()
}

async fn create_patch_panel(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>, axum::Json(p): axum::Json<Value>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_rack WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let name = p.get("name").and_then(Value::as_str).unwrap_or("");
    let start_u = p.get("start_u").and_then(Value::as_i64).unwrap_or(40);
    let total_ports = p.get("total_ports").and_then(Value::as_i64).unwrap_or(24);
    let category = p.get("category").and_then(Value::as_str).unwrap_or("Cat6A");
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_patchpanel (rack_id, name, start_u, total_ports, category, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(id)
    .bind(name)
    .bind(start_u)
    .bind(total_ports)
    .bind(category)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    let Ok(r) = res else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to create patch panel");
    };
    let pid = r.last_insert_rowid();
    for n in 1..=total_ports {
        let _ = sqlx::query(
            "INSERT INTO core_port (patch_panel_id, device_id, port_number, port_label, port_type, vlan_id, speed_mbps, status)
             VALUES (?, NULL, ?, ?, 'RJ45', 1, 1000, 'EMPTY')",
        )
        .bind(pid)
        .bind(n)
        .bind(format!("P{n:02}"))
        .execute(&state.pool)
        .await;
    }
    axum::Json(json!({"id": pid, "name": name, "total_ports": total_ports})).into_response()
}
