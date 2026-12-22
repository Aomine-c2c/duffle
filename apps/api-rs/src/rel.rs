//! Nested-object resolution matching Django ModelSchema output:
//! Asset.assigned_to/location, NetworkDevice.mapped_asset, Ticket FKs, etc.

use serde_json::{Map, Value};
use sqlx::{Row, SqlitePool};

use crate::db::{alias_fk_keys, row_to_json};

async fn one(pool: &SqlitePool, sql: &str, id: i64) -> Option<sqlx::sqlite::SqliteRow> {
    sqlx::query(sql).bind(id).fetch_optional(pool).await.ok().flatten()
}

fn finish(row: sqlx::sqlite::SqliteRow) -> Value {
    let mut v = row_to_json(&row);
    alias_fk_keys(&mut v);
    v
}

pub async fn employee_json(pool: &SqlitePool, id: i64) -> Option<Value> {
    one(
        pool,
        "SELECT * FROM core_employee WHERE id = ? AND is_active = 1",
        id,
    )
    .await
    .map(finish)
}

pub async fn location_json(pool: &SqlitePool, id: i64) -> Option<Value> {
    one(pool, "SELECT * FROM core_location WHERE id = ? AND is_active = 1", id)
        .await
        .map(finish)
}

/// Full Asset schema JSON (id..updated_at + nested assigned_to/location).
pub async fn asset_json(pool: &SqlitePool, id: i64) -> Option<Value> {
    let row = one(pool, "SELECT * FROM core_asset WHERE id = ? AND is_active = 1", id).await?;
    let mut v = finish(row);
    enrich_asset(pool, &mut v).await;
    Some(v)
}

pub async fn enrich_asset(pool: &SqlitePool, v: &mut Value) {
    let obj = match v.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    let assignee_id = obj
        .get("assigned_to_id")
        .and_then(Value::as_i64)
        .or_else(|| obj.get("assigned_to").and_then(Value::as_i64));
    let location_id = obj
        .get("location_id")
        .and_then(Value::as_i64)
        .or_else(|| obj.get("location").and_then(Value::as_i64));

    if let Some(id) = assignee_id {
        obj.insert(
            "assigned_to".into(),
            employee_json(pool, id).await.unwrap_or(Value::Null),
        );
    } else {
        obj.insert("assigned_to".into(), Value::Null);
    }
    if let Some(id) = location_id {
        obj.insert(
            "location".into(),
            location_json(pool, id).await.unwrap_or(Value::Null),
        );
    } else {
        obj.insert("location".into(), Value::Null);
    }
}

pub async fn enrich_network_device(pool: &SqlitePool, v: &mut Value) {
    let obj = match v.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    let asset_id = obj
        .get("mapped_asset_id")
        .and_then(Value::as_i64)
        .or_else(|| obj.get("mapped_asset").and_then(Value::as_i64));
    match asset_id {
        Some(id) => {
            let av = asset_json(pool, id).await.unwrap_or(Value::Null);
            obj.insert("mapped_asset".into(), av);
        }
        None => {
            obj.insert("mapped_asset".into(), Value::Null);
        }
    }
}

pub async fn enrich_ticket(pool: &SqlitePool, v: &mut Value) {
    let obj = match v.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    let tid = obj.get("id").and_then(Value::as_i64).unwrap_or(0);

    for key in ["assigned_to", "requester"] {
        let id = obj
            .get(&format!("{key}_id"))
            .and_then(Value::as_i64)
            .or_else(|| obj.get(key).and_then(Value::as_i64));
        match id {
            Some(i) => {
                let ev = employee_json(pool, i).await.unwrap_or(Value::Null);
                obj.insert(key.to_string(), ev);
            }
            None => {
                obj.insert(key.to_string(), Value::Null);
            }
        }
    }

    // repairIds resolver
    let repairs: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM core_repair WHERE ticket_id = ? AND is_active = 1 ORDER BY id",
    )
    .bind(tid)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    obj.insert(
        "repairIds".into(),
        Value::Array(repairs.into_iter().map(Value::from).collect()),
    );
}

pub async fn enrich_repair(pool: &SqlitePool, v: &mut Value) {
    let obj = match v.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    let asset_id = obj
        .get("asset_id")
        .and_then(Value::as_i64)
        .or_else(|| obj.get("asset").and_then(Value::as_i64));
    let name = if let Some(id) = asset_id {
        sqlx::query_scalar::<_, Option<String>>("SELECT name FROM core_asset WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten()
    } else {
        None
    };
    obj.insert("asset_name".into(), name.map(Value::String).unwrap_or(Value::Null));
}

/// Connection schema: target_device_name/status resolvers.
pub async fn enrich_connection(pool: &SqlitePool, v: &mut Value) {
    let obj = match v.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    let target_id = obj
        .get("target_device_id")
        .and_then(Value::as_i64)
        .or_else(|| obj.get("target_device").and_then(Value::as_i64));
    let (name, status) = match target_id {
        Some(id) => {
            let row = one(
                pool,
                "SELECT nd.hostname, nd.status, nd.mac_address, nd.mapped_asset_id, a.name AS asset_name
                 FROM core_networkdevice nd
                 LEFT JOIN core_asset a ON a.id = nd.mapped_asset_id
                 WHERE nd.id = ?",
                id,
            )
            .await;
            match row {
                Some(r) => {
                    let hostname: Option<String> = r.try_get("hostname").unwrap_or(None);
                    let st: Option<String> = r.try_get("status").unwrap_or(None);
                    let mac: Option<String> = r.try_get("mac_address").unwrap_or(None);
                    let aname: Option<String> = r.try_get("asset_name").unwrap_or(None);
                    (
                        hostname.or(aname).or(mac),
                        st,
                    )
                }
                None => (None, None),
            }
        }
        None => (None, None),
    };
    obj.insert(
        "target_device_name".into(),
        name.map(Value::String).unwrap_or(Value::Null),
    );
    obj.insert(
        "target_device_status".into(),
        status.map(Value::String).unwrap_or(Value::Null),
    );
}

/// Employee profile shape used by /employees/{id}/profile.
pub async fn employee_profile_json(pool: &SqlitePool, id: i64) -> Option<Value> {
    let row = one(
        pool,
        "SELECT e.*, l.name AS loc_name FROM core_employee e
         LEFT JOIN core_location l ON l.id = e.location_id WHERE e.id = ?",
        id,
    )
    .await?;
    let mut v = row_to_json(&row);
    // drop the join column from the object, expose as "location" name string
    if let Some(obj) = v.as_object_mut() {
        let loc_name = obj.remove("loc_name");
        obj.insert("location".into(), loc_name.unwrap_or(Value::Null));
    }
    let assets = sqlx::query(
        "SELECT id, name, category, status, asset_tag, serial_number FROM core_asset
         WHERE assigned_to_id = ? AND is_active = 1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let tickets = sqlx::query(
        "SELECT id, title, status, priority, created_at FROM core_ticket
         WHERE requester_id = ? AND is_active = 1 ORDER BY created_at DESC LIMIT 10",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "assets".into(),
            Value::Array(crate::db::rows_to_json(assets)),
        );
        obj.insert(
            "tickets".into(),
            Value::Array(crate::db::rows_to_json(tickets)),
        );
        obj.insert("createdAt".into(), obj.get("created_at").cloned().unwrap_or(Value::Null));
    }
    Some(v)
}

/// Collect a JSON object's scalar FK id fields into (key -> id) for batch use.
pub fn fk_id(v: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        if let Some(id) = v.get(*k).and_then(Value::as_i64) {
            return Some(id);
        }
    }
    None
}

/// Attach nested objects to a batch of asset rows (avoids N row_to_json round trips).
pub async fn enrich_assets(pool: &SqlitePool, items: &mut [Value]) {
    for v in items.iter_mut() {
        enrich_asset(pool, v).await;
    }
}

/// Generic: replace key with nested object fetched via `fetcher`.
#[allow(dead_code)]
pub async fn nest<F, Fut>(
    pool: &SqlitePool,
    v: &mut Value,
    key: &str,
    id_keys: &[&str],
    fetcher: F,
) where
    F: Fn(i64) -> Fut,
    Fut: std::future::Future<Output = Option<Value>>,
{
    let _ = pool;
    let id = fk_id(v, id_keys);
    if let Some(obj) = v.as_object_mut() {
        match id {
            Some(i) => {
                let val = fetcher(i).await.unwrap_or(Value::Null);
                obj.insert(key.to_string(), val);
            }
            None => {
                obj.insert(key.to_string(), Value::Null);
            }
        }
    }
    let _ = Map::new();
}
