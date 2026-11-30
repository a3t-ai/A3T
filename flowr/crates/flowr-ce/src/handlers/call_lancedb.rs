//! call:lancedb handler — A3T platform table operations
//!
//! Operations: query, insert, delete, create_table, update, list_tables.
//!
//! The tables live where the `_resource` (default `a3t/db_a3t_platform`) points:
//! the embedded LanceDB (`config.db_path`, CE and EE by default), or — FlowR EE,
//! `config.backend: "adb"` — ADB platform tables over Arrow Flight. Same operations,
//! same answers either way (`crate::platform_db`); the flows don't change.

use async_trait::async_trait;
use serde_json::{json, Value};
use tracing::{info, warn};

use swf_parser::{NamedTask, Task};
use swf_runtime::context::ExecutionContext;
use swf_runtime::error::{RuntimeError, Result};
use swf_runtime::traits::{TaskHandler, TaskResult};

use crate::platform_db::{open_platform_db, PlatformDb};

/// Where A3T's platform database lives when nothing says otherwise.
pub const DEFAULT_PLATFORM_DB_PATH: &str = "/data/flowr/a3t-platform.lance";

/// Where the embedded platform database is when `a3t/db_a3t_platform` doesn't
/// say: `A3T_DB_PATH` (the same setting sign-in reads), else the default path.
pub fn default_platform_db_path() -> &'static str {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| std::env::var("A3T_DB_PATH").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| DEFAULT_PLATFORM_DB_PATH.to_string()))
}
/// The resource that names it.
/// The resource of the A3T platform database (`a3t/db_a3t_platform`, a3t/NAMING.md).
/// `A3T_PLATFORM_DB_RESOURCE` names another one: used while a cluster moves its
/// platform database to a new resource name.
pub fn platform_db_resource() -> &'static str {
    static R: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    R.get_or_init(|| std::env::var("A3T_PLATFORM_DB_RESOURCE").ok().filter(|r| !r.is_empty()).unwrap_or_else(|| "a3t/db_a3t_platform".to_string()))
}

pub struct LanceDbHandler;

#[async_trait]
impl TaskHandler for LanceDbHandler {
    fn task_type(&self) -> &str {
        "call:lancedb"
    }

    async fn execute(
        &self,
        task: &NamedTask,
        _input: Value,
        ctx: &mut ExecutionContext,
    ) -> Result<TaskResult> {
        let with = match &task.task {
            Task::Call(c) => c.with.clone().unwrap_or(json!({})),
            _ => return Err(RuntimeError::task_failed(&task.name, "expected call task")),
        };

        // The platform tables say who may use what (users, orgs, members, agents):
        // only A3T's own flows touch them. A project's data goes in its adb.
        if flowr_policy::namespace::namespace_guard().enforcing()
            && !flowr_policy::namespace::PLATFORM_NAMESPACES.contains(&ctx.namespace.as_str())
        {
            return Err(RuntimeError::task_failed(&task.name, format!(
                "call:lancedb is for A3T's own flows; a flow in project '{}' keeps its data with call: adb",
                ctx.namespace)));
        }
        let operation = with.get("operation").and_then(|v| v.as_str()).unwrap_or("query");
        let table_name = with.get("table").and_then(|v| v.as_str()).unwrap_or("");
        // A database the step names that is gone: say so, by name — never open the
        // embedded default in its place (another database, or a path it can't use).
        if let Some(rn) = with.get("_resource").and_then(|v| v.as_str()).filter(|r| *r != platform_db_resource()) {
            if let Some(storage) = ctx.storage.as_ref().and_then(|s| s.downcast_ref::<std::sync::Arc<dyn flowr_storage::StorageBackend>>()) {
                let (ns, name) = rn.split_once('/').unwrap_or(("a3t", rn));
                if storage.resources().get(ns, name).await.is_err() {
                    return Err(RuntimeError::ResourceNotFound(format!(
                        "the database resource '{rn}' does not exist (it was deleted or renamed); pick another in the flow's settings"
                    )));
                }
            }
        }
        let db = platform_db_for(ctx, with.get("_resource").and_then(|v| v.as_str())).await;
        info!(task = %task.name, op = %operation, table = %table_name, db = %db.describe(), "call:lancedb");
        let comm = RuntimeError::Communication;

        // A write to the tables that say who may use which project: drop this
        // pod's access snapshot, so a project made a moment ago is usable at once.
        if matches!(operation, "insert" | "update" | "delete") && crate::access::GUARD_TABLES.contains(&table_name) {
            crate::access::invalidate();
        }

        match operation {
            "list_tables" => Ok(TaskResult::new(json!(db.list_tables().await.map_err(comm)?))),

            "query" => {
                let filter = with.get("filter").and_then(|v| v.as_str());
                let limit = with.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
                let batches = db.query(table_name, filter, limit).await.map_err(comm)?;
                Ok(TaskResult::new(json!(batches_to_json(&batches))))
            }

            "insert" => {
                let records = with.get("records").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                let n = db.insert(table_name, &records).await.map_err(comm)?;
                Ok(TaskResult::new(json!({"inserted": n})))
            }

            "create_table" => {
                let mode = with.get("mode").and_then(|v| v.as_str()).unwrap_or("create_if_not_exists");
                let schema = with.get("schema").and_then(|v| v.as_object());
                // `create_or_reset_empty`: as create_if_not_exists, but a table that
                // exists with no rows is made again with `schema`, so a table first made
                // without its columns (filters on them fail) heals on the next install.
                // A table with rows is never touched.
                if mode == "create_or_reset_empty" {
                    if let Some(s) = schema {
                        if db.list_tables().await.map_err(comm)?.iter().any(|t| t == table_name) {
                            let rows: usize = db.query(table_name, None, 1).await.map_err(comm)?.iter().map(|b| b.num_rows()).sum();
                            if rows > 0 {
                                return Ok(TaskResult::new(json!({"created": false, "exists": true})));
                            }
                            let columns: Vec<String> = s.keys().cloned().collect();
                            db.replace_table(table_name, &columns, &[]).await.map_err(comm)?;
                            return Ok(TaskResult::new(json!({"created": false, "exists": true, "reset": true, "table": table_name})));
                        }
                    }
                    return Ok(TaskResult::new(db.create_table(table_name, schema, "create_if_not_exists").await.map_err(comm)?));
                }
                Ok(TaskResult::new(db.create_table(table_name, schema, mode).await.map_err(comm)?))
            }

            // A new column on a table that has rows (inserts naming it are refused
            // until then): `columns: [name, …]`, UTF-8, empty in existing rows.
            "add_columns" => {
                let columns: Vec<String> = with.get("columns").and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                if columns.is_empty() {
                    return Err(RuntimeError::task_failed(&task.name, "add_columns requires 'columns'"));
                }
                Ok(TaskResult::new(db.add_columns(table_name, &columns).await.map_err(comm)?))
            }

            "update" => {
                let filter = with.get("filter").and_then(|v| v.as_str())
                    .ok_or_else(|| RuntimeError::task_failed(&task.name, "update requires 'filter'"))?;
                let values = with.get("values").and_then(|v| v.as_object())
                    .ok_or_else(|| RuntimeError::task_failed(&task.name, "update requires 'values' object"))?;
                // GOV-9: a change to an agent's record waits for a second admin when
                // its org asks for one (four_eyes), as policy changes do.
                if table_name == "agent_configs" && !matches!(ctx.principal, flowr_policy::Principal::Service { .. }) {
                    if let Some(storage) = ctx.storage.as_ref().and_then(|s| s.downcast_ref::<std::sync::Arc<dyn flowr_storage::StorageBackend>>()) {
                        let rows = db.query(table_name, Some(filter), 2).await.map(|b| batches_to_json(&b)).unwrap_or_default();
                        if let [row] = rows.as_slice() {
                            if let Some(held) = crate::policy_changes::hold_agent_update(storage.as_ref(), &ctx.principal, row, filter, values).await {
                                return Ok(TaskResult::new(held));
                            }
                        }
                    }
                }
                // Say what was changed: an update that matches no row changed nothing.
                let rows = db.query(table_name, Some(filter), 100_000).await.map(|b| batches_to_json(&b).len()).map_err(comm)?;
                if rows == 0 {
                    return Ok(TaskResult::new(json!({"updated": false, "rows": 0})));
                }
                db.update(table_name, filter, values).await.map_err(comm)?;
                Ok(TaskResult::new(json!({"updated": true, "rows": rows})))
            }

            "delete" => {
                let filter = with.get("filter").and_then(|v| v.as_str())
                    .ok_or_else(|| RuntimeError::task_failed(&task.name, "delete requires 'filter'"))?;
                // The dependency tree: a template with agents, a deployed agent.
                let rows = crate::integrity::check_table_delete(db.as_ref(), table_name, filter)
                    .await
                    .map_err(|why| RuntimeError::task_failed(&task.name, why))?;
                // Nothing matched: nothing was deleted, and the answer says so.
                if rows.is_empty() {
                    return Ok(TaskResult::new(json!({"deleted": false, "rows": 0})));
                }
                db.delete(table_name, filter).await.map_err(comm)?;
                // An agent that is gone takes its API keys with it.
                if table_name == "agent_configs" {
                    let ids: Vec<String> = rows.iter().filter_map(|r| r.get("id").and_then(|v| v.as_str())).map(str::to_string).collect();
                    crate::agent_keys::revoke_all(db.as_ref(), &ids).await;
                    // ...and its own security policy.
                    for id in &ids {
                        let _ = db.delete(crate::agent_space::security::TABLE, &format!("agent_id = {}", sql_quote(id))).await;
                    }
                    if let Some(gate) = crate::policy_gate::get() {
                        gate.changed().await;
                    }
                }
                Ok(TaskResult::new(json!({"deleted": true, "rows": rows.len()})))
            }

            other => {
                warn!(op = %other, "unsupported lancedb operation, returning empty");
                Ok(TaskResult::new(json!({})))
            }
        }
    }
}

/// The platform database a task's `_resource` names (default `a3t/db_a3t_platform`).
async fn platform_db_for(ctx: &ExecutionContext, resource: Option<&str>) -> std::sync::Arc<dyn PlatformDb> {
    let resource = resource.unwrap_or(platform_db_resource());
    match ctx.storage.as_ref().and_then(|s| s.downcast_ref::<std::sync::Arc<dyn flowr_storage::StorageBackend>>()) {
        Some(storage) => open_platform_db(storage.as_ref(), Some(resource), default_platform_db_path()).await,
        None => std::sync::Arc::new(crate::platform_db::LanceDbPlatform::new(default_platform_db_path())),
    }
}

pub fn batches_to_json(batches: &[arrow_array::RecordBatch]) -> Vec<Value> {
    use arrow_array::Array;
    let mut rows = Vec::new();
    for batch in batches {
        let schema = batch.schema();
        for row_idx in 0..batch.num_rows() {
            let mut obj = serde_json::Map::new();
            for (col_idx, field) in schema.fields().iter().enumerate() {
                let col = batch.column(col_idx);
                if let Some(str_arr) = col.as_any().downcast_ref::<arrow_array::StringArray>() {
                    if str_arr.is_valid(row_idx) {
                        obj.insert(field.name().clone(), json!(str_arr.value(row_idx)));
                    }
                } else if let Some(str_arr) = col.as_any().downcast_ref::<arrow_array::LargeStringArray>() {
                    if str_arr.is_valid(row_idx) {
                        obj.insert(field.name().clone(), json!(str_arr.value(row_idx)));
                    }
                }
            }
            if !obj.is_empty() {
                rows.push(Value::Object(obj));
            }
        }
    }
    rows
}

/// Read a table from the A3T platform database.
///
/// The registry lives in the platform database (`a3t/db_a3t_platform`), and the
/// `a3t-*` CRUD flows are how the console reads it. The MCP agent tools used to scan
/// a state key instead, which nothing writes — so they reported "no agents" while the
/// console listed several. This is the one reader they now share.
pub async fn query_platform_table(
    storage: &dyn flowr_storage::StorageBackend,
    table: &str,
    filter: Option<String>,
    limit: usize,
) -> std::result::Result<Vec<Value>, String> {
    let db = open_platform_db(storage, Some(platform_db_resource()), default_platform_db_path()).await;
    // A table that has never been written is "no rows", not an error — the
    // console shows an empty list in that case rather than failing.
    if !db.list_tables().await?.contains(&table.to_string()) {
        return Ok(Vec::new());
    }
    Ok(batches_to_json(&db.query(table, filter.as_deref(), limit).await?))
}

/// Quote a value for a platform filter expression. Doubling the quote is what the
/// update path already does; without it a name containing an apostrophe would
/// break the expression (or worse, change which rows match).
pub fn sql_quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', "''"))
}
