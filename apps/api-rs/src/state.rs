use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Mutex;

/// Live user session (mirrors core/session_manager.py UserSession).
#[derive(Clone)]
pub struct Session {
    pub session_id: String,
    pub user_id: i64,
    pub username: String,
    pub ip_address: String,
    pub user_agent: String,
    pub device_info: String,
    pub created_at: String,
    pub last_active: String,
    pub is_revoked: bool,
}

impl Session {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "session_id": self.session_id,
            "user_id": self.user_id,
            "username": self.username,
            "ip_address": self.ip_address,
            "user_agent": self.user_agent,
            "device_info": self.device_info,
            "created_at": self.created_at,
            "last_active": self.last_active,
            "is_revoked": self.is_revoked,
        })
    }
}

/// Async operation job (mirrors core/operations_engine.py OperationJob).
#[derive(Clone)]
pub struct OperationJob {
    pub job_id: String,
    pub op_type: String,
    pub status: String,
    pub progress_percent: i64,
    pub total_items: i64,
    pub processed_items: i64,
    pub message: String,
    pub details: serde_json::Value,
    pub error: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
}

impl OperationJob {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "job_id": self.job_id,
            "op_type": self.op_type,
            "status": self.status,
            "progress_percent": self.progress_percent,
            "total_items": self.total_items,
            "processed_items": self.processed_items,
            "message": self.message,
            "details": self.details,
            "error": self.error,
            "created_at": self.created_at,
            "completed_at": self.completed_at,
        })
    }
}

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    /// session_id -> session (mirrors core/session_manager.py SESSIONS)
    pub sessions: std::sync::Arc<Mutex<HashMap<String, Session>>>,
    /// job_id -> operation job (mirrors core/operations_engine.py OPERATION_JOBS)
    pub op_jobs: std::sync::Arc<Mutex<HashMap<String, OperationJob>>>,
    /// job_id -> scan job JSON (mirrors network_scanner ACTIVE_SCANS)
    pub scan_jobs: crate::scanner::ScanJobs,
}
