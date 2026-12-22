//! Port of routers/maintenance.py — preventive-maintenance task registry
//! seeded from core/maintenance_seed.py (47 tasks, codes D-01..E-05).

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

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/maintenance/", axum::routing::get(list_tasks).post(create_task))
        .route("/maintenance/{id}", axum::routing::patch(update_task).delete(delete_task))
        .route("/maintenance/{id}/complete", axum::routing::post(complete_task))
}

// (code, frequency, system_asset, activity, procedure, owner, timing, priority, evidence)
const SEED: &[(&str, &str, &str, &str, &str, &str, &str, &str, &str)] = &[
    ("D-01","Daily","Server room / data centre","Check server-room environmental conditions","Check temperature, humidity, cooling, airflow, water leaks, dust and physical access. Escalate abnormal readings or alarms.","IT Infrastructure","Start of each shift","High","Environmental log / alarm record"),
    ("D-02","Daily","Servers and virtualisation","Review server health and critical alerts","Review hardware, hypervisor, storage, CPU, memory, disk-space and service alerts; investigate critical warnings.","Systems Administrator","Start of each shift","Critical","Monitoring dashboard / ticket"),
    ("D-03","Daily","Backups","Verify previous backup jobs","Confirm scheduled backups completed; review failures, missed jobs, unusual durations and capacity warnings. Do not assume a successful job proves recoverability.","Backup Administrator","Morning","Critical","Backup job report"),
    ("D-04","Daily","Network / internet / LAN","Check core network availability","Review core switch, router, firewall, WAN and internet status; check packet loss, latency and interface errors; escalate site-wide outages.","Network Administrator","Start of each shift","High","Network monitoring log"),
    ("D-05","Daily","CCTV / cameras / NVR","Check critical camera coverage and recording","Confirm key operational, gate, perimeter and plant-area cameras are online, correctly positioned and recording on the NVR/VMS. Follow site security access rules.","CCTV / IT Support","Start of each shift","High","CCTV health checklist"),
    ("D-06","Daily","Microsoft 365 / user accounts","Review account and security alerts","Review sign-in risk, MFA, suspicious activity, service health and administrative alerts; escalate suspected compromise immediately.","M365 Administrator","Morning","Critical","Security alert / incident ticket"),
    ("D-07","Daily","Workstations / user support","Review service desk queue and critical endpoints","Prioritise production-impacting incidents; check recurring endpoint alerts, failed updates and devices reported offline.","IT Support","Start of each shift","High","Service desk queue"),
    ("D-08","Daily","UPS / power protection","Check UPS status and alarms","Review UPS load, battery status, bypass/fault alarms and power events; do not conduct live battery or electrical work unless authorised.","IT Infrastructure / Facilities","Start of each shift","High","UPS status log"),
    ("D-09","Daily","IT operations","Record and hand over outstanding issues","Update incident records, maintenance actions, outages, vendor cases and shift handover notes.","IT Team Lead","End of each shift","Medium","Daily handover log"),
    ("W-01","Weekly","Servers / operating systems","Review capacity and performance trends","Review CPU, RAM, disk, storage pool, event logs, service uptime and growth trends; plan remediation before thresholds are reached.","Systems Administrator","Monday / start of week","High","Weekly server health report"),
    ("W-02","Weekly","Backup infrastructure","Review backup capacity and sample restore","Check repository capacity, retention, replication and off-site copy status; perform a controlled sample file restore to an approved test location.","Backup Administrator","Weekly","Critical","Restore-test record"),
    ("W-03","Weekly","Workstations / laptops","Inspect endpoint protection and update compliance","Check EDR/antivirus health, definition status, encryption status where applicable, update failures and devices not checking in.","Endpoint Administrator","Weekly","High","Endpoint compliance report"),
    ("W-04","Weekly","Network switches / routers / firewall","Review network device health and configuration changes","Check interface errors, port utilisation, device temperature, CPU/memory, logs, firewall alerts and unauthorised configuration changes.","Network Administrator","Weekly","High","Network health report / config audit"),
    ("W-05","Weekly","Fibre and Ethernet cabling","Inspect accessible cable routes and patching","Look for damaged jackets, crushed cables, loose patch leads, poor labelling, blocked cabinets and unsafe routing. Do not bend, pull or disconnect live fibre without authorisation.","Network Technician","Weekly","Medium","Cable inspection checklist"),
    ("W-06","Weekly","CCTV / NVR / VMS","Review recording retention and storage","Check recording continuity, NVR disk health, storage capacity, time synchronisation and retention against site security requirements.","CCTV / IT Support","Weekly","High","CCTV storage report"),
    ("W-07","Weekly","Microsoft 365","Review mailbox, OneDrive and SharePoint service issues","Review service health, quota warnings, mail-flow issues, sync errors, shared mailbox access and reported collaboration problems.","M365 Administrator","Weekly","Medium","M365 service review"),
    ("W-08","Weekly","Printers / scanners / peripherals","Inspect shared printing services","Check print queues, toner/consumables, paper jams, scan-to-email and network connectivity; remove stale jobs and log recurring faults.","IT Support","Weekly","Low","Printer checklist"),
    ("W-09","Weekly","IT security","Review security and administrative logs","Review privileged activity, failed logins, endpoint detections, firewall events and alerts; confirm incidents have owners and actions.","Security / Systems Administrator","Weekly","Critical","Security review log"),
    ("W-10","Weekly","IT stores / spares","Check critical spare equipment","Check availability and condition of spare disks, SFPs, patch leads, power supplies, keyboards, mice and approved replacement devices.","IT Team Lead / Stores","Weekly","Medium","IT spares register"),
    ("M-01","Monthly","Servers / firmware","Review patching and firmware status","Assess OS and application patches, hypervisor updates, firmware advisories and vendor notices; test and schedule approved changes in a maintenance window.","Systems Administrator","Monthly maintenance window","Critical","Patch and change record"),
    ("M-02","Monthly","Microsoft 365 / Entra ID","Review users, groups, licences and privileged roles","Identify leavers, inactive accounts, excess licences, guest accounts and privileged-role assignments; obtain approval before disabling or changing access.","M365 Administrator / HR liaison","Monthly","High","Access review sign-off"),
    ("M-03","Monthly","Workstations / laptops","Apply approved OS and software updates","Deploy tested updates in phases; confirm restart, application compatibility, encryption and endpoint protection after installation.","Endpoint Administrator","Monthly maintenance window","High","Patch compliance report"),
    ("M-04","Monthly","Network equipment","Back up and review network configurations","Export configurations for switches, routers, firewalls and wireless controllers; verify backup readability and restrict access to configuration files.","Network Administrator","Monthly","Critical","Configuration backup log"),
    ("M-05","Monthly","Fibre / Ethernet infrastructure","Test selected network links and document port maps","Use approved testers and optical tools to investigate suspect links; verify labels, patch-panel records, fibre link levels where supported and switch-port mapping.","Network Technician","Monthly sample / risk-based","High","Cable test results / updated topology"),
    ("M-06","Monthly","CCTV / access to video","Review camera time, image quality and permissions","Check focus, field of view, night/IR performance, time synchronisation, user permissions and audit logs for video access/export.","CCTV / IT Support + Security","Monthly","High","Camera inspection / access review"),
    ("M-07","Monthly","UPS / generators interface","Review power protection maintenance indicators","Review self-test results, battery age, runtime estimates, load and alarms; coordinate any load test or electrical work with Facilities and approved vendors.","IT Infrastructure + Facilities","Monthly","High","UPS inspection report"),
    ("M-08","Monthly","Software and licences","Reconcile installed software and licence usage","Compare approved software inventory with installations and subscriptions; identify unauthorised, unsupported or unused software and renewals due.","IT Asset / Licence Administrator","Monthly","High","Software and licence register"),
    ("M-09","Monthly","Security controls","Review firewall rules, VPN and remote access","Review business justification, owners, expiry dates, MFA enforcement and least-privilege access; remove only after owner approval and change control.","Network / Security Administrator","Monthly","Critical","Firewall and remote access review"),
    ("M-10","Monthly","IT asset management","Reconcile hardware inventory","Verify asset tags, assigned user, location, warranty, condition, hostname and lifecycle status for a rotating sample or all critical assets.","IT Asset Administrator","Monthly","Medium","Updated asset register"),
    ("M-11","Monthly","Server room","Clean approved external surfaces and inspect racks","Remove dust from accessible external surfaces using approved methods; check rack security, blanking panels, airflow and cable management. Do not open equipment or use liquids on powered devices.","IT Support / Facilities","Monthly","Medium","Server-room checklist"),
    ("Q-01","Quarterly","Disaster recovery","Conduct disaster recovery tabletop or recovery test","Test agreed recovery scenarios, contacts, dependencies, RTO/RPO assumptions and restoration steps; document gaps and corrective actions.","IT Manager / Systems Team","Quarterly","Critical","DR test report"),
    ("Q-02","Quarterly","Backup systems","Perform documented restore test for critical systems","Restore selected server, database or application backups to an isolated approved environment; validate data integrity and application owner sign-off.","Backup / Application Administrator","Quarterly","Critical","Restore validation report"),
    ("Q-03","Quarterly","Microsoft 365 / identity","Conduct formal access recertification","Ask system and department owners to confirm access for staff, contractors, guests, shared mailboxes and privileged roles; record approvals and removals.","M365 Administrator + Department Heads","Quarterly","High","Signed access review"),
    ("Q-04","Quarterly","CCTV / NVR","Test critical camera and recording recovery","Test playback and retrieval for sampled dates/cameras, confirm export process, retention settings, time accuracy and recovery of a failed camera or recorder where feasible.","CCTV / IT Support + Security","Quarterly","High","CCTV functional test"),
    ("Q-05","Quarterly","Network / fibre","Review network topology and critical link resilience","Validate diagrams, uplinks, fibre paths, switch stack/redundancy, spare optics and single points of failure; coordinate testing to avoid disrupting plant operations.","Network Administrator","Quarterly","High","Updated network diagram / risk log"),
    ("Q-06","Quarterly","Cybersecurity","Review vulnerability and remediation status","Run approved vulnerability scans on in-scope IT assets; prioritise exploitable and critical findings, assign owners and track remediation or documented exceptions.","Security / Systems Administrator","Quarterly","Critical","Vulnerability report"),
    ("Q-07","Quarterly","IT governance","Review IT procedures and contact lists","Review escalation matrix, vendor contacts, system owners, maintenance windows, backup procedures and emergency communication details.","IT Manager","Quarterly","Medium","Approved procedure revisions"),
    ("SA-01","Semi-annual","UPS / batteries","Arrange approved UPS battery and runtime assessment","Have competent personnel/vendor assess battery condition, runtime, alarms and replacement needs; coordinate with Facilities and avoid unapproved live electrical work.","Facilities / UPS Vendor + IT","Every 6 months","High","Vendor service report"),
    ("SA-02","Semi-annual","Fibre backbone","Inspect critical fibre routes and termination points","Coordinate route inspection with site operations; inspect accessible enclosures, trays, patch panels, labels and environmental protection; test suspect strands with approved equipment.","Network Team / Approved Fibre Contractor","Every 6 months","High","Fibre inspection and test report"),
    ("SA-03","Semi-annual","Server room / cooling","Service precision cooling and room safeguards","Coordinate HVAC service, condensate/drain checks, alarms, airflow and environmental sensor calibration with Facilities or approved contractor.","Facilities / HVAC Vendor","Every 6 months","High","HVAC service report"),
    ("SA-04","Semi-annual","IT security","Review privileged accounts and emergency access","Revalidate break-glass accounts, password vault access, admin workstations, MFA methods and emergency access logging; test only under approved procedure.","IT Manager / Security Administrator","Every 6 months","Critical","Privileged access review"),
    ("A-01","Annual","IT infrastructure","Review lifecycle, capacity and refresh plan","Assess server, storage, network, CCTV, UPS and workstation age, warranty, vendor support, capacity, risk and replacement budget.","IT Manager / Asset Team","Annually / budget cycle","High","Annual lifecycle plan"),
    ("A-02","Annual","Cybersecurity / continuity","Review and approve IT disaster recovery plan","Update business impact assumptions, system priorities, recovery contacts, supplier dependencies, RTO/RPO and test schedule; obtain management approval.","IT Manager + Business Owners","Annually","Critical","Approved DR/BCP plan"),
    ("A-03","Annual","Software / licences","Complete annual software licence and support audit","Reconcile entitlements, deployments, renewals, support contracts, end-of-life products and vendor contacts; plan renewals before expiry.","IT Asset / Procurement","Annually","High","Licence audit / renewal calendar"),
    ("A-04","Annual","CCTV / security systems","Review CCTV coverage and retention requirements","With Security and relevant site owners, assess blind spots, camera condition, retention, access governance and legal/site policy requirements.","Security Manager + IT","Annually","High","Coverage review and action plan"),
    ("A-05","Annual","Network cabling","Certify critical copper/fibre links where required","Arrange competent contractor testing/certification for critical links or after major changes; retain test results and update as-built drawings.","Network Manager / Approved Contractor","Annually or after major works","High","Cable certification reports"),
    ("A-06","Annual","IT operations","Review vendor support and maintenance contracts","Check SLA performance, warranty coverage, support contacts, escalation paths, renewal dates and critical vendor dependencies.","IT Manager / Procurement","Annually","Medium","Vendor and SLA review"),
    ("E-01","Event-driven","All IT systems","Perform post-change validation","After approved changes, confirm service availability, monitoring, backup status, user access and rollback readiness; close change only after owner validation.","Change Owner","After every change","High","Change record / validation"),
    ("E-02","Event-driven","Servers / storage / network","Investigate and remediate hardware alerts","On disk, fan, PSU, memory, temperature or link failure alert, log incident, assess redundancy and arrange approved repair/replacement.","Relevant Infrastructure Owner","On alert","Critical","Incident and repair report"),
    ("E-03","Event-driven","Workstations / accounts","Offboarding and role-change access control","On HR-approved notification, disable or amend access, revoke sessions/tokens as appropriate, recover devices and transfer business data under policy.","M365 Administrator / IT Support + HR","On staff change","Critical","Offboarding checklist"),
    ("E-04","Event-driven","CCTV / network / cabling","Restore service after damage or outage","Coordinate with Security, Engineering and Operations; isolate hazards, protect evidence, repair/replace using approved contractors and verify end-to-end service.","IT / Security / Engineering","After incident","Critical","Incident report / test result"),
    ("E-05","Event-driven","Cybersecurity","Respond to suspected compromise","Follow incident response plan: preserve evidence, notify designated responders, contain only under authority, reset/revoke credentials as directed and document timeline.","Incident Response Lead","Immediately on suspicion","Critical","Security incident record"),
];

const FREQUENCY_DAYS: &[(&str, i64)] = &[
    ("Daily", 1),
    ("Weekly", 7),
    ("Monthly", 30),
    ("Quarterly", 90),
    ("Semi-annual", 182),
    ("Annual", 365),
];

async fn ensure_seeded(pool: &sqlx::SqlitePool) {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM core_maintenancetask")
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    if count > 0 {
        return;
    }
    let now = now_dt();
    for (code, freq, asset, activity, procedure, owner, timing, priority, evidence) in SEED {
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO core_maintenancetask
             (code, frequency, system_asset, activity, procedure, suggested_owner, assigned_owner,
              recommended_timing, priority, evidence_record, status, work_order, comments,
              is_active, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, '', ?, ?, ?, 'Not Started', '', '', 1, ?, ?)",
        )
        .bind(code)
        .bind(freq)
        .bind(asset)
        .bind(activity)
        .bind(procedure)
        .bind(owner)
        .bind(timing)
        .bind(priority)
        .bind(evidence)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await;
    }
}

fn task_json(r: &sqlx::sqlite::SqliteRow) -> Value {
    json!({
        "id": r.try_get::<i64, _>("id").unwrap_or(0),
        "code": r.try_get::<String, _>("code").unwrap_or_default(),
        "frequency": r.try_get::<String, _>("frequency").unwrap_or_default(),
        "system_asset": r.try_get::<String, _>("system_asset").unwrap_or_default(),
        "activity": r.try_get::<String, _>("activity").unwrap_or_default(),
        "procedure": r.try_get::<String, _>("procedure").unwrap_or_default(),
        "suggested_owner": r.try_get::<String, _>("suggested_owner").unwrap_or_default(),
        "assigned_owner": r.try_get::<String, _>("assigned_owner").unwrap_or_default(),
        "recommended_timing": r.try_get::<String, _>("recommended_timing").unwrap_or_default(),
        "priority": r.try_get::<String, _>("priority").unwrap_or_else(|_| "Medium".into()),
        "evidence_record": r.try_get::<String, _>("evidence_record").unwrap_or_default(),
        "status": r.try_get::<String, _>("status").unwrap_or_else(|_| "Not Started".into()),
        "last_completed": r.try_get::<Option<String>, _>("last_completed").unwrap_or(None),
        "next_due": r.try_get::<Option<String>, _>("next_due").unwrap_or(None),
        "work_order": r.try_get::<String, _>("work_order").unwrap_or_default(),
        "comments": r.try_get::<String, _>("comments").unwrap_or_default(),
    })
}

fn parse_date(val: &Value) -> Option<String> {
    val.as_str().map(|s| s[..10.min(s.len())].to_string())
}

async fn list_tasks(
    State(state): State<AppState>,
    _c: Claims,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    ensure_seeded(&state.pool).await;
    let freq = q.get("frequency").filter(|s| !s.is_empty());
    let status = q.get("status").filter(|s| !s.is_empty());
    let prio = q.get("priority").filter(|s| !s.is_empty());
    let mut sql = String::from("SELECT * FROM core_maintenancetask WHERE is_active = 1");
    let mut binds: Vec<String> = Vec::new();
    if let Some(f) = freq { sql.push_str(" AND frequency = ?"); binds.push(f.clone()); }
    if let Some(s) = status { sql.push_str(" AND status = ?"); binds.push(s.clone()); }
    if let Some(p) = prio { sql.push_str(" AND priority = ?"); binds.push(p.clone()); }
    sql.push_str(" ORDER BY id");
    let mut query = sqlx::query(&sql);
    for b in &binds {
        query = query.bind(b);
    }
    let rows = query.fetch_all(&state.pool).await.unwrap_or_default();
    let items: Vec<Value> = rows.iter().map(task_json).collect();
    axum::Json(Value::Array(items)).into_response()
}

async fn create_task(State(state): State<AppState>, _c: Claims, axum::Json(p): axum::Json<Value>) -> Response {
    let now = now_dt();
    let res = sqlx::query(
        "INSERT INTO core_maintenancetask
         (code, frequency, system_asset, activity, procedure, suggested_owner, assigned_owner,
          recommended_timing, priority, evidence_record, status, last_completed, next_due,
          work_order, comments, is_active, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(p.get("code").and_then(Value::as_str).unwrap_or("").trim().to_uppercase())
    .bind(p.get("frequency").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("system_asset").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("activity").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("procedure").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("suggested_owner").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("assigned_owner").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("recommended_timing").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("priority").and_then(Value::as_str).unwrap_or("Medium"))
    .bind(p.get("evidence_record").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("status").and_then(Value::as_str).unwrap_or("Not Started"))
    .bind(p.get("last_completed").and_then(parse_date))
    .bind(p.get("next_due").and_then(parse_date))
    .bind(p.get("work_order").and_then(Value::as_str).unwrap_or(""))
    .bind(p.get("comments").and_then(Value::as_str).unwrap_or(""))
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(r) => {
            let row = sqlx::query("SELECT * FROM core_maintenancetask WHERE id = ?")
                .bind(r.last_insert_rowid())
                .fetch_one(&state.pool)
                .await;
            match row {
                Ok(row) => axum::Json(task_json(&row)).into_response(),
                Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "insert failed"),
            }
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn update_task(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>, axum::Json(p): axum::Json<Value>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_maintenancetask WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let fields = [
        "frequency", "system_asset", "activity", "procedure", "suggested_owner",
        "assigned_owner", "recommended_timing", "priority", "evidence_record",
        "status", "work_order", "comments",
    ];
    let mut sets = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    for f in fields {
        if let Some(v) = p.get(f) {
            sets.push(format!("{f} = ?"));
            binds.push(v.as_str().unwrap_or_default().to_string());
        }
    }
    if let Some(v) = p.get("last_completed") {
        sets.push("last_completed = ?".into());
        binds.push(parse_date(v).unwrap_or_default());
    }
    if let Some(v) = p.get("next_due") {
        sets.push("next_due = ?".into());
        binds.push(parse_date(v).unwrap_or_default());
    }
    if sets.is_empty() {
        // no-op update, still return task
    } else {
        let sql = format!("UPDATE core_maintenancetask SET {}, updated_at = ? WHERE id = ?", sets.join(", "));
        let mut q = sqlx::query(&sql);
        for b in &binds {
            q = q.bind(b);
        }
        let _ = q.bind(now_dt()).bind(id).execute(&state.pool).await;
    }
    let row = sqlx::query("SELECT * FROM core_maintenancetask WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await;
    match row {
        Ok(row) => axum::Json(task_json(&row)).into_response(),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "update failed"),
    }
}

async fn complete_task(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let task = sqlx::query("SELECT frequency FROM core_maintenancetask WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    let Some(t) = task else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    let freq: String = t.try_get("frequency").unwrap_or_default();
    let today = chrono::Utc::now().date_naive();
    let next_due = FREQUENCY_DAYS
        .iter()
        .find(|(f, _)| *f == freq)
        .map(|(_, d)| (today + chrono::Duration::days(*d)).format("%Y-%m-%d").to_string());
    let _ = sqlx::query(
        "UPDATE core_maintenancetask SET status = 'Completed', last_completed = ?, next_due = ?, updated_at = ? WHERE id = ?",
    )
    .bind(today.format("%Y-%m-%d").to_string())
    .bind(next_due)
    .bind(now_dt())
    .bind(id)
    .execute(&state.pool)
    .await;
    let row = sqlx::query("SELECT * FROM core_maintenancetask WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await;
    match row {
        Ok(row) => axum::Json(task_json(&row)).into_response(),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "update failed"),
    }
}

async fn delete_task(State(state): State<AppState>, _c: Claims, Path(id): Path<i64>) -> Response {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM core_maintenancetask WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or(None);
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "Not found");
    }
    let _ = sqlx::query("UPDATE core_maintenancetask SET is_active = 0, updated_at = ? WHERE id = ?")
        .bind(now_dt())
        .bind(id)
        .execute(&state.pool)
        .await;
    axum::Json(json!({"deleted": true, "id": id})).into_response()
}
