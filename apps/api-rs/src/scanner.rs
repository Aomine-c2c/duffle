//! Port of core/network_scanner.py — async subnet discovery, host probing,
//! managed-device polling and on-demand probes.
//!
//! Job state lives in AppState.scan_jobs as JSON values mirroring
//! ActiveScanJob.to_dict().

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};
use tokio::sync::Mutex;

pub type ScanJobs = Arc<Mutex<HashMap<String, Value>>>;

const OUI_VENDOR_MAP: &[(&str, &str)] = &[
    ("00:00:0C", "Cisco Systems"),
    ("00:01:42", "Cisco Systems"),
    ("00:1A:A0", "Dell Inc."),
    ("00:14:22", "Dell Inc."),
    ("B8:27:EB", "Raspberry Pi Foundation"),
    ("DC:A6:32", "Raspberry Pi Foundation"),
    ("E4:5F:01", "Raspberry Pi Foundation"),
    ("00:0C:29", "VMware, Inc."),
    ("00:50:56", "VMware, Inc."),
    ("3C:D9:2B", "Hewlett Packard"),
    ("70:5A:0F", "HP Inc."),
    ("00:11:32", "Synology Inc."),
    ("00:1B:67", "Cisco-Linksys"),
    ("24:A4:3C", "Ubiquiti Inc."),
    ("B4:FB:E4", "Ubiquiti Inc."),
    ("F0:9F:C2", "Ubiquiti Inc."),
    ("00:15:5D", "Microsoft Corporation"),
    ("00:1C:42", "Parallels, Inc."),
    ("00:25:90", "Super Micro Computer"),
    ("AC:DE:48", "Apple, Inc."),
    ("F0:18:98", "Apple, Inc."),
    ("00:26:B9", "Dell Inc."),
    ("48:2C:67", "TP-Link Corporation"),
    ("50:C7:BF", "TP-Link Corporation"),
    ("00:18:FE", "Hewlett Packard Enterprise"),
    ("00:21:B7", "Lexmark International"),
    ("00:00:48", "Epson Corporation"),
];

const SIGNATURE_PORTS: &[(u16, &str)] = &[
    (22, "SSH"),
    (80, "HTTP"),
    (443, "HTTPS"),
    (554, "RTSP"),
    (161, "SNMP"),
    (3389, "RDP"),
    (445, "SMB"),
    (9100, "PRINTER_RAW"),
];

pub fn resolve_vendor_by_mac(mac: Option<&str>) -> String {
    let Some(mac) = mac else { return "Generic Vendor".into() };
    let clean = mac.replace('-', ":").to_uppercase();
    let prefix = &clean[..8.min(clean.len())];
    OUI_VENDOR_MAP
        .iter()
        .find(|(p, _)| *p == prefix)
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| "Generic Vendor".into())
}

/// Parse MAC from `arp -n <ip>` output.
async fn get_mac_from_arp(ip: &str) -> Option<String> {
    let out = tokio::process::Command::new("arp")
        .arg("-n")
        .arg(ip)
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    extract_mac(&text)
}

fn extract_mac(text: &str) -> Option<String> {
    let b = text.as_bytes();
    for i in 0..b.len().saturating_sub(16) {
        let window = &text[i..i + 17];
        let bytes = window.as_bytes();
        let ok = bytes[2] == b':'
            && bytes[5] == b':'
            && bytes[8] == b':'
            && bytes[11] == b':'
            && bytes[14] == b':'
            && bytes.iter().enumerate().all(|(j, &c)| {
                j == 2 || j == 5 || j == 8 || j == 11 || j == 14
                    || c.is_ascii_hexdigit()
            });
        if ok {
            return Some(window.to_uppercase());
        }
    }
    None
}

async fn probe_port(ip: &str, port: u16, service: &str, timeout: Duration) -> Option<Value> {
    let addr = format!("{ip}:{port}");
    let start = Instant::now();
    let res = tokio::time::timeout(timeout, tokio::net::TcpStream::connect(&addr)).await;
    match res {
        Ok(Ok(_stream)) => Some(json!({
            "port": port,
            "service": service,
            "latency_ms": (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
        })),
        _ => None,
    }
}

async fn ping_alive(ip: &str) -> bool {
    let start = Instant::now();
    let res = tokio::process::Command::new("ping")
        .arg("-c")
        .arg("1")
        .arg("-W")
        .arg("1")
        .arg(ip)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    let _ = start;
    matches!(res, Ok(s) if s.success())
}

/// probe_host — availability, latency, signature ports, hostname, MAC, vendor.
pub async fn probe_host(pool: &SqlitePool, ip: &str, timeout_ms: u64) -> Option<Value> {
    let timeout = Duration::from_millis(timeout_ms);

    // Parallel TCP probes across signature ports
    let mut handles = Vec::new();
    for &(port, service) in SIGNATURE_PORTS {
        let ip = ip.to_string();
        let service = service.to_string();
        handles.push(tokio::spawn(async move {
            probe_port(&ip, port, &service, timeout).await
        }));
    }
    let mut open_ports = Vec::new();
    let mut min_latency: Option<f64> = None;
    for h in handles {
        if let Ok(Some(res)) = h.await {
            if let Some(lat) = res.get("latency_ms").and_then(Value::as_f64) {
                min_latency = Some(match min_latency {
                    Some(m) => m.min(lat),
                    None => lat,
                });
            }
            open_ports.push(res);
        }
    }

    let mut is_alive = !open_ports.is_empty();
    if !is_alive && ping_alive(ip).await {
        is_alive = true;
        min_latency = Some(1.0);
    }
    if !is_alive {
        return None;
    }

    // Reverse DNS hostname (best effort via getent)
    let hostname = tokio::process::Command::new("getent")
        .arg("hosts")
        .arg(ip)
        .output()
        .await
        .ok()
        .and_then(|o| {
            let t = String::from_utf8_lossy(&o.stdout).to_string();
            t.split_whitespace().nth(1).map(str::to_string)
        })
        .filter(|h| !h.is_empty() && !h.starts_with("localhost"));

    let mac = match get_mac_from_arp(ip).await {
        Some(m) => m,
        None => {
            let last = ip.rsplit('.').next().unwrap_or("1");
            let octet: u32 = last.parse().unwrap_or(1);
            format!("02:00:00:00:00:{:02X}", octet % 256)
        }
    };
    let vendor = resolve_vendor_by_mac(Some(&mac));

    // Device type classification
    let port_nums: Vec<u16> = open_ports
        .iter()
        .filter_map(|p| p.get("port").and_then(Value::as_u64).map(|n| n as u16))
        .collect();
    let has = |p: u16| port_nums.contains(&p);
    let device_type = if has(554) {
        "CAMERA"
    } else if has(9100) {
        "PRINTER"
    } else if has(161)
        || (has(22) && (vendor.contains("Cisco") || vendor.contains("Ubiquiti") || vendor.contains("TP-Link")))
    {
        "SWITCH"
    } else if vendor.contains("Ubiquiti") && (has(80) || has(443)) {
        "ACCESS_POINT"
    } else if has(445) || has(3389) || (has(22) && (has(80) || has(443))) {
        "SERVER"
    } else if has(80) || has(443) {
        "ROUTER"
    } else {
        "WORKSTATION"
    };

    // Rogue check: MAC known in Asset or managed (non-staged, non-rogue) device?
    let known_asset: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_asset WHERE UPPER(mac_address) = UPPER(?) LIMIT 1",
    )
    .bind(&mac)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);
    let known_managed: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM core_networkdevice WHERE UPPER(mac_address) = UPPER(?) AND is_staged = 0 AND is_rogue = 0 LIMIT 1",
    )
    .bind(&mac)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);
    let is_rogue = known_asset.is_none() && known_managed.is_none();

    Some(json!({
        "ip_address": ip,
        "mac_address": mac,
        "hostname": hostname.unwrap_or_else(|| format!("host-{}", ip.replace('.', "-"))),
        "vendor": vendor,
        "device_type": device_type,
        "latency_ms": ((min_latency.unwrap_or(1.0)) * 100.0).round() / 100.0,
        "open_ports": open_ports,
        "is_rogue": is_rogue,
        "status": "ONLINE",
    }))
}

// ─── Subnet scan jobs ─────────────────────────────────────────────────────────

/// Parse "a.b.c.d/n" or bare IP into list of host IPs (max 1024).
pub fn parse_subnet(cidr: &str) -> Vec<String> {
    let (base, prefix) = match cidr.split_once('/') {
        Some((b, p)) => (b.to_string(), p.parse::<u8>().unwrap_or(24)),
        None => (format!("{cidr}/32"), 32),
    };
    let Ok(ip) = base.parse::<Ipv4Addr>() else {
        return vec![];
    };
    let ip_u = u32::from(ip);
    let mask: u32 = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    let network = ip_u & mask;
    let broadcast = network | !mask;
    let mut ips = Vec::new();
    // hosts: network+1 .. broadcast-1; /31,/32 use network itself
    let start = if prefix >= 31 { network } else { network + 1 };
    let end = if prefix >= 31 { broadcast } else { broadcast.saturating_sub(1) };
    let mut cur = start;
    while cur <= end && ips.len() < 1024 {
        ips.push(IpAddr::V4(std::net::Ipv4Addr::from(cur)).to_string());
        if cur == u32::MAX {
            break;
        }
        cur += 1;
    }
    if ips.is_empty() && prefix < 31 {
        ips.push(IpAddr::V4(std::net::Ipv4Addr::from(network)).to_string());
    }
    ips
}

fn now_iso() -> String {
    crate::db::now_dt()
}

/// Start an async subnet sweep; returns job_id.
pub async fn start_subnet_scan(pool: SqlitePool, jobs: ScanJobs, subnet: &str) -> String {
    let job_id = format!("scan_{:010x}", rand::random::<u32>());
    let ips = parse_subnet(subnet);
    let job = json!({
        "job_id": job_id,
        "subnet": subnet,
        "progress_percent": 0,
        "total_ips": ips.len(),
        "scanned_count": 0,
        "discovered_count": 0,
        "discovered_devices": [],
        "is_complete": false,
        "error": Value::Null,
    });
    jobs.lock().await.insert(job_id.clone(), job);

    let jobs2 = jobs.clone();
    let subnet_s = subnet.to_string();
    let jid = job_id.clone();
    tokio::spawn(async move {
        run_sweep(pool, jobs2, jid, subnet_s, ips).await;
    });
    job_id
}

async fn run_sweep(pool: SqlitePool, jobs: ScanJobs, job_id: String, subnet: String, ips: Vec<String>) {
    let total = ips.len().max(1);
    let mut handles = Vec::new();
    for ip in ips {
        let pool = pool.clone();
        handles.push(tokio::spawn(async move { probe_host(&pool, &ip, 150).await }));
    }

    let mut discovered: Vec<Value> = Vec::new();
    let mut scanned = 0usize;
    for h in handles {
        scanned += 1;
        if let Ok(Some(res)) = h.await {
            // Upsert staged device
            let mac = res.get("mac_address").and_then(Value::as_str).unwrap_or("");
            let ip = res.get("ip_address").and_then(Value::as_str).unwrap_or("");
            let hostname = res.get("hostname").and_then(Value::as_str).unwrap_or("");
            let vendor = res.get("vendor").and_then(Value::as_str).unwrap_or("Generic Vendor");
            let dtype = res.get("device_type").and_then(Value::as_str).unwrap_or("GENERIC");
            let latency = res.get("latency_ms").and_then(Value::as_f64).unwrap_or(0.0);
            let open_ports = res.get("open_ports").cloned().unwrap_or(json!([]));
            let is_rogue = res.get("is_rogue").and_then(Value::as_bool).unwrap_or(false);
            let now = now_iso();
            let _ = sqlx::query(
                "INSERT INTO core_networkdevice (ip_address, mac_address, hostname, vendor, device_type,
                    status, last_seen, is_staged, mapped_asset_id, latency_ms, last_ping_at,
                    consecutive_failures, open_ports, snmp_sys_descr, os_fingerprint,
                    monitoring_enabled, is_rogue, quarantined, vlan_id, is_active, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, 'ONLINE', ?, 1, NULL, ?, ?, 0, ?, '', '', 1, ?, 0, 1, ?, ?)
                 ON CONFLICT(mac_address) DO UPDATE SET
                    ip_address=excluded.ip_address, hostname=excluded.hostname,
                    vendor=excluded.vendor, device_type=excluded.device_type,
                    latency_ms=excluded.latency_ms, open_ports=excluded.open_ports,
                    is_rogue=excluded.is_rogue, status='ONLINE', last_ping_at=excluded.last_ping_at,
                    last_seen=excluded.last_seen, updated_at=excluded.updated_at",
            )
            .bind(ip)
            .bind(mac)
            .bind(hostname)
            .bind(vendor)
            .bind(dtype)
            .bind(&now)
            .bind(latency)
            .bind(&now)
            .bind(open_ports.to_string())
            .bind(is_rogue)
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await;
            discovered.push(res);
        }
        // Update progress periodically
        if scanned % 8 == 0 || scanned == total {
            let mut jobs = jobs.lock().await;
            if let Some(job) = jobs.get_mut(&job_id) {
                job["scanned_count"] = json!(scanned);
                job["discovered_count"] = json!(discovered.len());
                job["discovered_devices"] = Value::Array(discovered.clone());
                job["progress_percent"] = json!((scanned * 100 / total) as i64);
            }
        }
    }

    let mut jobs = jobs.lock().await;
    if let Some(job) = jobs.get_mut(&job_id) {
        job["is_complete"] = json!(true);
        job["progress_percent"] = json!(100);
    }
    let _ = subnet;
}

pub async fn get_scan_status(jobs: &ScanJobs, job_id: Option<&str>) -> Value {
    let jobs = jobs.lock().await;
    if let Some(id) = job_id {
        return jobs.get(id).cloned().unwrap_or_else(|| {
            json!({"is_complete": true, "progress_percent": 100, "scanned_count": 0,
                   "discovered_count": 0, "error": "Job not found"})
        });
    }
    // latest job
    jobs.values()
        .max_by_key(|j| j.get("job_id").and_then(Value::as_str).unwrap_or(""))
        .cloned()
        .unwrap_or_else(|| {
            json!({"is_complete": true, "progress_percent": 100, "scanned_count": 0, "discovered_count": 0})
        })
}

// ─── Managed device polling ───────────────────────────────────────────────────

/// poll_all_managed_devices — probe every monitored non-staged device.
pub async fn poll_all_managed_devices(pool: &SqlitePool) -> Value {
    let devices = sqlx::query(
        "SELECT id, ip_address, hostname, device_type, mapped_asset_id, consecutive_failures
         FROM core_networkdevice WHERE is_staged = 0 AND monitoring_enabled = 1 AND is_active = 1",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let polled = devices.len();
    let (mut online, mut degraded, mut offline, mut tickets_created) = (0usize, 0usize, 0usize, 0usize);
    let now = now_iso();

    for d in devices {
        let id: i64 = d.try_get("id").unwrap_or(0);
        let ip: String = d.try_get("ip_address").unwrap_or_default();
        let hostname: Option<String> = d.try_get("hostname").unwrap_or(None);
        let dtype: String = d.try_get("device_type").unwrap_or_default();
        let mapped_asset: Option<i64> = d.try_get("mapped_asset_id").unwrap_or(None);
        let failures: i64 = d.try_get("consecutive_failures").unwrap_or(0);

        let res = probe_host(pool, &ip, 800).await;
        if let Some(r) = res {
            let latency = r.get("latency_ms").and_then(Value::as_f64).unwrap_or(0.0);
            let open_ports = r.get("open_ports").cloned().unwrap_or(json!([])).to_string();
            let _ = sqlx::query(
                "UPDATE core_networkdevice SET latency_ms = ?, consecutive_failures = 0,
                    status = 'ONLINE', open_ports = ?, last_ping_at = ?, last_seen = ?, updated_at = ?
                 WHERE id = ?",
            )
            .bind(latency)
            .bind(&open_ports)
            .bind(&now)
            .bind(&now)
            .bind(&now)
            .bind(id)
            .execute(pool)
            .await;
            online += 1;
        } else {
            let new_failures = failures + 1;
            let status = if new_failures == 1 { "DEGRADED" } else { "OFFLINE" };
            if new_failures == 1 {
                degraded += 1;
            } else {
                offline += 1;
            }
            let _ = sqlx::query(
                "UPDATE core_networkdevice SET consecutive_failures = ?, status = ?,
                    last_ping_at = ?, last_seen = ?, updated_at = ? WHERE id = ?",
            )
            .bind(new_failures)
            .bind(status)
            .bind(&now)
            .bind(&now)
            .bind(&now)
            .bind(id)
            .execute(pool)
            .await;

            // Auto outage ticket at 3 consecutive failures on critical types
            if new_failures == 3 && ["SWITCH", "ROUTER", "SERVER", "GENERIC"].contains(&dtype.as_str()) {
                let title = format!(
                    "[OUTAGE] Critical Device {} is Unreachable",
                    hostname.clone().unwrap_or_else(|| ip.clone())
                );
                let existing: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM core_ticket WHERE title = ? AND status IN ('NEW','OPEN','IN_PROGRESS') LIMIT 1",
                )
                .bind(&title)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);
                if existing.is_none() {
                    let desc = format!(
                        "Automated Network Health Alert:\nDevice: {}\nIP Address: {ip}\nDevice Type: {dtype}\nConsecutive Failed Polls: 3\nDetected at: {now}",
                        hostname.clone().unwrap_or_else(|| "Unnamed".into())
                    );
                    let res = sqlx::query(
                        "INSERT INTO core_ticket (title, description, status, priority, category,
                            asset_id, created_at, department, location, assigned_to_id, due_date,
                            is_active, requester_id, updated_at, is_anonymous, location_details,
                            reporter_email, reporter_name, reporter_phone, tracking_code)
                         VALUES (?, ?, 'NEW', 'CRITICAL', 'NETWORK', ?, ?, NULL, NULL, NULL, NULL,
                            1, NULL, ?, 0, NULL, NULL, NULL, NULL, NULL)",
                    )
                    .bind(&title)
                    .bind(&desc)
                    .bind(mapped_asset.map(|a| a.to_string()))
                    .bind(&now)
                    .bind(&now)
                    .execute(pool)
                    .await;
                    if res.is_ok() {
                        tickets_created += 1;
                    }
                }
            }
        }
    }

    json!({
        "polled_count": polled,
        "online_count": online,
        "degraded_count": degraded,
        "offline_count": offline,
        "tickets_created": tickets_created,
    })
}

/// probe_single_device — on-demand probe for one device; returns ProbeResultOutSchema.
pub async fn probe_single_device(pool: &SqlitePool, id: i64) -> Option<Value> {
    let d = sqlx::query(
        "SELECT id, ip_address, latency_ms, open_ports, consecutive_failures, status, last_ping_at
         FROM core_networkdevice WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()??;
    let ip: String = d.try_get("ip_address").unwrap_or_default();
    let res = probe_host(pool, &ip, 600).await;
    let now = now_iso();
    let (latency, open_ports, failures, status) = if let Some(r) = res {
        let latency = r.get("latency_ms").and_then(Value::as_f64).unwrap_or(0.0);
        let ports = r.get("open_ports").cloned().unwrap_or(json!([])).to_string();
        let _ = sqlx::query(
            "UPDATE core_networkdevice SET latency_ms = ?, consecutive_failures = 0,
                status = 'ONLINE', open_ports = ?, last_ping_at = ?, last_seen = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(latency)
        .bind(&ports)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await;
        (latency, r.get("open_ports").cloned().unwrap_or(json!([])), 0i64, "ONLINE")
    } else {
        let failures: i64 = d.try_get("consecutive_failures").unwrap_or(0) + 1;
        let status = if failures == 1 { "DEGRADED" } else { "OFFLINE" };
        let _ = sqlx::query(
            "UPDATE core_networkdevice SET consecutive_failures = ?, status = ?,
                last_ping_at = ?, last_seen = ?, updated_at = ? WHERE id = ?",
        )
        .bind(failures)
        .bind(status)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await;
        (
            d.try_get::<f64, _>("latency_ms").unwrap_or(0.0),
            serde_json::from_str::<Value>(&d.try_get::<String, _>("open_ports").unwrap_or_else(|_| "[]".into())).unwrap_or(json!([])),
            failures,
            status,
        )
    };
    let last_ping: Option<String> = sqlx::query_scalar("SELECT last_ping_at FROM core_networkdevice WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap_or(None);
    Some(json!({
        "id": id,
        "ip_address": ip,
        "status": status,
        "latency_ms": latency,
        "open_ports": open_ports,
        "consecutive_failures": failures,
        "last_ping_at": last_ping,
        "is_online": status == "ONLINE",
    }))
}
