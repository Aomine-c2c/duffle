//! Port of routers/network.py — device CRUD (dual /network + /devices mounts),
//! topology graph, NOC summary, discovery scan/promote, quarantine,
//! auto-tickets, port maps, and connections.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};

use crate::auth::Claims;
use crate::db::{alias_fk_keys, err, log_operation, now_dt, pick, row_to_json, safe_fk_id};
use crate::rel::enrich_network_device;
use crate::scanner;
use crate::state::AppState;

const ND_COLS: &str = "id, ip_address, mac_address, hostname, vendor, device_type, status,
    last_seen, is_staged, mapped_asset_id, latency_ms, last_ping_at, consecutive_failures,
    open_ports, snmp_sys_descr, os_fingerprint, monitoring_enabled, is_rogue, quarantined,
    vlan_id, is_active, created_at, updated_at";

pub fn router() -> axum::Router<AppState> {
    // Static/discovery routes first (axum matches literals before params anyway)
    let r = axum::Router::new()
        .route("/devices/topology", axum::routing::get(topology))
        .route("/devices/noc/summary", axum::routing::get(noc_summary))
        .route("/devices/discovery/staged", axum::routing::get(staged_devices))
        .route("/devices/discovery/scan", axum::routing::post(trigger_scan))
        .route("/devices/discovery/status", axum::routing::get(discovery_status))
        .route(
            "/devices/discovery/promote/{id}",
            axum::routing::post(promote_device),
        )
        .route("/devices/poll-now", axum::routing::post(poll_now))
        .route("/network/poll-now", axum::routing::post(poll_now))
        .route("/devices/{id}/probe", axum::routing::post(probe_device))
        .route("/devices/{id}/quarantine", axum::routing::post(quarantine))
        .route("/devices/{id}/auto-ticket", axum::routing::post(auto_ticket))
        .route("/devices/{id}/ports", axum::routing::get(device_ports))
        .route("/network/{id}/ports", axum::routing::get(device_ports))
        // CRUD under both mounts
        .route(
            "/network",
            axum::routing::get(list_network).post(create_device),
        )
        .route(
            "/devices",
            axum::routing::get(list_devices).post(create_device),
        )
        .route(
            "/network/{id}",
            axum::routing::get(get_device)
                .patch(update_device)
                .delete(delete_device),
        )
        .route(
            "/devices/{id}",
            axum::routing::get(get_device)
                .patch(update_device)
                .delete(delete_device),
        )
        .route("/connections", axum::routing::get(list_connections).post(create_connection))
        .route(
            "/connections/{id}",
            axum::routing::get(get_connection).delete(delete_connection),
        );
    r
}

// ─── Row helpers ──────────────────────────────────────────────────────────────

async fn device_json(pool: &SqlitePool, id: i64) -> Option<Value> {
    let row = sqlx::query(&format!("SELECT {ND_COLS} FROM core_networkdevice WHERE id = ? AND is_active = 1"))
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    enrich_network_device(pool, &mut v).await;
    Some(v)
}

async fn device_rows(pool: &SqlitePool, staged_filter: Option<bool>) -> Vec<sqlx::sqlite::SqliteRow> {
    let sql = match staged_filter {
        Some(_staged) => format!(
            "SELECT {ND_COLS} FROM core_networkdevice WHERE is_staged = ? AND is_active = 1 ORDER BY id"
        ),
        None => format!("SELECT {ND_COLS} FROM core_networkdevice WHERE is_active = 1 ORDER BY id"),
    };
    let q = sqlx::query(&sql);
    let q = match staged_filter {
        Some(s) => q.bind(s),
        None => q,
    };
    q.fetch_all(pool).await.unwrap_or_default()
}

async fn device_list(state: &AppState, staged: Option<bool>) -> Response {
    let rows = device_rows(&state.pool, staged).await;
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
        enrich_network_device(&state.pool, v).await;
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn list_network(State(state): State<AppState>, _c: Claims) -> Response {
    device_list(&state, None).await
}

async fn list_devices(State(state): State<AppState>, _c: Claims) -> Response {
    device_list(&state, Some(false)).await
}

async fn staged_devices(State(state): State<AppState>, _c: Claims) -> Response {
    device_list(&state, Some(true)).await
}

async fn get_device(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match device_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

fn normalize_device(p: &Value) -> Value {
    let mut data = serde_json::Map::new();
    for (keys, col) in [
        (&["ip_address", "ipAddress"][..], "ip_address"),
        (&["mac_address", "macAddress"][..], "mac_address"),
        (&["hostname"][..], "hostname"),
        (&["vendor"][..], "vendor"),
        (&["device_type", "deviceType"][..], "device_type"),
        (&["status"][..], "status"),
        (&["is_staged", "isStaged"][..], "is_staged"),
        (&["snmp_sys_descr", "snmpSysDescr"][..], "snmp_sys_descr"),
        (&["os_fingerprint", "osFingerprint"][..], "os_fingerprint"),
        (&["monitoring_enabled", "monitoringEnabled"][..], "monitoring_enabled"),
    ] {
        if let Some(v) = pick(p, keys) {
            if !v.is_null() {
                data.insert(col.to_string(), v.clone());
            }
        }
    }
    if let Some(v) = pick(p, &["mapped_asset_id", "mappedAssetId"]) {
        if let Some(id) = safe_fk_id(v) {
            data.insert("mapped_asset_id".into(), Value::from(id));
        } else if v.is_null() {
            data.insert("mapped_asset_id".into(), Value::Null);
        }
    }
    if let Some(v) = pick(p, &["open_ports", "openPorts"]) {
        if !v.is_null() {
            data.insert("open_ports".into(), v.clone());
        }
    }
    Value::Object(data)
}

async fn insert_device(pool: &SqlitePool, data: &Value) -> Result<i64, sqlx::Error> {
    let now = now_dt();
    let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let s = |k: &str| get(k).as_str().map(str::to_string);
    let open_ports = match get("open_ports") {
        Value::Null => "[]".to_string(),
        Value::String(s) => s,
        other => other.to_string(),
    };
    let res = sqlx::query(
        "INSERT INTO core_networkdevice (ip_address, mac_address, hostname, vendor, device_type,
            status, last_seen, is_staged, mapped_asset_id, latency_ms, last_ping_at,
            consecutive_failures, open_ports, snmp_sys_descr, os_fingerprint,
            monitoring_enabled, is_rogue, quarantined, vlan_id, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0.0, NULL, 0, ?, ?, ?, ?, 0, 0, 1, 1, ?, ?)",
    )
    .bind(s("ip_address").unwrap_or_else(|| "127.0.0.1".into()))
    .bind(s("mac_address").unwrap_or_default())
    .bind(s("hostname"))
    .bind(s("vendor"))
    .bind(s("device_type").unwrap_or_else(|| "GENERIC".into()))
    .bind(s("status").unwrap_or_else(|| "ONLINE".into()))
    .bind(&now)
    .bind(get("is_staged").as_bool().unwrap_or(false))
    .bind(get("mapped_asset_id").as_i64())
    .bind(&open_ports)
    .bind(s("snmp_sys_descr").unwrap_or_default())
    .bind(s("os_fingerprint").unwrap_or_default())
    .bind(get("monitoring_enabled").as_bool().unwrap_or(true))
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

async fn create_device(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let data = normalize_device(&payload);
    match insert_device(&state.pool, &data).await {
        Ok(id) => {
            log_operation(
                &state.pool,
                "CREATE",
                "NetworkDevice",
                &id.to_string(),
                json!({
                    "ip": data.get("ip_address"),
                    "mac": data.get("mac_address"),
                    "hostname": data.get("hostname"),
                }),
            )
            .await;
            get_device(State(state), _c, Path(id)).await
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_device(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(payload): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_networkdevice WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let data = normalize_device(&payload);
    let now = now_dt();
    let s = |k: &str| data.get(k).and_then(Value::as_str).map(str::to_string);
    let open_ports_str = data.get("open_ports").map(|v| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let mapped_set = data.get("mapped_asset_id").is_some();
    let _ = sqlx::query(
        "UPDATE core_networkdevice SET
            ip_address = COALESCE(?, ip_address),
            mac_address = COALESCE(?, mac_address),
            hostname = COALESCE(?, hostname),
            vendor = COALESCE(?, vendor),
            device_type = COALESCE(?, device_type),
            status = COALESCE(?, status),
            is_staged = COALESCE(?, is_staged),
            snmp_sys_descr = COALESCE(?, snmp_sys_descr),
            os_fingerprint = COALESCE(?, os_fingerprint),
            monitoring_enabled = COALESCE(?, monitoring_enabled),
            mapped_asset_id = CASE WHEN ? THEN ? ELSE mapped_asset_id END,
            open_ports = COALESCE(?, open_ports),
            updated_at = ?
         WHERE id = ?",
    )
    .bind(s("ip_address"))
    .bind(s("mac_address"))
    .bind(s("hostname"))
    .bind(s("vendor"))
    .bind(s("device_type"))
    .bind(s("status"))
    .bind(data.get("is_staged").and_then(Value::as_bool))
    .bind(s("snmp_sys_descr"))
    .bind(s("os_fingerprint"))
    .bind(data.get("monitoring_enabled").and_then(Value::as_bool))
    .bind(mapped_set)
    .bind(data.get("mapped_asset_id").and_then(Value::as_i64))
    .bind(open_ports_str)
    .bind(&now)
    .bind(id)
    .execute(&state.pool)
    .await;
    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    let status = device_json(&state.pool, id).await.and_then(|v| v.get("status").cloned());
    log_operation(
        &state.pool,
        "UPDATE",
        "NetworkDevice",
        &id.to_string(),
        json!({"updated_fields": keys, "status": status}),
    )
    .await;
    get_device(State(state), _c, Path(id)).await
}

async fn delete_device(State(state): State<AppState>, claims: Claims, Path(id): Path<i64>) -> Response {
    if !crate::auth::is_admin(&claims) {
        return crate::auth::forbidden();
    }
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_networkdevice WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let ip = sqlx::query_scalar::<_, String>("SELECT ip_address FROM core_networkdevice WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap_or_default();
    let mac = sqlx::query_scalar::<_, String>("SELECT mac_address FROM core_networkdevice WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap_or_default();
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_networkdevice SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    log_operation(
        &state.pool,
        "DELETE",
        "NetworkDevice",
        &id.to_string(),
        json!({"ip": ip, "mac": mac}),
    )
    .await;
    axum::Json(json!({ "success": true })).into_response()
}

// ─── Topology ─────────────────────────────────────────────────────────────────

async fn topology(State(state): State<AppState>, _c: Claims) -> Response {
    let devices = device_rows(&state.pool, Some(false)).await;
    let mut nodes = Vec::new();
    let mut gateway_id: Option<i64> = None;
    let mut core_switches: Vec<i64> = Vec::new();

    for row in &devices {
        let v0 = row_to_json(row);
        let get = |k: &str| v0.get(k).cloned().unwrap_or(Value::Null);
        let id = get("id").as_i64().unwrap_or(0);
        let ip = get("ip_address").as_str().unwrap_or("").to_string();
        let dtype = get("device_type").as_str().unwrap_or("").to_uppercase();
        let mut cluster = "ENDPOINT";
        if dtype == "ROUTER" || ip.ends_with(".1") {
            cluster = "GATEWAY";
            if gateway_id.is_none() {
                gateway_id = Some(id);
            }
        } else if dtype == "SWITCH" {
            cluster = "CORE_SWITCH";
            core_switches.push(id);
        } else if dtype == "ACCESS_POINT" {
            cluster = "ACCESS_POINT";
        } else if dtype == "SERVER" {
            cluster = "SERVER";
        } else if dtype == "CAMERA" {
            cluster = "CAMERA";
        } else if dtype == "PRINTER" {
            cluster = "PRINTER";
        }

        // mapped asset name for label / asset_tag
        let mapped_id = get("mapped_asset_id").as_i64();
        let (asset_name, asset_tag) = match mapped_id {
            Some(aid) => {
                let r = sqlx::query("SELECT name, asset_tag FROM core_asset WHERE id = ?")
                    .bind(aid)
                    .fetch_optional(&state.pool)
                    .await
                    .ok()
                    .flatten();
                match r {
                    Some(r) => (
                        r.try_get::<Option<String>, _>("name").ok().flatten(),
                        r.try_get::<Option<String>, _>("asset_tag").ok().flatten(),
                    ),
                    None => (None, None),
                }
            }
            None => (None, None),
        };
        let hostname = get("hostname").as_str().map(str::to_string);
        let label = hostname
            .or(asset_name)
            .unwrap_or_else(|| ip.clone());

        nodes.push(json!({
            "id": id,
            "label": label,
            "ip_address": ip,
            "mac_address": get("mac_address"),
            "device_type": if dtype.is_empty() { "GENERIC" } else { dtype.as_str() },
            "status": get("status").as_str().unwrap_or("ONLINE"),
            "latency_ms": get("latency_ms"),
            "vlan_id": get("vlan_id").as_i64().unwrap_or(1),
            "is_rogue": get("is_rogue").as_bool().unwrap_or(false),
            "quarantined": get("quarantined").as_bool().unwrap_or(false),
            "open_ports": serde_json::from_str::<Value>(get("open_ports").as_str().unwrap_or("[]")).unwrap_or(json!([])),
            "vendor": get("vendor").as_str().unwrap_or("Generic"),
            "cluster": cluster,
            "asset_tag": asset_tag,
        }));
    }

    if gateway_id.is_none() && !nodes.is_empty() {
        gateway_id = nodes.first().and_then(|n| n.get("id").and_then(Value::as_i64));
    }

    let mut links: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<(i64, i64)> = std::collections::HashSet::new();

    // Explicit connections
    let conns = sqlx::query(
        "SELECT c.id, c.source_device_id, c.target_device_id, c.port, c.speed
         FROM core_connection c",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    for c in &conns {
        let src: Option<i64> = c.try_get("source_device_id").unwrap_or(None);
        let tgt: Option<i64> = c.try_get("target_device_id").unwrap_or(None);
        if let (Some(s), Some(t)) = (src, tgt) {
            let key = if s < t { (s, t) } else { (t, s) };
            if seen.insert(key) {
                let speed: Option<String> = c.try_get("speed").unwrap_or(None);
                let port: Option<String> = c.try_get("port").unwrap_or(None);
                let speed_s = speed.unwrap_or_default().to_lowercase();
                links.push(json!({
                    "id": format!("link-{}", c.try_get::<i64,_>("id").unwrap_or(0)),
                    "source": s,
                    "target": t,
                    "link_type": if speed_s.contains("fiber") { "FIBER" } else { "ETHERNET" },
                    "speed_mbps": if speed_s.contains("10") { 10000 } else { 1000 },
                    "status": "ACTIVE",
                    "traffic_load_pct": 45,
                    "port_source_label": port.unwrap_or_else(|| "P01".into()),
                    "port_target_label": "Uplink",
                }));
            }
        }
    }

    // Inferred hierarchy
    if let Some(gw) = gateway_id {
        for &sw in &core_switches {
            if sw != gw {
                let key = if gw < sw { (gw, sw) } else { (sw, gw) };
                if seen.insert(key) {
                    links.push(json!({
                        "id": format!("tree-gw-{sw}"),
                        "source": gw,
                        "target": sw,
                        "link_type": "FIBER",
                        "speed_mbps": 10000,
                        "status": "ACTIVE",
                        "traffic_load_pct": 65,
                        "port_source_label": "Trunk-01",
                        "port_target_label": "Uplink",
                    }));
                }
            }
        }
        let hub = core_switches.first().copied().unwrap_or(gw);
        for d in &devices {
            let id = row_to_json(d).get("id").and_then(Value::as_i64).unwrap_or(0);
            if id != gw && !core_switches.contains(&id) {
                let key = if hub < id { (hub, id) } else { (id, hub) };
                if seen.insert(key) {
                    let dj = row_to_json(d);
                    let dtype = dj.get("device_type").and_then(Value::as_str).unwrap_or("");
                    let hostname = dj.get("hostname").and_then(Value::as_str).unwrap_or("").to_lowercase();
                    let status = dj.get("status").and_then(Value::as_str).unwrap_or("ONLINE");
                    let is_wireless = dtype == "ACCESS_POINT" || hostname.contains("wifi");
                    links.push(json!({
                        "id": format!("tree-sw-{id}"),
                        "source": hub,
                        "target": id,
                        "link_type": if is_wireless { "WIRELESS" } else { "ETHERNET" },
                        "speed_mbps": 1000,
                        "status": if status == "ONLINE" { "ACTIVE" } else { "DEGRADED" },
                        "traffic_load_pct": 25,
                        "port_source_label": format!("P{:02}", id % 24 + 1),
                        "port_target_label": "Eth0",
                    }));
                }
            }
        }
    }

    axum::Json(json!({
        "nodes": nodes,
        "links": links,
        "total_nodes": nodes.len(),
        "total_links": links.len(),
        "gateway_node_id": gateway_id,
    }))
    .into_response()
}

async fn noc_summary(State(state): State<AppState>, _c: Claims) -> Response {
    let devices = device_rows(&state.pool, Some(false)).await;
    let mut total = 0usize;
    let mut online = 0usize;
    let mut degraded = 0usize;
    let mut offline = 0usize;
    let mut latencies: Vec<f64> = Vec::new();
    let mut gateway_status: Option<String> = None;
    let mut latest_ping: Option<String> = None;

    for row in &devices {
        let v = row_to_json(row);
        let status = v.get("status").and_then(Value::as_str).unwrap_or("");
        total += 1;
        match status {
            "ONLINE" => {
                online += 1;
                if let Some(l) = v.get("latency_ms").and_then(Value::as_f64) {
                    if l > 0.0 {
                        latencies.push(l);
                    }
                }
            }
            "DEGRADED" => degraded += 1,
            "OFFLINE" | "DOWN" => offline += 1,
            _ => {}
        }
        let dtype = v.get("device_type").and_then(Value::as_str).unwrap_or("").to_uppercase();
        let ip = v.get("ip_address").and_then(Value::as_str).unwrap_or("");
        if gateway_status.is_none() && (dtype == "ROUTER" || ip.ends_with(".1")) {
            gateway_status = Some(status.to_string());
        }
        if let Some(p) = v.get("last_ping_at").and_then(Value::as_str) {
            if latest_ping.as_ref().map(|l| p > l.as_str()).unwrap_or(true) {
                latest_ping = Some(p.to_string());
            }
        }
    }

    let rogue: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM core_networkdevice WHERE is_rogue = 1")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    let quarantined: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM core_networkdevice WHERE quarantined = 1")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);

    let avg = if latencies.is_empty() {
        2.4
    } else {
        let s: f64 = latencies.iter().sum();
        ((s / latencies.len() as f64) * 100.0).round() / 100.0
    };
    let gw = gateway_status.unwrap_or_else(|| {
        if online > 0 { "ONLINE".into() } else { "OFFLINE".into() }
    });
    axum::Json(json!({
        "total_managed": total,
        "online_count": online,
        "degraded_count": degraded,
        "offline_count": offline,
        "rogue_count": rogue,
        "quarantined_count": quarantined,
        "average_latency_ms": avg,
        "gateway_status": gw,
        "last_sweep_at": latest_ping.unwrap_or_else(now_dt),
    }))
    .into_response()
}

// ─── Discovery ────────────────────────────────────────────────────────────────

async fn trigger_scan(State(state): State<AppState>, axum::Json(payload): axum::Json<Value>) -> Response {
    // Batch ingest path
    if let Some(devs) = payload.get("devices").and_then(Value::as_array) {
        if !devs.is_empty() {
            let mut created = 0usize;
            for d in devs {
                let mac = d.get("mac_address").and_then(Value::as_str);
                let Some(mac) = mac.filter(|m| !m.is_empty()) else { continue };
                let ip = d.get("ip_address").and_then(Value::as_str).unwrap_or("127.0.0.1");
                let hostname = d
                    .get("hostname")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("host-{}", ip.replace('.', "-")));
                let vendor = d.get("vendor").and_then(Value::as_str).unwrap_or("Generic");
                let exists: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM core_networkdevice WHERE mac_address = ? LIMIT 1",
                )
                .bind(mac)
                .fetch_optional(&state.pool)
                .await
                .unwrap_or(None);
                if exists.is_none() {
                    let now = now_dt();
                    let _ = sqlx::query(
                        "INSERT INTO core_networkdevice (ip_address, mac_address, hostname, vendor,
                            device_type, status, last_seen, is_staged, latency_ms,
                            consecutive_failures, open_ports, snmp_sys_descr, os_fingerprint,
                            monitoring_enabled, is_rogue, quarantined, vlan_id, is_active,
                            created_at, updated_at)
                         VALUES (?, ?, ?, ?, 'GENERIC', 'ONLINE', ?, 1, 0.0, 0, '[]', '', '', 1, 0, 0, 1, 1, ?, ?)",
                    )
                    .bind(ip)
                    .bind(mac)
                    .bind(&hostname)
                    .bind(vendor)
                    .bind(&now)
                    .bind(&now)
                    .bind(&now)
                    .execute(&state.pool)
                    .await;
                    created += 1;
                }
            }
            return axum::Json(json!({
                "message": format!("Scan complete. {created} device(s) staged."),
                "job_id": "batch_direct",
            }))
            .into_response();
        }
    }

    let subnet = payload
        .get("subnet")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("192.168.1.0/24")
        .to_string();
    let job_id = scanner::start_subnet_scan(state.pool.clone(), state.scan_jobs.clone(), &subnet).await;
    axum::Json(json!({
        "message": format!("Subnet scan initiated on {subnet}"),
        "job_id": job_id,
        "subnet": subnet,
        "status": "RUNNING",
    }))
    .into_response()
}

async fn discovery_status(State(state): State<AppState>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> Response {
    let job_id = q.get("job_id").map(String::as_str);
    axum::Json(scanner::get_scan_status(&state.scan_jobs, job_id).await).into_response()
}

async fn promote_device(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, payload: Option<axum::Json<Value>>) -> Response {
    let payload = payload.map(|j| j.0).unwrap_or_else(|| json!({}));
    let Some(mut dev) = device_json(&state.pool, id).await else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    // unstage
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_networkdevice SET is_staged = 0, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;

    let mapped = dev.get("mapped_asset_id").and_then(Value::as_i64);
    if mapped.is_none() {
        let dtype = dev.get("device_type").and_then(Value::as_str).unwrap_or("");
        let category = payload
            .get("asset_category")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| match dtype {
                "SWITCH" => "Network Switch".into(),
                "ROUTER" => "Router".into(),
                "SERVER" => "Server".into(),
                "PRINTER" => "Printer".into(),
                _ => "Hardware Asset".into(),
            });
        let tag = payload
            .get("asset_tag")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("AST-NET-{id:04}"));
        let vendor = dev.get("vendor").and_then(Value::as_str).unwrap_or("Generic Vendor");
        let name = payload
            .get("asset_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| dev.get("hostname").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| format!("{vendor} {category}"));
        let ip = dev.get("ip_address").and_then(Value::as_str).unwrap_or("");
        let mac = dev.get("mac_address").and_then(Value::as_str).unwrap_or("");
        let loc_id = payload.get("location_id").and_then(safe_fk_id);

        let res = sqlx::query(
            "INSERT INTO core_asset (name, category, status, make, model, serial_number, asset_tag,
                ip_address, mac_address, assigned_to_id, location_id, purchase_date, warranty_expiry,
                notes, specs, is_active, created_at, updated_at)
             VALUES (?, ?, 'ACTIVE', ?, NULL, NULL, ?, ?, ?, NULL, ?, NULL, NULL, NULL, NULL, 1, ?, ?)",
        )
        .bind(&name)
        .bind(&category)
        .bind(vendor)
        .bind(&tag)
        .bind(ip)
        .bind(mac)
        .bind(loc_id)
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await;
        if let Ok(r) = res {
            let aid = r.last_insert_rowid();
            let _ = sqlx::query("UPDATE core_networkdevice SET mapped_asset_id = ? WHERE id = ?")
                .bind(aid)
                .bind(id)
                .execute(&state.pool)
                .await;
        }
    }

    log_operation(
        &state.pool,
        "PROMOTE",
        "NetworkDevice",
        &id.to_string(),
        json!({
            "ip": dev.get("ip_address"),
            "mac": dev.get("mac_address"),
            "asset_id": sqlx::query_scalar::<_, Option<i64>>("SELECT mapped_asset_id FROM core_networkdevice WHERE id = ?")
                .bind(id).fetch_one(&state.pool).await.unwrap_or(None),
        }),
    )
    .await;
    let _ = &mut dev;
    get_device(State(state), _c, Path(id)).await
}

async fn poll_now(State(state): State<AppState>, _c: Claims) -> Response {
    let results = scanner::poll_all_managed_devices(&state.pool).await;
    let polled = results.get("polled_count").and_then(Value::as_u64).unwrap_or(0);
    let on = results.get("online_count").and_then(Value::as_u64).unwrap_or(0);
    let deg = results.get("degraded_count").and_then(Value::as_u64).unwrap_or(0);
    let off = results.get("offline_count").and_then(Value::as_u64).unwrap_or(0);
    axum::Json(json!({
        "success": true,
        "message": format!("Polled {polled} device(s). {on} online, {deg} degraded, {off} offline."),
        "details": results,
    }))
    .into_response()
}

async fn probe_device(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match scanner::probe_single_device(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn quarantine(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, payload: Option<axum::Json<Value>>) -> Response {
    let payload = payload.map(|j| j.0).unwrap_or_else(|| json!({}));
    let row = sqlx::query("SELECT id, ip_address, mac_address, quarantined FROM core_networkdevice WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(r) = row else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let ip: String = r.try_get("ip_address").unwrap_or_default();
    let mac: String = r.try_get("mac_address").unwrap_or_default();
    let was: bool = r.try_get("quarantined").unwrap_or(false);
    let now = now_dt();
    let _ = sqlx::query("UPDATE core_networkdevice SET quarantined = ?, updated_at = ? WHERE id = ?")
        .bind(!was)
        .bind(&now)
        .bind(id)
        .execute(&state.pool)
        .await;
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("NOC manual action");
    log_operation(
        &state.pool,
        if !was { "QUARANTINE" } else { "UNQUARANTINE" },
        "NetworkDevice",
        &id.to_string(),
        json!({"ip": ip, "mac": mac, "reason": reason}),
    )
    .await;
    axum::Json(json!({
        "success": true,
        "quarantined": !was,
        "message": format!("Device {ip} has been {}.", if !was { "quarantined" } else { "released from quarantine" }),
    }))
    .into_response()
}

async fn auto_ticket(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, payload: Option<axum::Json<Value>>) -> Response {
    let payload = payload.map(|j| j.0).unwrap_or_else(|| json!({}));
    let row = sqlx::query(
        "SELECT id, ip_address, mac_address, vendor, open_ports, quarantined, mapped_asset_id, hostname
         FROM core_networkdevice WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some(d) = row else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let ip: String = d.try_get("ip_address").unwrap_or_default();
    let mac: String = d.try_get("mac_address").unwrap_or_default();
    let vendor: Option<String> = d.try_get("vendor").unwrap_or(None);
    let open_ports: String = d.try_get("open_ports").unwrap_or_else(|_| "[]".into());
    let quarantined: bool = d.try_get("quarantined").unwrap_or(false);
    let mapped: Option<i64> = d.try_get("mapped_asset_id").unwrap_or(None);
    let priority = payload.get("priority").and_then(Value::as_str).unwrap_or("HIGH");
    let notes = payload.get("notes").and_then(Value::as_str);

    let title = format!("[SECURITY ALERT] Rogue Device Detected on Subnet: {ip}");
    let desc = format!(
        "Automated Intrusion & Rogue Device Alert from Network Operations Center (NOC):\n\n\
         • IP Address: {ip}\n• MAC Address: {mac}\n• Vendor: {}\n• Detected Open Ports: {open_ports}\n\
         • Quarantine Status: {}\n\nTechnician Notes: {}",
        vendor.clone().unwrap_or_else(|| "Unknown".into()),
        if quarantined { "Quarantined" } else { "Active / Exposed" },
        notes.unwrap_or("Unrecognized MAC signature. Investigate physical switch port or authorize asset."),
    );
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_ticket (title, description, status, priority, category, asset_id,
            created_at, department, location, assigned_to_id, due_date, is_active,
            requester_id, updated_at, is_anonymous, location_details, reporter_email,
            reporter_name, reporter_phone, tracking_code)
         VALUES (?, ?, 'NEW', ?, 'NETWORK', ?, ?, NULL, NULL, NULL, NULL, 1, NULL, ?, 0, NULL, NULL, NULL, NULL, NULL)",
    )
    .bind(&title)
    .bind(&desc)
    .bind(priority)
    .bind(mapped.map(|a| a.to_string()))
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let tid = r.last_insert_rowid();
            let tracking: Option<String> = sqlx::query_scalar(
                "SELECT tracking_code FROM core_ticket WHERE id = ?",
            )
            .bind(tid)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(None);
            log_operation(
                &state.pool,
                "CREATE_SECURITY_TICKET",
                "Ticket",
                &tid.to_string(),
                json!({"ticket_id": tid, "device_id": id, "ip": ip}),
            )
            .await;
            axum::Json(json!({
                "success": true,
                "ticket_id": tid,
                "tracking_code": tracking,
                "message": format!("Security Incident Ticket #{tid} created successfully."),
            }))
            .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

// ─── Ports ────────────────────────────────────────────────────────────────────

async fn device_ports(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_networkdevice WHERE id = ? AND is_active = 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let conns = sqlx::query(
        "SELECT c.port, c.speed, td.hostname, td.status AS tstatus, td.mac_address AS tmac,
                a.name AS aname
         FROM core_connection c
         JOIN core_networkdevice td ON td.id = c.target_device_id
         LEFT JOIN core_asset a ON a.id = td.mapped_asset_id
         WHERE c.source_device_id = ?",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();

    let mut ports = Vec::new();
    for i in 1..=24 {
        let conn = conns.iter().find(|c| {
            c.try_get::<Option<String>, _>("port").ok().flatten().as_deref() == Some(i.to_string().as_str())
        }).or_else(|| conns.get((i - 1) as usize));
        match conn {
            Some(c) => {
                let target_name: Option<String> = c
                    .try_get::<Option<String>, _>("hostname")
                    .ok()
                    .flatten()
                    .or_else(|| c.try_get::<Option<String>, _>("aname").ok().flatten())
                    .or_else(|| c.try_get::<Option<String>, _>("tmac").ok().flatten());
                let tstatus: Option<String> = c.try_get("tstatus").unwrap_or(None);
                let speed: Option<String> = c.try_get("speed").unwrap_or(None);
                ports.push(json!({
                    "num": i,
                    "status": tstatus.map(|s| s.to_lowercase()).unwrap_or_else(|| "online".into()),
                    "speed": speed.unwrap_or_else(|| "1 Gbps".into()),
                    "vlan": format!("VLAN {} (Data)", if i <= 12 { 10 } else { 20 }),
                    "device": target_name.unwrap_or_else(|| "Unconnected".into()),
                    "rxMbps": 0.0,
                    "txMbps": 0.0,
                }));
            }
            None => {
                ports.push(json!({
                    "num": i,
                    "status": "idle",
                    "speed": "Off",
                    "vlan": format!("VLAN {} (Data)", if i <= 12 { 10 } else { 20 }),
                    "device": "Unconnected",
                    "rxMbps": 0.0,
                    "txMbps": 0.0,
                }));
            }
        }
    }
    axum::Json(Value::Array(ports)).into_response()
}

// ─── Connections ──────────────────────────────────────────────────────────────

async fn conn_json(pool: &SqlitePool, id: i64) -> Option<Value> {
    let row = sqlx::query("SELECT * FROM core_connection WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    crate::rel::enrich_connection(pool, &mut v).await;
    Some(v)
}

async fn list_connections(State(state): State<AppState>, _c: Claims) -> Response {
    let rows = sqlx::query("SELECT * FROM core_connection ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    let mut items: Vec<Value> = rows.iter().map(row_to_json).collect();
    for v in items.iter_mut() {
        alias_fk_keys(v);
        crate::rel::enrich_connection(&state.pool, v).await;
    }
    axum::Json(Value::Array(items)).into_response()
}

async fn get_connection(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    match conn_json(&state.pool, id).await {
        Some(v) => axum::Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn create_connection(State(state): State<AppState>, _c: Claims, axum::Json(payload): axum::Json<Value>) -> Response {
    let src = pick(&payload, &["source_device_id", "sourceDeviceId", "source_device"])
        .and_then(safe_fk_id);
    let tgt = pick(&payload, &["target_device_id", "targetDeviceId", "target_device"])
        .and_then(safe_fk_id);
    let res = sqlx::query(
        "INSERT INTO core_connection (source_device_id, target_device_id, port, speed, status)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(src)
    .bind(tgt)
    .bind(payload.get("port").and_then(Value::as_str))
    .bind(payload.get("speed").and_then(Value::as_str))
    .bind(payload.get("status").and_then(Value::as_str).unwrap_or("ACTIVE"))
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => match conn_json(&state.pool, r.last_insert_rowid()).await {
            Some(v) => axum::Json(v).into_response(),
            None => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
        },
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn delete_connection(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_connection WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let _ = sqlx::query("DELETE FROM core_connection WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await;
    axum::Json(json!({ "success": true })).into_response()
}
