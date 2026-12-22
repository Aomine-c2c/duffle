//! Port of routers/reports.py — aggregate report summary.

use axum::{extract::State, response::{IntoResponse, Response}};
use serde_json::json;

use crate::auth::Claims;
use crate::state::AppState;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new().route("/reports/summary", axum::routing::get(summary))
}

async fn count_where(pool: &sqlx::SqlitePool, table: &str, where_sql: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE {where_sql}");
    sqlx::query_scalar::<_, i64>(&sql).fetch_one(pool).await.unwrap_or(0)
}

async fn summary(State(state): State<AppState>, _c: Claims) -> Response {
    let pool = &state.pool;
    // Django `objects` manager filters is_active=True
    let assets_total = count_where(pool, "core_asset", "is_active = 1").await;
    let assets_active = count_where(pool, "core_asset", "is_active = 1 AND status = 'ACTIVE'").await;
    let tickets_total = count_where(pool, "core_ticket", "is_active = 1").await;
    let tickets_open = count_where(
        pool,
        "core_ticket",
        "is_active = 1 AND status IN ('NEW','OPEN','IN_PROGRESS')",
    )
    .await;
    let tickets_resolved = count_where(
        pool,
        "core_ticket",
        "is_active = 1 AND status IN ('RESOLVED','CLOSED')",
    )
    .await;
    let net_total = count_where(pool, "core_networkdevice", "is_active = 1").await;
    let net_active = count_where(pool, "core_networkdevice", "is_active = 1 AND status = 'ONLINE'").await;

    axum::Json(json!({
        "assets": {
            "total_count": assets_total,
            "total_spend": 0.0,
            "active_count": assets_active,
        },
        "tickets": {
            "total_count": tickets_total,
            "open_count": tickets_open,
            "resolved_count": tickets_resolved,
        },
        "network": {
            "total_count": net_total,
            "active_count": net_active,
        }
    }))
    .into_response()
}
