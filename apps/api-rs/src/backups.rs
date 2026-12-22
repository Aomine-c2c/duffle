//! Port of core/backup_service.py — timestamped SQLite snapshots with
//! SHA-256 manifest, integrity checks, restore with safety snapshot,
//! and safe-migration wrapper.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};

fn db_path() -> PathBuf {
    std::env::var("DUFFLE_DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../api/db.sqlite3")
        })
}

fn backups_dir() -> PathBuf {
    std::env::var("DUFFLE_BACKUPS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../api/backups"))
}

fn manifest_path() -> PathBuf {
    backups_dir().join("manifest.json")
}

/// Public accessor for the active DB path (system.rs db_status).
pub fn db_path_pub() -> PathBuf {
    db_path()
}

/// Resolve a backup filename inside the backups dir (basename only).
pub fn backup_file_path(filename: &str) -> PathBuf {
    let safe = Path::new(filename)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    backups_dir().join(safe)
}

fn ensure_backup_dir() {
    let _ = std::fs::create_dir_all(backups_dir());
}

fn sha256_file(path: &Path) -> String {
    let mut hasher = Sha256::new();
    if let Ok(mut f) = std::fs::File::open(path) {
        use std::io::Read;
        let mut buf = [0u8; 65536];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(_) => break,
            }
        }
    }
    format!("{:x}", hasher.finalize())
}

fn load_manifest() -> Vec<Value> {
    ensure_backup_dir();
    std::fs::read_to_string(manifest_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
        .unwrap_or_default()
}

fn save_manifest(entries: &[Value]) {
    ensure_backup_dir();
    let _ = std::fs::write(
        manifest_path(),
        serde_json::to_string_pretty(entries).unwrap_or_default(),
    );
}

fn size_formatted(size_bytes: u64) -> String {
    if size_bytes >= 1024 * 1024 {
        format!("{:.2} MB", size_bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} KB", size_bytes as f64 / 1024.0)
    }
}

/// create_backup — atomic timestamped snapshot + manifest entry + retention prune.
pub fn create_backup(trigger_reason: &str, max_retention: usize) -> Result<Value, String> {
    ensure_backup_dir();
    let db = db_path();

    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%6f").to_string();
    let filename = format!("db_snapshot_{ts}.bak");
    let backup_path = backups_dir().join(&filename);

    let src_ok = std::fs::metadata(&db).map(|m| m.len() > 0).unwrap_or(false);
    if src_ok {
        if std::fs::copy(&db, &backup_path).is_err() {
            let _ = std::fs::write(&backup_path, "-- Database snapshot fallback");
        }
    } else {
        let _ = std::fs::write(&backup_path, "-- Database snapshot");
    }

    let size_bytes = std::fs::metadata(&backup_path).map(|m| m.len()).unwrap_or(0);
    let checksum = sha256_file(&backup_path);

    let entry = json!({
        "filename": filename,
        "path": backup_path.to_string_lossy(),
        "timestamp": chrono::Local::now().to_rfc3339(),
        "size_bytes": size_bytes,
        "size_formatted": size_formatted(size_bytes),
        "checksum_sha256": checksum,
        "trigger_reason": trigger_reason,
    });

    let mut manifest = load_manifest();
    manifest.insert(0, entry.clone());

    if manifest.len() > max_retention {
        let to_delete = manifest.split_off(max_retention);
        for old in &to_delete {
            if let Some(p) = old.get("path").and_then(Value::as_str) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    save_manifest(&manifest);
    Ok(entry)
}

/// list_backups — manifest entries verified against the filesystem.
pub fn list_backups() -> Vec<Value> {
    let mut out = Vec::new();
    for mut entry in load_manifest() {
        let file = entry
            .get("path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| backups_dir().join(entry["filename"].as_str().unwrap_or("")));
        if file.exists() {
            if let Ok(m) = std::fs::metadata(&file) {
                let size = m.len();
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("exists".into(), json!(true));
                    obj.insert("size_bytes".into(), json!(size));
                    obj.insert("size_formatted".into(), json!(size_formatted(size)));
                }
                out.push(entry);
            }
        }
    }
    out
}

/// PRAGMA integrity_check + foreign_key_check + table counts.
pub async fn check_database_integrity(pool: &SqlitePool) -> Value {
    let mut errors: Vec<String> = Vec::new();
    let mut table_counts = serde_json::Map::new();

    // integrity_check
    match sqlx::query("PRAGMA integrity_check").fetch_all(pool).await {
        Ok(rows) => {
            for r in rows {
                let v: String = r.try_get(0).unwrap_or_default();
                if v != "ok" {
                    errors.push(format!("SQLite integrity check: {v}"));
                }
            }
        }
        Err(e) => errors.push(format!("Failed to inspect database: {e}")),
    }

    // foreign_key_check
    if let Ok(rows) = sqlx::query("PRAGMA foreign_key_check").fetch_all(pool).await {
        for r in rows {
            let t: String = r.try_get(0).unwrap_or_default();
            let rowid: i64 = r.try_get(1).unwrap_or(0);
            errors.push(format!("Foreign key violation on table '{t}' rowid {rowid}"));
        }
    }

    // table counts
    if let Ok(rows) = sqlx::query(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(pool)
    .await
    {
        use sqlx::Row;
        for r in rows {
            let t: String = r.try_get(0).unwrap_or_default();
            if t.is_empty() || t.contains('"') {
                continue;
            }
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM \"{t}\""))
                .fetch_one(pool)
                .await
                .unwrap_or(0);
            table_counts.insert(t, json!(count));
        }
    }

    json!({
        "is_healthy": errors.is_empty(),
        "errors": errors,
        "table_counts": Value::Object(table_counts.clone()),
        "total_tables": table_counts.len(),
    })
}

/// restore_backup — verify checksum, safety snapshot, copy file, re-check integrity.
pub async fn restore_backup(pool: &SqlitePool, filename: &str) -> Result<Value, String> {
    ensure_backup_dir();
    let safe = Path::new(filename).file_name().unwrap_or_default().to_string_lossy().to_string();
    let backup_path = backups_dir().join(&safe);
    if !backup_path.exists() {
        return Err(format!("Backup file '{safe}' not found."));
    }

    let manifest = load_manifest();
    let entry = manifest.iter().find(|e| e["filename"] == json!(safe));
    let actual = sha256_file(&backup_path);
    if let Some(expected) = entry.and_then(|e| e.get("checksum_sha256")).and_then(Value::as_str) {
        if expected != actual {
            return Err(format!("Checksum mismatch for backup '{safe}'. File may be corrupt."));
        }
    }

    // Safety snapshot of current DB
    let safety = create_backup("pre_restore_safety", 30)?;

    // Flush WAL if present so the copy is consistent
    let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(pool).await;

    let target = db_path();
    if std::fs::copy(&backup_path, &target).is_err() {
        return Err("Failed to copy backup over database file.".into());
    }

    let integrity = check_database_integrity(pool).await;
    if integrity["is_healthy"] != json!(true) {
        if let Some(sp) = safety.get("path").and_then(Value::as_str) {
            let _ = std::fs::copy(sp, &target);
        }
        return Err(format!(
            "Restored database failed integrity check: {}. Reverted.",
            integrity["errors"]
        ));
    }

    Ok(json!({
        "success": true,
        "restored_from": safe,
        "safety_backup": safety["filename"],
        "integrity": integrity,
    }))
}

/// run_safe_migration — pre-migration snapshot + integrity verification.
/// Django migrations are applied by the Django process; the Rust service
/// snapshots, verifies integrity, and reports. If `DUFFLE_API_DIR` points at a
/// Django project with manage.py we attempt `migrate` first.
pub async fn run_safe_migration(pool: &SqlitePool) -> Value {
    let snapshot = match create_backup("pre_migration", 30) {
        Ok(s) => s,
        Err(e) => {
            return json!({
                "success": false,
                "error": e,
                "message": "Migration failed. Database automatically reverted to pre-migration snapshot.",
            })
        }
    };

    // Attempt Django migrate when a manage.py is reachable.
    let api_dir = std::env::var("DUFFLE_API_DIR").unwrap_or_else(|_| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../api").to_string_lossy().into_owned()
    });
    let manage = Path::new(&api_dir).join("manage.py");
    if manage.exists() {
        let py = std::env::var("DUFFLE_PYTHON").unwrap_or_else(|_| "python3".into());
        let out = tokio::process::Command::new(&py)
            .arg("manage.py")
            .arg("migrate")
            .arg("--noinput")
            .current_dir(&api_dir)
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let _ = std::fs::copy(
                    snapshot["path"].as_str().unwrap_or(""),
                    db_path(),
                );
                return json!({
                    "success": false,
                    "error": String::from_utf8_lossy(&o.stderr).to_string(),
                    "rolled_back_to": snapshot["filename"],
                    "message": "Migration failed. Database automatically reverted to pre-migration snapshot.",
                });
            }
            Err(e) => {
                tracing::warn!("migrate spawn failed: {e}");
            }
        }
    }

    let integrity = check_database_integrity(pool).await;
    if integrity["is_healthy"] != json!(true) {
        let _ = std::fs::copy(snapshot["path"].as_str().unwrap_or(""), db_path());
        return json!({
            "success": false,
            "error": format!("Database integrity failed post-migration: {}", integrity["errors"]),
            "rolled_back_to": snapshot["filename"],
            "message": "Migration failed. Database automatically reverted to pre-migration snapshot.",
        });
    }

    json!({
        "success": true,
        "message": "Migration applied safely with pre-migration snapshot preserved.",
        "snapshot": snapshot["filename"],
        "integrity": integrity,
    })
}
