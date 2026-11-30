#![recursion_limit = "256"]
//! ClawdFlow Server Library
//!
//! Reusable server components for both `clawdflow` CE and `flowr` EE binaries.
//!
//! Exposes `build_ce_router()` which returns an Axum Router with all CE endpoints.
//! The FlowR EE binary can merge additional routes (UI, etc.) before serving.

pub mod access;
pub mod tool_flows;
pub mod agent_keys;
pub mod agent_space;
pub mod approval;
pub mod policy_health;
pub mod policy_changes;
pub mod audit_retention;
pub mod agent_inventory;
pub mod budget;
pub mod audit_export;
pub mod agent_token;
pub mod pii;
pub mod conditions;
pub mod prompt_guard;
pub mod access_reviews;
pub mod egress_rules;
pub mod token_stream;
pub mod mcp_stream;
pub mod canvas;
pub mod ops;
pub mod user_context;
/// Files: browse a storage resource (s3, minio, gcs, azure, ftp).
pub mod storage_browse;
mod engine_worker;
pub mod engine_adb;
pub mod events;
mod grants_store;
pub(crate) mod subflow;
pub mod engine_remote;
mod journal_hook;
pub mod integrity;
pub mod handlers;
pub mod registry;
pub mod topic_triggers;
pub mod platform_db;
pub mod policy_gate;
pub mod org_policy;
pub mod decision_log;
pub mod people_names;
pub mod router;
pub mod gateway;
pub mod shared_registry;

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{
        sse::{Event, Sse},
        IntoResponse, Json,
    },
    routing::{get, post},
    Extension, Router,
};
use flowr_ce_storage::LanceStorage;
use flowr_mcp_core::{
    error_codes, get_tools, handle_tool_call, CallToolParams, InitializeResult,
    JsonRpcRequest, JsonRpcResponse, Principal, ServerCapabilities, ServerInfo, ToolsCapability,
    ToolsListResult,
};
use flowr_storage::StorageBackend;
use flowr_types::{ExecutionRequest, ExecutionState, ExecutionStatus};
use futures::stream::{self, Stream};
use serde_json::{json, Value};
use tower_http::cors::{Any, CorsLayer};
use tracing::{error, info, warn};
use uuid::Uuid;

// Re-export crates for downstream use
pub use flowr_ce_storage;
pub use flowr_ce_agents;
pub use flowr_storage;
pub use flowr_types;

/// Server configuration
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub mode: String,
    pub data_dir: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let data_dir = std::env::var("CLAWDFLOW_DATA_DIR").unwrap_or_else(|_| {
            dirs::data_local_dir()
                .map(|p| p.join("clawdflow").to_string_lossy().to_string())
                .unwrap_or_else(|| ".clawdflow".to_string())
        });
        Self {
            port: 3002,
            mode: "http".to_string(),
            data_dir,
        }
    }
}

/// Application state shared across all handlers
pub struct AppState {
    pub storage: Arc<dyn StorageBackend>,
}

/// Global storage reference for trigger/template persistence
static GLOBAL_STORAGE: std::sync::OnceLock<Arc<dyn StorageBackend>> = std::sync::OnceLock::new();

/// Initialize LanceDB storage
pub async fn init_storage(data_dir: &str) -> anyhow::Result<Arc<dyn StorageBackend>> {
    init_storage_with(data_dir, engine_enabled()).await
}

/// [`init_storage`], choosing the engine store explicitly.
pub async fn init_storage_with(data_dir: &str, engine: bool) -> anyhow::Result<Arc<dyn StorageBackend>> {
    std::fs::create_dir_all(data_dir)?;
    let db_path = format!("{}/clawdflow.lance", data_dir);
    info!("Using database at: {}", db_path);

    let storage = LanceStorage::new(&db_path)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    // Runs go through the durable engine store — ADB (stage H): an ADB server
    // when FLOWR_ENGINE_ADB_URL is set, else ADB embedded in <data_dir>/adb —
    // unless FLOWR_STORE=lance. A runtime pod without an ADB URL reaches the
    // console's store through its gateway (FLOWR_ENGINE_URL), which also
    // carries its chat and agent streams to the console either way.
    let gateway = engine_remote::remote_from_env().filter(|_| engine);
    let mut embedded = false;
    let adb = engine_adb::remote_from_env(data_dir).filter(|_| engine);
    // Chat and agent output: through ADB to whichever FlowR holds the viewer
    // (cluster mode), else forwarded to the console over its gateway.
    if let (Some(g), None) = (&gateway, &adb) {
        g.transport().forward_streams();
    }
    let storage = if let Some(adb) = adb {
        info!(url = %std::env::var("FLOWR_ENGINE_ADB_URL").unwrap_or_default(), space = %engine_adb::space(data_dir), "engine store: ADB (remote)");
        let adb: Arc<dyn flowr_storage::engine::EngineStore> = Arc::new(adb);
        if stream_through_adb() {
            token_stream::cluster(Arc::clone(&adb));
            mcp_stream::cluster(Arc::clone(&adb));
            info!("chat and agent streams: through ADB (cluster)");
        } else if let Some(g) = &gateway {
            g.transport().forward_streams();
        }
        storage.with_engine(adb)
    } else if let Some(remote) = gateway {
        // A runtime: the console holds the queue, runs and journals.
        info!(url = %std::env::var("FLOWR_ENGINE_URL").unwrap_or_default(), "engine store: remote (console gateway)");
        storage.with_engine(Arc::new(remote))
    } else if engine {
        embedded = true;
        storage.with_engine(engine_adb::embedded(data_dir).await?)
    } else {
        storage
    };
    let storage = Arc::new(storage);
    storage.init().await.map_err(|e| anyhow::anyhow!("{}", e))?;

    info!("Storage initialized successfully");
    match std::env::var("FLOWR_REGISTRY_ADB").ok().filter(|u| !u.is_empty()) {
        Some(url) => shared_registry_storage(storage, &url, &db_path).await,
        None if embedded && registry_on_adb() => embedded_registry_storage(storage, data_dir, &db_path).await,
        None => Ok(storage),
    }
}

/// With a remote ADB engine store, chat and agent output goes through ADB
/// (`FLOWR_STREAMS=gateway` keeps the previous forwarding to the console).
pub fn stream_through_adb() -> bool {
    !std::env::var("FLOWR_STREAMS").map(|v| v.eq_ignore_ascii_case("gateway")).unwrap_or(false)
}

/// EE with a shared registry: every state key, the settings and the triggers are
/// shared, so any FlowR in the cluster can take over from another (stage 1 of
/// `.ai/A3T_CLUSTER_ARCHITECTURE.md`). `FLOWR_SHARED_STATE=agent` keeps the
/// previous split: only `agent:*` keys shared, the rest on the pod's disk.
pub fn shared_state_all() -> bool {
    !std::env::var("FLOWR_SHARED_STATE").map(|v| v.eq_ignore_ascii_case("agent")).unwrap_or(false)
}

/// CE keeps its registry and state on its embedded ADB too (one store), unless
/// `FLOWR_REGISTRY=lance` keeps them in `clawdflow.lance`.
pub fn registry_on_adb() -> bool {
    !std::env::var("FLOWR_REGISTRY").map(|v| v.eq_ignore_ascii_case("lance")).unwrap_or(false)
}

/// Flows, resources and every state key on the ADB engine in this process
/// (platform tables in `<data_dir>/adb`, beside the runs). The first start
/// copies them from `clawdflow.lance`, which is left as it was.
async fn embedded_registry_storage(
    local: Arc<dyn StorageBackend>,
    data_dir: &str,
    local_path: &str,
) -> anyhow::Result<Arc<dyn StorageBackend>> {
    let (engine, key) = engine_adb::local(data_dir).await?;
    let db: Arc<dyn platform_db::PlatformDb> = Arc::new(platform_db::EmbeddedAdbPlatform::new(engine, key));
    let shared = shared_registry::SharedRegistryStorage::new(local, Arc::clone(&db), Vec::new()).all_state();
    shared.init().await.map_err(|e| anyhow::anyhow!("registry on ADB ({}): {e}", db.describe()))?;
    let copied = shared_registry::seed_with(&*db, local_path, true).await.map_err(|e| anyhow::anyhow!("copying the registry into ADB: {e}"))?;
    info!(registry = %shared.describe(), ?copied, "registry and state: ADB (embedded)");
    Ok(Arc::new(shared))
}

/// Whether this process uses the console's engine store over the gateway
/// (`FLOWR_ENGINE_URL`) — a runtime pod.
pub fn engine_remote_enabled() -> bool {
    std::env::var("FLOWR_ENGINE_URL").map(|u| !u.is_empty()).unwrap_or(false)
}

/// Whether runs go through the durable engine store — the default;
/// `FLOWR_STORE=lance` keeps the previous in-memory queue.
pub fn engine_enabled() -> bool {
    !std::env::var("FLOWR_STORE").map(|v| v.eq_ignore_ascii_case("lance")).unwrap_or(false)
}

/// The deployment a runtime pod serves (`A3T_CANVAS` = `namespace/name`, set by the
/// a3t-controller), or `None` for a console FlowR.
pub fn runtime_canvas() -> Option<(String, String)> {
    let c = std::env::var("A3T_CANVAS").ok().filter(|c| !c.is_empty())?;
    let (ns, name) = c.split_once('/').unwrap_or(("default", c.as_str()));
    Some((ns.to_string(), name.to_string()))
}

/// The ADB topic a deployed canvas takes its work from (ADB MVP W2b).
pub fn canvas_topic(namespace: &str, name: &str) -> String {
    format!("canvas.{namespace}.{name}")
}

/// `FLOWR_REGISTRY_ADB` (EE): the registry and agent state on that ADB's platform
/// tables, shared by the console and its runtime pods ([`shared_registry`]). A
/// console seeds an empty shared registry from its local one on first boot; a
/// runtime never does. ADB must be reachable: a FlowR told to share its registry
/// doesn't quietly run on a private one.
async fn shared_registry_storage(
    local: Arc<dyn StorageBackend>,
    url: &str,
    local_path: &str,
) -> anyhow::Result<Arc<dyn StorageBackend>> {
    if !platform_db::ADB_PLATFORM_SUPPORTED {
        anyhow::bail!("FLOWR_REGISTRY_ADB is set, but a shared registry on ADB is a FlowR EE feature (this build has no adb-platform)");
    }
    let flight = std::env::var("FLOWR_REGISTRY_ADB_FLIGHT").ok().filter(|f| !f.is_empty());
    let db = platform_db::open_platform_db_config(
        &serde_json::json!({ "backend": "adb", "url": url, "flight_url": flight }),
        handlers::call_lancedb::default_platform_db_path(),
    );
    let runtime = runtime_canvas();
    // A runtime keeps its trigger (and the subscription it acked) in ADB, under
    // its deployment, so a replacement pod resumes where the last one stopped.
    let aliases = runtime
        .iter()
        .map(|(ns, name)| ("_triggers".to_string(), format!("runtime:{ns}/{name}:triggers")))
        .collect();
    let mut shared = shared_registry::SharedRegistryStorage::new(local, Arc::clone(&db), aliases);
    let all = shared_state_all();
    if all {
        shared = shared.all_state();
    }
    let mut tries = 0;
    loop {
        match shared.init().await {
            Ok(()) => break,
            Err(e) if tries < 30 => {
                tries += 1;
                warn!(adb = %db.describe(), error = %e, "shared registry: ADB not ready; retrying");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(e) => anyhow::bail!("shared registry on {}: {e}", db.describe()),
        }
    }
    if runtime.is_none() {
        shared_registry::seed(&*db, local_path).await.map_err(|e| anyhow::anyhow!("seeding the shared registry: {e}"))?;
        if all {
            shared_registry::migrate_local(&*db, local_path).await.map_err(|e| anyhow::anyhow!("copying local state to the shared registry: {e}"))?;
        }
    }
    info!(registry = %shared.describe(), runtime = ?runtime, all_state = all, "registry and agent state on ADB (shared)");
    Ok(Arc::new(shared))
}

/// Restore persisted triggers from state store, then start the `adb_topic`
/// trigger readers (they follow trigger changes from then on).
pub async fn restore_triggers(storage: &Arc<dyn StorageBackend>) {
    if let Ok(Some(data)) = storage.state().get("_triggers").await {
        match flowr_ce_agents::trigger_manager().import_all(&data).await {
            Ok(count) => info!(count = count, "Triggers restored"),
            Err(e) => warn!(error = %e, "Failed to restore triggers"),
        }
    }
    runtime_trigger(storage).await;
    topic_triggers::spawn(Arc::clone(storage));
    // CA-9: cron triggers fire. Every FlowR runs the scheduler; each tick starts
    // one run per target (the dedupe key above), however many deliver it.
    flowr_ce_agents::trigger_manager().start_cron_scheduler(
        Arc::new(TriggerAgentAdapter),
        Arc::new(TriggerWorkflowAdapter { principal: None, blocked: Default::default() }),
    );
    // Shared triggers: another FlowR may change them; follow (the trigger store
    // reloads the set from the shared state on every read).
    if std::env::var("FLOWR_REGISTRY_ADB").map(|u| !u.is_empty()).unwrap_or(false) && shared_state_all() {
        let storage = Arc::clone(storage);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
            loop {
                tick.tick().await;
                if let Err(e) = storage.triggers().list(None).await {
                    tracing::debug!(error = %e, "trigger reload failed");
                }
            }
        });
    }
}

/// A runtime pod (ADB MVP W2b): make sure its deployment has the `adb_topic`
/// trigger that runs `A3T_FLOW` once per message on the canvas topic. The ADB is
/// the resource `A3T_ADB_RESOURCE` (default `a3t/agent-memory`) in the shared
/// registry. The trigger id is fixed per deployment, so a restored one (with its
/// subscription) is kept.
async fn runtime_trigger(storage: &Arc<dyn StorageBackend>) {
    use flowr_ce_agents::triggers::types::{Trigger, TriggerConfig, TriggerTarget};
    let Some((ns, name)) = runtime_canvas() else { return };
    let Some(flow) = std::env::var("A3T_FLOW").ok().filter(|f| !f.is_empty()) else {
        warn!(canvas = %format!("{ns}/{name}"), "runtime: A3T_CANVAS without A3T_FLOW; nothing to run");
        return;
    };
    let (fns, fname) = flow.split_once('/').unwrap_or(("default", flow.as_str()));
    let resource = std::env::var("A3T_ADB_RESOURCE").ok().filter(|r| !r.is_empty())
        .unwrap_or_else(|| crate::agent_space::ORG_ADB.to_string());
    let topic = canvas_topic(&ns, &name);
    let id = format!("runtime-{ns}-{name}");
    // An agent's deployment (`A3T_AGENT`): each message is a turn of that agent,
    // not an agentless run of its turn flow (which would answer as the assistant).
    let target = match std::env::var("A3T_AGENT").ok().filter(|a| !a.is_empty()) {
        Some(agent_id) => TriggerTarget::A3tAgent { agent_id, message: None, conversation: None },
        None => TriggerTarget::Workflow { namespace: fns.to_string(), name: fname.to_string(), input_mapping: None },
    };
    let manager = flowr_ce_agents::trigger_manager();
    if let Some(t) = manager.get(&id).await {
        let same = matches!(&t.config, TriggerConfig::AdbTopic { resource: r, topic: tp, .. } if *r == resource && *tp == topic)
            && t.targets.len() == 1 && same_target(&t.targets[0], &target);
        if same {
            info!(trigger = %id, topic = %topic, flow = %flow, "runtime: canvas trigger restored");
            return;
        }
        let _ = manager.delete(&id).await;
    }
    let trigger = Trigger {
        environment: None,
        id: id.clone(),
        name: format!("canvas {ns}/{name}"),
        namespace: ns.clone(),
        config: TriggerConfig::AdbTopic { resource, topic: topic.clone(), filter: None, message_template: None, subscription: None },
        targets: vec![target],
        enabled: true,
        status: Default::default(),
        description: Some("Runs the deployed flow (or agent) once per message on the canvas topic (a3t-controller runtime).".into()),
        display_name: None,
    };
    match manager.create(trigger).await {
        Ok(_) => {
            info!(trigger = %id, topic = %topic, flow = %flow, "runtime: canvas trigger created");
            let data = manager.export_all().await;
            if let Err(e) = storage.state().set("_triggers", data, None).await {
                warn!(error = %e, "runtime: trigger not persisted");
            }
        }
        Err(e) => warn!(trigger = %id, error = %e, "runtime: canvas trigger not created"),
    }
}

/// Whether two runtime-trigger targets deliver to the same place.
fn same_target(a: &flowr_ce_agents::triggers::types::TriggerTarget, b: &flowr_ce_agents::triggers::types::TriggerTarget) -> bool {
    use flowr_ce_agents::triggers::types::TriggerTarget as T;
    match (a, b) {
        (T::Workflow { namespace: n1, name: f1, .. }, T::Workflow { namespace: n2, name: f2, .. }) => n1 == n2 && f1 == f2,
        (T::A3tAgent { agent_id: a1, .. }, T::A3tAgent { agent_id: a2, .. }) => a1 == a2,
        _ => false,
    }
}

/// Persist triggers to state store
pub async fn persist_triggers() {
    if let Some(storage) = GLOBAL_STORAGE.get() {
        let data = flowr_ce_agents::trigger_manager().export_all().await;
        if let Err(e) = storage.state().set("_triggers", data, None).await {
            warn!(error = %e, "Failed to persist triggers");
        }
    }
}

/// Build the CE router with all ClawdFlow endpoints.
/// Returns a Router that can be extended with additional routes.
pub fn build_ce_router(storage: Arc<dyn StorageBackend>) -> Router {
    let _ = GLOBAL_STORAGE.set(storage.clone());
    // Deletes through the shared MCP tools respect the dependency tree too.
    flowr_mcp_core::set_delete_guard(Arc::new(integrity::Guard { storage: storage.clone() }));
    // `send_event` also starts the flows of event triggers.
    events::install_sink();
    // Approval answers given to agents hold across processes (L39).
    grants_store::install(storage.clone());

    let registry_routes = registry::registry_router(storage.clone());
    let canvas_routes = canvas::canvas_router(storage.clone());
    let ops_routes = ops::ops_router(storage.clone());
    let storage_routes = storage_browse::router(storage.clone());
    let agent_space_routes = agent_space::router(storage.clone());
    let org_policy_routes = org_policy::router(storage.clone());
    let inventory_routes = agent_inventory::routes(storage.clone());

    let state = Arc::new(AppState { storage });

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        // MCP protocol
        .route("/sse", get(sse_handler).post(sse_message_handler))
        .route("/message", post(message_handler))
        // Live agent token stream (CE + EE). Keyed by session_id so the client can
        // attach before its run has an instance id.
        .route("/chat/stream/:session_id", get(chat_stream_handler))
        // AI SDK UI Message Stream (v1) — one request that starts the run and
        // streams it back, for @ai-sdk/svelte's Chat client.
        .route("/chat", post(chat_ui_stream_handler))
        // Chat history, owned by the signed-in principal so it follows the user
        // across devices instead of living in one browser's localStorage.
        // Per-user UI pins (pinned conversations, flows, resources …). Keyed by the
        // caller, so there is nothing cross-user to authorize beyond being signed in.
        .route("/ui/pins", get(list_pins_handler).post(set_pin_handler))
        .route("/chat/sessions", get(list_chat_sessions_handler))
        // Permissions answered in a conversation: the user's own view of them,
        // and the only way to lift a refusal. Deliberately NOT agent-callable.
        .route("/chat/sessions/:session_id/permissions", get(list_permissions_handler))
        .route("/chat/sessions/:session_id/permissions/lift", post(lift_permission_handler))
        .route("/chat/sessions/:session_id", get(get_chat_session_handler)
                                            .delete(delete_chat_session_handler))
        .route("/health", get(health_handler))
        // Agent management
        .route("/agents", get(list_agents_handler))
        .route("/agents/:agent_id", get(get_agent_handler))
        .route("/agents/:agent_id/history", get(agent_history_handler))
        .route("/agents/:agent_id/health", get(agent_health_handler))
        .route("/agents/:agent_id/metrics", get(agent_metrics_handler))
        // Triggers
        .route("/triggers", get(list_triggers_handler).post(create_trigger_handler))
        // Dev time: run a mapping over sample events, as the trigger would.
        .route("/triggers/mapping/check", post(mapping_check_handler))
        .route("/triggers/:trigger_id", get(get_trigger_handler).delete(delete_trigger_handler))
        .route("/triggers/:trigger_id/enable", post(enable_trigger_handler))
        .route("/triggers/:trigger_id/pause", post(pause_trigger_handler))
        .route("/triggers/:trigger_id/attach", post(attach_trigger_handler))
        .route("/triggers/:trigger_id/detach", post(detach_trigger_handler))
        // Templates
        .route("/templates", get(list_templates_handler).post(create_template_handler))
        .route("/templates/:name", get(get_template_handler).delete(delete_template_handler))
        .route("/templates/:name/:version", get(get_template_version_handler))
        .route("/templates/:name/activate/:version", post(activate_template_handler))
        // Human-in-the-loop input endpoints
        .route("/inputs", get(list_inputs_handler))
        .route("/inputs/:request_id", get(get_input_handler).post(submit_input_handler))
        // Webhook (exact form + catch-all path form, e.g. /webhook/agent/{id}/chat)
        .route("/events/:namespace", post(events::post_event))
        .route("/webhook", post(webhook_handler))
        .route("/webhook/*path", post(webhook_handler))
        .layer(cors)
        .with_state(state)
        // Registry API (has its own state, merged after with_state)
        .merge(Router::new().nest("/registry", registry_routes))
        // Canvas deploy path (own state)
        .merge(Router::new().nest("/canvas", canvas_routes))
        // Runtime console: deployments, pause/resume, runtime state, metrics
        .merge(Router::new().nest("/ops", ops_routes))
        // Files: list a bucket or directory, preview a file (read only)
        .merge(Router::new().nest("/storage", storage_routes))
        // Agents as repos: an agent's memory space, branches, tags, layers, fork, promote
        .merge(agent_space_routes)
        .merge(org_policy_routes)
        .merge(inventory_routes)
        // AO-1: this process's metrics (with an embedded ADB's in CE).
        .route("/metrics", get(metrics_text))
        .route("/admin/stats/metrics", get(metrics_json))
        // AO-2: every request by route template, outermost so refusals count too.
        .layer(axum::middleware::from_fn(http_metrics))
}

/// AO-2: an HTTP request's metrics, by its route template (never the raw path).
async fn http_metrics(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let route = req.extensions().get::<axum::extract::MatchedPath>().map(|p| p.as_str().to_string()).unwrap_or_else(|| "other".into());
    let m = flowr_metrics::get();
    m.requests_in_flight.inc();
    let t = flowr_metrics::Timer::start();
    let r = next.run(req).await;
    m.requests_in_flight.dec();
    let class = match r.status().as_u16() {
        200..=399 => "ok",
        401 | 403 => "denied",
        400..=499 => "client_error",
        _ => "server_error",
    };
    m.requests.with_label_values(&[route.as_str(), class]).inc();
    m.request_seconds.with_label_values(&[route.as_str()]).observe(t.took().as_secs_f64());
    r
}

/// AO-1: Prometheus text: FlowR's metrics, then an embedded ADB's (CE; `adb_` names).
async fn metrics_text() -> impl IntoResponse {
    let mut text = flowr_metrics::render();
    text.push_str(&adb_core::metrics::render());
    ([(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4")], text)
}

/// AO-1: the same as JSON with p50 / p90 / p99 (for the A3T UI).
async fn metrics_json() -> Json<Value> {
    let mut v = flowr_metrics::snapshot();
    if let (Some(o), Value::Object(adb)) = (v.as_object_mut(), adb_core::metrics::snapshot()) {
        o.extend(adb);
    }
    Json(v)
}

/// Spawn the background execution worker
pub fn spawn_worker(storage: Arc<dyn StorageBackend>) {
    if let Some(engine) = storage.engine() {
        engine_adb::spawn_live_pools(engine);
    }
    tokio::spawn(async move {
        run_worker(storage).await;
    });
}

/// Run an engine worker for `pools` only — no gateway, no routing: what a
/// runtime pod does (and what tests use to stand one up).
pub fn spawn_pool_worker(storage: Arc<dyn StorageBackend>, pools: Vec<String>) {
    if let Some(engine) = storage.engine() {
        if pools.iter().any(|p| p == router::GATEWAY_POOL) {
            let s = storage.clone();
            tokio::spawn(async move { gateway::seed(s.as_ref()).await });
        }
        tokio::spawn(engine_worker::run(storage, engine, pools));
    }
}

/// Run the HTTP server with the given router
pub async fn serve(router: Router, port: u16) -> anyhow::Result<()> {
    serve_on(router, "0.0.0.0", port).await
}

/// Serve on `host:port` (RT-11: a FlowR that enforces no policy listens on
/// loopback unless told otherwise).
pub async fn serve_on(router: Router, host: &str, port: u16) -> anyhow::Result<()> {
    let addr = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    info!(addr = %addr, "HTTP/SSE server listening");
    info!(
        "Claude Desktop config: {{ \"mcpServers\": {{ \"clawdflow\": {{ \"url\": \"http://<host>:{}/sse\" }} }} }}",
        port
    );

    axum::serve(listener, router).await?;
    Ok(())
}

/// Run the stdio MCP server
pub async fn run_stdio(storage: Arc<dyn StorageBackend>) -> anyhow::Result<()> {
    run_stdio_server(storage).await
}

// =============================================================================
// All handler implementations below. These are used by build_ce_router().
// =============================================================================

// Include all handlers, worker, SSE, MCP protocol handlers
// These were previously in main.rs — now they live here so both
// clawdflow (CE binary) and flowr (EE binary) can use them.

async fn health_handler() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "service": "clawdflow",
        "version": env!("CARGO_PKG_VERSION")
    }))
}

// --- Agent handlers ---

async fn list_agents_handler() -> impl IntoResponse {
    Json(json!({ "agents": [], "count": 0, "note": "CNCF workflow agents — use MCP tools (list_agents, send_message) instead" }))
}

async fn get_agent_handler(
    axum::extract::Path(agent_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    (StatusCode::OK, Json(json!({"agent_id": agent_id, "note": "Use get_agent MCP tool"})))
}

async fn agent_history_handler(
    axum::extract::Path(agent_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    (StatusCode::OK, Json(json!({"agent_id": agent_id, "note": "Use get_agent_history MCP tool"})))
}

async fn agent_health_handler(
    axum::extract::Path(agent_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    (StatusCode::OK, Json(json!({"agent_id": agent_id, "status": "healthy"})))
}

async fn agent_metrics_handler(
    axum::extract::Path(agent_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    (StatusCode::OK, Json(json!({"agent_id": agent_id, "metrics": {}})))
}

// --- Human input handlers ---

/// Approvals runs are waiting for in the engine store (durable, L1), in the
/// shape of an `InputRequest`.
async fn durable_approvals(storage: &dyn StorageBackend) -> Vec<Value> {
    let Some(engine) = storage.engine() else { return Vec::new() };
    engine
        .approvals()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(run, id, mut req)| {
            req["id"] = json!(id);
            req["channel"] = json!("chat");
            req["status"] = json!("pending");
            req["run_id"] = json!(run);
            req
        })
        .collect()
}

/// May `principal` see this pending request? A request names who may answer
/// it (`context.approver`); it also carries the tool's arguments, so it is
/// shown to that person and to platform InfoSec only. With no policy enforced
/// (CE `allow_all`) everyone may.
async fn may_see_input(storage: &dyn StorageBackend, principal: Option<&Principal>, req: &Value) -> bool {
    if !flowr_policy::namespace::namespace_guard().enforcing() {
        return true;
    }
    let Some(p) = principal else { return false };
    p.roles().iter().any(|r| r == flowr_policy::roles::SUPER_ADMIN || r == flowr_policy::roles::SECURITY_ADMIN)
        || crate::approval::may_answer(storage, p, req).await
}

/// List the pending input requests the caller may answer (InfoSec: all).
async fn list_inputs_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
) -> impl IntoResponse {
    let who = principal.as_ref().map(|Extension(p)| p);
    let mut pending: Vec<Value> = flowr_ce_agents::input_manager().list_pending().await.into_iter().map(|r| json!(r)).collect();
    pending.extend(durable_approvals(state.storage.as_ref()).await);
    let mut mine = Vec::new();
    for mut r in pending {
        if may_see_input(state.storage.as_ref(), who, &r).await {
            // Whether the caller may answer it, not just see it: the console shows
            // the answer buttons from this (a rule names a role, not a person).
            let can = match who { Some(p) => crate::approval::may_answer(state.storage.as_ref(), p, &r).await, None => false };
            if let Some(o) = r.as_object_mut() { o.insert("can_answer".into(), json!(can)); }
            mine.push(r);
        }
    }
    let pending = mine;
    let count = pending.len();
    Json(json!({ "inputs": pending, "count": count }))
}

/// Get a specific pending input request
async fn get_input_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    axum::extract::Path(request_id): axum::extract::Path<String>,
) -> impl IntoResponse {
    let who = principal.as_ref().map(|Extension(p)| p);
    let found = match flowr_ce_agents::input_manager().get_pending(&request_id).await {
        Some(req) => Some(json!(req)),
        None => durable_approvals(state.storage.as_ref()).await.into_iter().find(|r| r["id"] == request_id),
    };
    // Someone else's request is reported as missing, so ids cannot be probed.
    let found = match found {
        Some(r) if may_see_input(state.storage.as_ref(), who, &r).await => Some(r),
        _ => None,
    };
    match found {
        Some(req) => (StatusCode::OK, Json(req)),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": format!("Input request '{}' not found or expired", request_id)}))),
    }
}

/// Submit a response to a pending input request (resumes the workflow)
async fn submit_input_handler(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(request_id): axum::extract::Path<String>,
    principal: Option<Extension<Principal>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    // An `authz` request is an authorization decision, so answering one is too.
    // Previously any caller holding a request id could answer any pending
    // request, unauthenticated — which for approvals would mean granting an
    // agent a permission on someone else's behalf. The request names the
    // principal entitled to answer it; anyone else is told it does not exist,
    // so ids cannot be probed.
    let pending = flowr_ce_agents::input_manager().get_pending(&request_id).await;
    // A durable approval: only its approver may answer; the answer is
    // journaled and wakes the run, wherever it runs.
    if pending.is_none() {
        if let Some(req) = durable_approvals(state.storage.as_ref()).await.into_iter().find(|r| r["id"] == request_id) {
            let caller = principal.as_ref().map(|Extension(p)| p.id().to_string());
            let ok = match &principal {
                Some(Extension(p)) => crate::approval::may_answer(state.storage.as_ref(), p, &req).await,
                None => false,
            };
            if !ok {
                warn!(request_id = %request_id, "rejected approval answer from a principal that is not the approver");
                return (StatusCode::NOT_FOUND, Json(json!({"error": "input request not found"}))).into_response();
            }
            let engine = state.storage.engine().expect("listed by the engine");
            let answer = answer_note(&body);
            return match engine.decide_approval(&request_id, body, caller.as_deref().unwrap_or_default()).await {
                Ok(true) => {
                    if let Some(Extension(p)) = &principal {
                        flowr_policy::audit::event(p, "approval:answer", "Approval", &request_id,
                            req.pointer("/context/namespace").and_then(|v| v.as_str()), None, None, Some(&answer));
                    }
                    info!(request_id = %request_id, "approval answered; the run resumes");
                    Json(json!({"submitted": true, "request_id": request_id})).into_response()
                }
                Ok(false) => (StatusCode::NOT_FOUND, Json(json!({"error": "input request not found"}))).into_response(),
                Err(e) => Json(json!({"error": e.to_string(), "request_id": request_id})).into_response(),
            };
        }
    }
    if let Some(req) = &pending {
        if req.request_type == "authz" {
            let as_json = json!({ "context": req.context.clone().unwrap_or(Value::Null) });
            let ok = match &principal {
                Some(Extension(p)) => crate::approval::may_answer(state.storage.as_ref(), p, &as_json).await,
                None => false,
            };
            match ok {
                true => {}
                false => {
                    warn!(request_id = %request_id,
                          "rejected approval answer from a principal that is not the approver");
                    return (StatusCode::NOT_FOUND,
                        Json(json!({"error": "input request not found"}))).into_response();
                }
            }
        }
    }
    let responded_by = principal.as_ref().map(|Extension(p)| p.id().to_string());
    let answer = answer_note(&body);
    let project = pending.as_ref().and_then(|r| r.context.as_ref()).and_then(|c| c.get("namespace")).and_then(|v| v.as_str()).map(str::to_string);
    let kind = pending.as_ref().map(|r| r.request_type.clone()).unwrap_or_default();

    let response = flowr_ce_agents::InputResponse {
        request_id: request_id.clone(),
        data: body,
        responded_at: chrono::Utc::now().to_rfc3339(),
        responded_by,
    };

    match flowr_ce_agents::input_manager().submit_response(response).await {
        Ok(()) => {
            if let Some(Extension(p)) = &principal {
                let action = if kind == "authz" { "approval:answer" } else { "input:answer" };
                flowr_policy::audit::event(p, action, "Approval", &request_id, project.as_deref(), None, None, Some(&answer));
            }
            info!(request_id = %request_id, "Human input submitted, workflow resumed");
            Json(json!({"submitted": true, "request_id": request_id})).into_response()
        }
        Err(e) => {
            Json(json!({"error": e.to_string(), "request_id": request_id})).into_response()
        }
    }
}

/// What an approval answer said, for the decision log (AUD-3): the decision
/// fields, never free text the approver typed beyond 200 characters.
fn answer_note(body: &Value) -> String {
    let pick = ["allow", "approved", "decision", "approve", "scope", "action", "reason"];
    let parts: Vec<String> = pick.iter().filter_map(|k| body.get(*k).map(|v| format!("{k}={}", v))).collect();
    let s = if parts.is_empty() { body.to_string() } else { parts.join(" ") };
    s.chars().take(200).collect()
}

// --- Webhook handler ---

async fn webhook_handler(
    State(state): State<Arc<AppState>>,
    path: Option<axum::extract::Path<String>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    // Attached by the auth middleware when the webhook carried a valid token
    // (opportunistic auth on the public /webhook path). Absent for external webhooks.
    principal: Option<axum::Extension<flowr_policy::Principal>>,
    headers: axum::http::HeaderMap,
    raw: axum::body::Bytes,
) -> impl IntoResponse {
    let body: Value = if raw.iter().all(|b| b.is_ascii_whitespace()) {
        json!({})
    } else {
        match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("the body is not JSON: {e}")}))).into_response(),
        }
    };
    // Prefer the catch-all path segment (/webhook/agent/x/chat), then ?path=, then body._trigger_path.
    let trigger_path = path
        .map(|p| if p.0.starts_with('/') { p.0.clone() } else { format!("/{}", p.0) })
        .or_else(|| params.get("path").cloned())
        .or_else(|| body.get("_trigger_path").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| "/webhook".to_string());
    info!(path = %trigger_path, "Webhook received");

    // The trigger set as it is now, not as this FlowR last loaded it: a trigger
    // created or changed on another FlowR fires here at once (reading through the
    // store reloads the shared set; a single-node store just answers).
    if let Err(e) = state.storage.triggers().list(None).await {
        warn!(error = %e, "webhook: trigger reload failed; matching the last loaded set");
    }

    let agent_delivered: Vec<String> = Vec::new();

    let trigger_adapter = TriggerAgentAdapter;
    let trigger_wf_adapter = TriggerWorkflowAdapter {
        principal: principal.map(|axum::Extension(p)| p),
        blocked: Default::default(),
    };
    // Who may fire a trigger: a signed-in caller (a valid token reached here as
    // a Principal), or a request signed with the trigger's secret. Anyone else
    // is refused, whatever the trigger.
    let signed_in = trigger_wf_adapter.principal.is_some();
    let signature = webhook_signature(&headers);
    let admit = move |t: &flowr_ce_agents::Trigger| {
        signed_in || t.webhook_secret().zip(signature.as_deref()).is_some_and(|(secret, sig)| webhook_signature_ok(secret, &raw, sig))
    };
    let (trigger_results, refused) = flowr_ce_agents::trigger_manager().deliver_webhook(
        &trigger_path, body, &admit, &trigger_adapter, &trigger_wf_adapter
    ).await;

    if trigger_results.is_empty() && refused > 0 {
        warn!(path = %trigger_path, "webhook refused: no token and no valid signature");
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized",
            "message": "Sign the body with the trigger's secret (X-A3T-Signature: sha256=<hex HMAC-SHA256>) or send a token."}))).into_response();
    }

    // No trigger listens on this path (none was made, or it was deleted): 404,
    // never a 200 that says nothing was delivered.
    if trigger_results.is_empty() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found", "message": "No trigger listens on this path.", "path": trigger_path}))).into_response();
    }

    let mut total: Vec<String> = agent_delivered;
    for r in &trigger_results {
        total.extend(r.delivered_to.iter().cloned());
    }

    // Everything this path feeds is paused: answer with the paused response, so a
    // caller can tell "paused" from "delivered" (and from "no such trigger").
    let blocked = trigger_wf_adapter.blocked.into_inner().unwrap_or_default();
    if total.is_empty() {
        if let Some(b) = blocked.first() {
            let status = StatusCode::from_u16(b.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            let body = if b.status == 404 {
                json!({"error": "not found", "path": trigger_path})
            } else {
                json!({"error": "paused", "message": b.message, "path": trigger_path})
            };
            return (status, Json(body)).into_response();
        }
    }
    // The runs it started, to follow; and what failed (a mapping error, a target
    // that refused), named by trigger, so a caller sees why nothing ran.
    let executions: Vec<Value> = trigger_results.iter()
        .flat_map(|r| r.executions.iter().map(move |e| json!({"trigger": r.trigger_name, "target": e.target, "instance_id": e.instance_id})))
        .collect();
    let failed: Vec<Value> = trigger_results.iter()
        .flat_map(|r| r.failed.iter().map(move |f| json!({"trigger": r.trigger_name, "error": f})))
        .collect();
    let paused: Vec<String> = blocked.iter().map(|b| b.deployment.clone()).collect();
    if total.is_empty() && !failed.is_empty() {
        return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"error": "nothing delivered", "failed": failed,
            "path": trigger_path, "paused": paused}))).into_response();
    }
    Json(json!({"delivered": total.len(), "targets": total, "executions": executions, "failed": failed,
                "path": trigger_path, "paused": paused})).into_response()
}

/// The request's body signature: `X-A3T-Signature`, or GitHub's
/// `X-Hub-Signature-256` (same form: `sha256=<hex>`).
fn webhook_signature(headers: &axum::http::HeaderMap) -> Option<String> {
    ["x-a3t-signature", "x-hub-signature-256"].iter()
        .find_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()))
        .map(|v| v.trim().to_string())
}

/// Does `sig` (`sha256=<hex>`) sign `body` with `secret`? Compared in constant time.
fn webhook_signature_ok(secret: &str, body: &[u8], sig: &str) -> bool {
    use hmac::{Hmac, Mac};
    let Some(want) = sig.strip_prefix("sha256=").and_then(|h| hex::decode(h).ok()) else { return false };
    let Ok(mut mac) = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()) else { return false };
    mac.update(body);
    mac.verify_slice(&want).is_ok()
}

// --- Trigger handlers ---

/// Check a trigger mapping before it is used (dev time): run `expr` over each
/// sample body exactly as delivery would — the same event, the same engine, the
/// same shaping — and, for a flow's input, validate each result against the
/// flow's `input.schema`. Nothing runs and nothing is stored.
///
/// Body: `{ expr, samples: [body…], field?: input|message|conversation,
///          target?: "ns/flow", trigger?, source?, message? }`
async fn mapping_check_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let expr = body.get("expr").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let samples = body.get("samples").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if expr.is_empty() || samples.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "expr and at least one sample are needed"}))).into_response();
    }
    let field = body.get("field").and_then(|v| v.as_str()).unwrap_or("input").to_string();
    let trigger = body.get("trigger").and_then(|v| v.as_str()).unwrap_or("trigger");
    let source = body.get("source").and_then(|v| v.as_str()).unwrap_or("webhook");
    let message = body.get("message").and_then(|v| v.as_str());

    // The flow's input schema, when the target is a flow that declares one.
    let mut schema: Option<Value> = None;
    let mut schema_note: Option<String> = None;
    if field == "input" {
        if let Some((ns, name)) = body.get("target").and_then(|v| v.as_str()).and_then(|t| t.split_once('/')) {
            match state.storage.workflows().get(ns, name).await {
                Ok(rec) => {
                    let doc: Value = serde_yaml::from_str(&rec.raw_yaml).unwrap_or(Value::Null);
                    let s = doc.pointer("/input/schema").cloned();
                    // SWF wraps it as { format, document }; FlowR flows also write it plain.
                    schema = s.map(|s| s.get("document").cloned().unwrap_or(s));
                    if schema.is_none() { schema_note = Some(format!("{ns}/{name} declares no input schema: only the expression is checked")); }
                }
                Err(e) => schema_note = Some(format!("{ns}/{name}: {e}")),
            }
        }
    }
    let validator = match schema.as_ref().map(jsonschema::validator_for) {
        Some(Ok(v)) => Some(v),
        Some(Err(e)) => { schema_note = Some(format!("the flow's input schema is not valid JSON Schema: {e}")); None }
        None => None,
    };

    let adapter = TriggerWorkflowAdapter { principal: None, blocked: Default::default() };
    let results: Vec<Value> = samples.into_iter().map(|sample| {
        let content = message.map(str::to_string).unwrap_or_else(|| sample.to_string());
        let event = flowr_ce_agents::triggers::event_of(trigger, &content, Some(sample), source);
        match flowr_ce_agents::triggers::WorkflowExecutor::map(&adapter, &expr, &event) {
            Err(e) => json!({"ok": false, "error": e.to_string()}),
            Ok(v) => {
                let v = flowr_ce_agents::triggers::shape_for(&field, v);
                let errors: Vec<String> = validator.as_ref()
                    .map(|val| val.iter_errors(&v).map(|e| {
                        let at = e.instance_path.to_string();
                        if at.is_empty() { e.to_string() } else { format!("{at}: {e}") }
                    }).collect())
                    .unwrap_or_default();
                json!({"ok": errors.is_empty(), "value": v, "schema_errors": errors})
            }
        }
    }).collect();
    let all_ok = results.iter().all(|r| r["ok"].as_bool() == Some(true));
    Json(json!({"all_ok": all_ok, "results": results, "schema": schema, "schema_note": schema_note})).into_response()
}

/// The REST trigger and template routes drive FlowR's in-process managers, which
/// know nothing of projects: the console and MCP use the project-checked trigger
/// and template tools instead. So these routes are platform administration: a
/// SuperAdmin or the runtime itself, whenever access is enforced.
fn platform_admin_only(principal: &Option<axum::extract::Extension<flowr_policy::Principal>>) -> Option<axum::response::Response> {
    if !flowr_policy::namespace::namespace_guard().enforcing() {
        return None;
    }
    match principal {
        Some(axum::extract::Extension(p))
            if matches!(p, flowr_policy::Principal::Service { .. }) || flowr_policy::namespace::is_superadmin(p) => None,
        _ => Some((StatusCode::FORBIDDEN, Json(json!({"error": "This route is platform administration (SuperAdmin). Use the project's triggers and templates instead."}))).into_response()),
    }
}

type MaybePrincipal = Option<axum::extract::Extension<flowr_policy::Principal>>;

async fn list_triggers_handler(principal: MaybePrincipal) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let triggers: Vec<Value> = flowr_ce_agents::trigger_manager().list().await.into_iter()
        .map(|t| flowr_mcp_core::tools::redact_trigger(json!(t))).collect();
    Json(json!({ "triggers": triggers, "count": triggers.len() })).into_response()
}

async fn create_trigger_handler(principal: MaybePrincipal, Json(body): Json<Value>) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let trigger: flowr_ce_agents::Trigger = match serde_json::from_value(body) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("Invalid trigger: {}", e)}))).into_response(),
    };
    let name = trigger.name.clone();
    match flowr_ce_agents::trigger_manager().create(trigger).await {
        Ok(id) => { persist_triggers().await; (StatusCode::CREATED, Json(json!({"id": id, "name": name, "created": true}))).into_response() }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn get_trigger_handler(principal: MaybePrincipal, axum::extract::Path(id): axum::extract::Path<String>) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    match flowr_ce_agents::trigger_manager().get(&id).await {
        Some(t) => (StatusCode::OK, Json(flowr_mcp_core::tools::redact_trigger(json!(t)))).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": format!("Trigger '{}' not found", id)}))).into_response(),
    }
}

async fn delete_trigger_handler(principal: MaybePrincipal, axum::extract::Path(id): axum::extract::Path<String>) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    match flowr_ce_agents::trigger_manager().delete(&id).await {
        Ok(()) => { persist_triggers().await; Json(json!({"deleted": true, "id": id})).into_response() }
        Err(e) => Json(json!({"error": e.to_string()})).into_response(),
    }
}

async fn enable_trigger_handler(principal: MaybePrincipal, axum::extract::Path(id): axum::extract::Path<String>) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    match flowr_ce_agents::trigger_manager().enable(&id).await {
        Ok(()) => { persist_triggers().await; Json(json!({"enabled": true, "id": id})).into_response() }
        Err(e) => Json(json!({"error": e.to_string()})).into_response(),
    }
}

async fn pause_trigger_handler(principal: MaybePrincipal, axum::extract::Path(id): axum::extract::Path<String>) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    match flowr_ce_agents::trigger_manager().pause(&id).await {
        Ok(()) => { persist_triggers().await; Json(json!({"paused": true, "id": id})).into_response() }
        Err(e) => Json(json!({"error": e.to_string()})).into_response(),
    }
}

async fn attach_trigger_handler(
    principal: MaybePrincipal,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(target): Json<flowr_ce_agents::TriggerTarget>,
) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    match flowr_ce_agents::trigger_manager().attach(&id, target).await {
        Ok(()) => { persist_triggers().await; Json(json!({"attached": true, "trigger_id": id})).into_response() }
        Err(e) => Json(json!({"error": e.to_string()})).into_response(),
    }
}

async fn detach_trigger_handler(
    principal: MaybePrincipal,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let target_id = body.get("target_id").and_then(|v| v.as_str()).unwrap_or("");
    match flowr_ce_agents::trigger_manager().detach(&id, target_id).await {
        Ok(()) => { persist_triggers().await; Json(json!({"detached": true, "trigger_id": id})).into_response() }
        Err(e) => Json(json!({"error": e.to_string()})).into_response(),
    }
}

// --- Trigger adapters ---

struct TriggerAgentAdapter;

#[async_trait::async_trait]
impl flowr_ce_agents::triggers::AgentMessageSender for TriggerAgentAdapter {
    async fn send_to_agent(&self, agent_id: &str, content: &str, context: Option<Value>, source: &str) -> anyhow::Result<String> {
        let _ = (agent_id, content, context, source);
        anyhow::bail!("Agent inbox not available. Use workflow triggers instead.")
    }
}

struct TriggerWorkflowAdapter {
    /// The authenticated caller, when the webhook carried a valid token (e.g. the
    /// console chat). `None` for external, unauthenticated webhooks.
    principal: Option<flowr_policy::Principal>,
    /// Targets refused because they (or their runtime) are paused. The webhook
    /// answers with their paused response when nothing else was delivered.
    blocked: std::sync::Mutex<Vec<ops::Blocked>>,
}

#[async_trait::async_trait]
impl flowr_ce_agents::triggers::WorkflowExecutor for TriggerWorkflowAdapter {
    /// A target's jq expression over the trigger's event (input mapping, an
    /// agent's message or conversation), with FlowR's expression engine.
    fn map(&self, expr: &str, event: &Value) -> anyhow::Result<Value> {
        static ENGINE: std::sync::OnceLock<flowr_expr::ExpressionEngine> = std::sync::OnceLock::new();
        ENGINE.get_or_init(flowr_expr::ExpressionEngine::new)
            .eval(event, expr, &flowr_expr::Scope::new())
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn execute_workflow(&self, namespace: &str, name: &str, input: Value) -> anyhow::Result<String> {
        self.start(None, namespace, name, input).await
    }

    async fn execute_workflow_for(&self, trigger_id: &str, trigger_name: &str, namespace: &str, name: &str, input: Value) -> anyhow::Result<String> {
        self.start(Some((trigger_id, trigger_name)), namespace, name, input).await
    }
}

impl TriggerWorkflowAdapter {
    /// Start `namespace/name` for a trigger's event; `trigger` (id, name), when
    /// known, is recorded on the run as what started it (`trigger:<id>`; a cron
    /// tick stays `cron:<id>`).
    async fn start(&self, trigger: Option<(&str, &str)>, namespace: &str, name: &str, input: Value) -> anyhow::Result<String> {
        let storage = GLOBAL_STORAGE.get()
            .ok_or_else(|| anyhow::anyhow!("Storage not initialized"))?;
        // Checked here, before anything is spawned, so the caller gets the paused
        // response instead of a 200 for a run that would be refused anyway. Cron
        // ticks land here too: a paused target is skipped, not queued.
        let flow_ref = format!("{namespace}/{name}");
        let agent = input.get("session_id").and_then(|v| v.as_str()).and_then(ops::agent_of_session);
        if let Err(b) = ops::admit(storage.as_ref(), Some(&flow_ref), agent).await {
            info!(target = %flow_ref, reason = %b, "trigger skipped (paused)");
            self.blocked.lock().unwrap().push(b.clone());
            anyhow::bail!("{}", b);
        }
        // AC-18: a trigger's run counts against the org's quota like any other.
        if let Err(e) = flowr_mcp_core::flow_base::admit(namespace).await {
            info!(target = %flow_ref, reason = %e, "trigger skipped (org quota)");
            anyhow::bail!("{e}");
        }
        let instance_id = Uuid::now_v7();
        let request = flowr_types::ExecutionRequest {
            instance_id,
            namespace: namespace.to_string(),
            name: name.to_string(),
            version: None,
            input,
            durability: None,
            requested_at: chrono::Utc::now(),
            caller: Some(trigger.map(|(_, n)| format!("trigger {n}")).unwrap_or_else(|| "trigger".to_string())),
            // Run on behalf of the authenticated caller when present (so an agent
            // in the flow gets `on_behalf_of` and its policy-gated tool calls are
            // permitted). External webhooks with no token run as the trigger
            // Service, gated by the Service-tier baseline permits.
            principal: Some(
                self.principal
                    .clone()
                    .unwrap_or_else(|| flowr_policy::Principal::service("trigger")),
            ),
        };
        let storage_clone = storage.clone();
        let n = name.to_string();
        let reply = request.input.get("_reply_topic").and_then(|t| t.as_str()).map(String::from)
            .zip(request.input.get("_adb_resource").and_then(|r| r.as_str()).map(String::from));
        let input = request.input.clone();
        // Engine mode: the run is durable from here and the engine worker runs
        // it; a reply waits for its outcome.
        let engine = storage.engine();
        if let Some(engine) = &engine {
            let mut run = flowr_ce_storage::engine_adapters::new_run(&request);
            // What started it: the trigger, by id (the console links it by that).
            if let Some((id, _)) = trigger {
                run.trigger = format!("trigger:{id}");
            }
            // A trigger that names its firing (`_dedupe`: a mapped input, an agent
            // target) gets that as the run's dedupe key.
            if let Some(key) = request.input.get("_dedupe").and_then(|v| v.as_str()) {
                run.dedupe_key = Some(key.to_string());
                run.trigger = key.split(':').take(2).collect::<Vec<_>>().join(":");
            }
            // One run per cron tick and target, however often the tick is delivered.
            else if request.input.get("trigger").and_then(|t| t.as_str()) == Some("cron") {
                if let (Some(id), Some(minute)) = (
                    request.input.get("trigger_id").and_then(|v| v.as_str()),
                    request.input.get("minute").and_then(|v| v.as_str()),
                ) {
                    run.dedupe_key = Some(format!("cron:{id}:{namespace}/{name}:{minute}"));
                    run.trigger = format!("cron:{id}");
                }
            }
            // One run per topic message and target, however many FlowRs read the
            // topic (the offset is ADB's log offset: the same for every reader).
            if let (Some(topic), Some(offset)) = (
                request.input.get("_topic").and_then(|v| v.as_str()),
                request.input.get("_offset").and_then(|v| v.as_u64()),
            ) {
                run.dedupe_key = Some(format!("topic:{topic}:{offset}:{namespace}/{name}"));
                run.trigger = format!("topic:{topic}");
            }
            // One run per event and target, however often the event is sent.
            if let (Some(_), Some(id), Some(kind)) = (
                request.input.get("specversion"),
                request.input.get("id").and_then(|v| v.as_str()),
                request.input.get("type").and_then(|v| v.as_str()),
            ) {
                run.dedupe_key = Some(format!("event:{id}:{namespace}/{name}"));
                run.trigger = format!("event:{kind}");
            }
            let task = flowr_storage::engine::NewTask::start(&run);
            let (id, outcome) = engine.start(run, task).await.map_err(|e| anyhow::anyhow!("{}", e))?;
            if matches!(outcome, flowr_storage::engine::EnqueueOutcome::Existing(_)) {
                info!(target = %flow_ref, run = %id, "trigger already delivered; not starting it again");
                return Ok(id.to_string());
            }
        }
        tokio::spawn(async move {
            let result = match engine {
                Some(engine) => {
                    if reply.is_none() {
                        return;
                    }
                    await_outcome(storage_clone.as_ref(), engine.as_ref(), instance_id).await
                }
                None => execute_workflow(storage_clone.clone(), &swf_runtime::handlers::call_http::shared_client(), request).await,
            };
            match &result {
                Ok(state) => info!(workflow = %n, instance_id = %instance_id, status = ?state.status, "Trigger workflow completed"),
                Err(e) => warn!(workflow = %n, error = %e, "Trigger workflow failed"),
            }
            if let Some((topic, resource)) = reply {
                let id = instance_id.to_string();
                let fields = match &result {
                    Ok(state) => topic_triggers::reply_fields(&input, &id, Ok(state)),
                    Err(e) => topic_triggers::reply_fields(&input, &id, Err(&e.to_string())),
                };
                if let Err(e) = topic_triggers::publish(storage_clone.as_ref(), &resource, &topic, fields).await {
                    warn!(workflow = %n, topic = %topic, error = %e, "reply not published");
                }
            }
        });
        Ok(instance_id.to_string())
    }
}

/// Wait for an engine run to finish and return its record.
async fn await_outcome(
    storage: &dyn StorageBackend,
    engine: &dyn flowr_storage::engine::EngineStore,
    run: Uuid,
) -> anyhow::Result<ExecutionState> {
    let mut news = engine.subscribe(&flowr_storage::engine::run_topic(run));
    loop {
        if let Some(state) = storage.executions().get(run).await.map_err(|e| anyhow::anyhow!("{}", e))? {
            if !matches!(state.status, ExecutionStatus::Queued | ExecutionStatus::Running | ExecutionStatus::Suspended) {
                return Ok(state);
            }
        }
        // Read the run again only when its phase changed (or every 2 s): each step's
        // progress notice (`seq`) re-read it before, for nothing.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match tokio::time::timeout_at(deadline, futures::StreamExt::next(&mut news)).await {
                Ok(Some(msg)) if msg.get("phase").is_none() => continue,
                _ => break,
            }
        }
    }
}

// --- Template handlers ---

async fn list_templates_handler(
    principal: MaybePrincipal,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let ns = params.get("namespace").map(|s| s.as_str());
    let templates = flowr_ce_agents::template_manager().list(ns).await;
    Json(json!({ "templates": templates, "count": templates.len() })).into_response()
}

async fn create_template_handler(principal: MaybePrincipal, Json(body): Json<Value>) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let template: flowr_ce_agents::AgentTemplate = match serde_json::from_value(body) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("Invalid template: {}", e)}))).into_response(),
    };
    let name = template.name.clone();
    match flowr_ce_agents::template_manager().create(template).await {
        Ok(v) => (StatusCode::CREATED, Json(json!({"name": name, "version": v, "created": true}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn get_template_handler(
    principal: MaybePrincipal,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let ns = params.get("namespace").map(|s| s.as_str()).unwrap_or("default");
    match flowr_ce_agents::template_manager().get_active(ns, &name).await {
        Some(t) => (StatusCode::OK, Json(json!(t))).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": format!("Template '{}' not found", name)}))).into_response(),
    }
}

async fn get_template_version_handler(
    principal: MaybePrincipal,
    axum::extract::Path((name, version)): axum::extract::Path<(String, String)>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let ns = params.get("namespace").map(|s| s.as_str()).unwrap_or("default");
    match flowr_ce_agents::template_manager().get(ns, &name, &version).await {
        Some(t) => (StatusCode::OK, Json(json!(t))).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": format!("Template '{}:{}' not found", name, version)}))).into_response(),
    }
}

async fn activate_template_handler(
    principal: MaybePrincipal,
    axum::extract::Path((name, version)): axum::extract::Path<(String, String)>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let ns = params.get("namespace").map(|s| s.as_str()).unwrap_or("default");
    match flowr_ce_agents::template_manager().activate(ns, &name, &version).await {
        Ok(()) => Json(json!({"activated": true, "name": name, "version": version})).into_response(),
        Err(e) => Json(json!({"error": e.to_string()})).into_response(),
    }
}

async fn delete_template_handler(
    principal: MaybePrincipal,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Some(r) = platform_admin_only(&principal) { return r; }
    let ns = params.get("namespace").map(|s| s.as_str()).unwrap_or("default");
    match flowr_ce_agents::template_manager().delete_all(ns, &name).await {
        Ok(count) => Json(json!({"deleted": true, "name": name, "versions_removed": count})).into_response(),
        Err(e) => Json(json!({"error": e.to_string()})).into_response(),
    }
}

// --- SSE/MCP handlers ---
// These are complex — include from the existing main.rs logic

use std::convert::Infallible;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

/// `GET /sse` — an MCP client's reply stream. The connection gets its own
/// channel, registered to the caller ([`mcp_stream`]); it carries only the
/// replies that caller posts for it.
async fn sse_handler(
    principal: Option<Extension<Principal>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let conn = mcp_stream::open(caller(principal).id());
    info!(connection = %conn.id, "SSE client connected");

    let init_event = Event::default()
        .event("endpoint")
        .data(format!("/sse?session_id={}", conn.id));
    // The stream owns the connection: when the client goes away it is dropped
    // and unregistered.
    let replies = stream::unfold(conn, |mut conn| async move {
        let msg = conn.rx.recv().await?;
        Some((Ok(Event::default().event("message").data(msg)), conn))
    });

    Sse::new(stream::once(async { Ok(init_event) }).chain(replies))
        .keep_alive(axum::response::sse::KeepAlive::new().interval(std::time::Duration::from_secs(15)))
}

/// May `principal` follow this conversation's live tokens? An existing session:
/// its owner, or InfoSec (who may read transcripts). A session with no row yet
/// is claimed for the caller with an owner-only row, so nobody else can attach
/// to it or continue it (the agent turn checks the owner too).
async fn own_or_claim_session(state: &Arc<AppState>, principal: &Principal, session_id: &str) -> Result<(), axum::response::Response> {
    let not_found = || (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
    let busy = || (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "try again in a moment"}))).into_response();
    let skey = crate::handlers::call_agent::session_key(session_id);
    match state.storage.state().get(&skey).await {
        Ok(Some(row)) => {
            let owner = row.get("owner").and_then(|v| v.as_str()).filter(|o| !o.is_empty());
            if owner.is_some() && !session_policy_allows(principal, flowr_policy::actions::session_read(), session_id, owner).await {
                // 404, not 403: that the session exists is itself somebody else's.
                return Err(not_found());
            }
            Ok(())
        }
        Ok(None) => {
            let claim = json!({ "owner": principal.id(), "owner_kind": principal.kind(), "messages": [],
                                "updated_at": chrono::Utc::now().to_rfc3339() });
            state.storage.state().set(&skey, claim, None).await.map_err(|e| {
                warn!(error = %e, "chat: could not claim the session");
                busy()
            })
        }
        Err(e) => {
            warn!(error = %e, "chat: session unreadable");
            Err(busy())
        }
    }
}

/// `GET /chat/stream/:session_id` — a conversation's live tokens, for its owner.
///
/// The console attaches before it sends a new conversation's first message, so a
/// session with no row yet is claimed here for the caller (an owner-only row);
/// the agent turn then refuses anyone else (call_agent, load_session). An existing
/// session is streamed to its owner — and readable by InfoSec, as transcripts are.
/// It replays anything the client missed (`Last-Event-ID`, or `?after=`) before
/// switching to live chunks, so a reconnect does not lose tokens.
async fn chat_stream_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    key: Option<Extension<crate::agent_keys::KeyScope>>,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    q: axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let not_found = || (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
    if flowr_policy::namespace::namespace_guard().enforcing() {
        let Some(Extension(principal)) = principal else {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "authentication required"}))).into_response();
        };
        if let Some(Extension(k)) = &key {
            if !k.owns_session(&session_id) {
                return not_found();
            }
        }
        if let Err(resp) = own_or_claim_session(&state, &principal, &session_id).await {
            return resp;
        }
    }
    chat_stream_events(&session_id, &q.0, &headers).into_response()
}

fn chat_stream_events(
    session_id: &str,
    q: &std::collections::HashMap<String, String>,
    headers: &axum::http::HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let session_id = session_id.to_string();
    let after: u64 = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .or_else(|| q.get("after").map(|s| s.as_str()))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let (replay, rx) = crate::token_stream::subscribe(&session_id, after);
    info!(session_id = %session_id, after, replayed = replay.len(), "chat stream attached");

    let to_event = |c: crate::token_stream::StreamChunk| {
        Ok(Event::default().id(c.seq.to_string()).event(c.kind).data(c.data))
    };
    let replay_stream = stream::iter(replay.into_iter().map(to_event));
    let live = BroadcastStream::new(rx)
        .filter_map(|r| r.ok())
        .map(move |c| to_event(c));

    // Keep-alive so intermediaries do not drop an idle connection between turns.
    Sse::new(replay_stream.chain(live))
        .keep_alive(axum::response::sse::KeepAlive::new().interval(std::time::Duration::from_secs(15)))
}


/// Ask the policy whether `principal` may act on this session row.
///
/// The decision is Cedar's, not this function's: it only supplies the facts the
/// policy reads — the row's `owner` and whether the caller *is* that owner, which
/// is knowable only here. `baseline.cedar` permits owners for read+delete and adds
/// an InfoSec read exception. In CE (`allow_all`) this is a no-op, so CE keeps its
/// existing behaviour; the ownership *filter* below is independent of policy and
/// applies in both editions.
async fn session_policy_allows(
    principal: &Principal,
    action: flowr_policy::Action,
    session_id: &str,
    owner: Option<&str>,
) -> bool {
    let is_owner = owner.is_some_and(|o| o == principal.id());
    let mut resource = flowr_policy::Resource::new("Session", session_id)
        .with_attr("is_owner", is_owner);
    if let Some(o) = owner {
        resource = resource.with_attr("owner", o);
    }
    let req = flowr_policy::ExecutionRequest {
        principal: principal.clone(),
        action,
        resource,
        context: Default::default(),
        attributes: Default::default(),
        params: serde_json::Value::Null,
    };
    let decision = flowr_policy::policy_hook().check(&req).await.non_interactive();
    // AUD-3: reaching someone else's conversation is logged, allowed or not.
    if !is_owner {
        flowr_policy::audit::record(&req, &decision);
    }
    match decision {
        flowr_policy::PolicyDecision::Allow => true,
        flowr_policy::PolicyDecision::Deny { reason, policy_ids } => {
            info!(session_id, principal = %principal.id(), %reason, ?policy_ids,
                  "session access denied by policy");
            false
        }
        // Reading someone's transcript is not a thing to prompt about mid-request.
        flowr_policy::PolicyDecision::Ask { .. } => false,
    }
}

/// State key for one user's pin set. Derived from the caller, never from input,
/// so one user can neither read nor write another's pins.
fn pins_key(owner: &str) -> String {
    format!("ui:pins:{}", owner)
}

/// `GET /ui/pins` — the caller's pinned items, grouped by kind.
///
/// Shape: `{ "pins": { "chat": ["id", …], "flows": [...], … } }`. A kind with no
/// pins is simply absent.
async fn list_pins_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    let row = state.storage.state().get(&pins_key(principal.id())).await.ok().flatten();
    let pins = row.and_then(|v| v.get("pins").cloned()).unwrap_or_else(|| json!({}));
    Json(json!({ "pins": pins })).into_response()
}

/// `POST /ui/pins` — pin or unpin one item.
///
/// Body: `{ "kind": "chat", "id": "<id>", "pinned": true }`. Idempotent, and
/// returns the whole updated set so the client never has to guess at merge order.
async fn set_pin_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    let (Some(kind), Some(id)) = (
        body.get("kind").and_then(|v| v.as_str()),
        body.get("id").and_then(|v| v.as_str()),
    ) else {
        return (StatusCode::BAD_REQUEST,
            Json(json!({"error": "kind and id are required"}))).into_response();
    };
    let pinned = body.get("pinned").and_then(|v| v.as_bool()).unwrap_or(true);

    let key = pins_key(principal.id());
    let mut pins = state.storage.state().get(&key).await.ok().flatten()
        .and_then(|v| v.get("pins").cloned())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let mut ids: Vec<String> = pins.get(kind).and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    ids.retain(|x| x != id);
    if pinned {
        // Newest pin first, so a UI showing only the top N shows the latest.
        ids.insert(0, id.to_string());
        ids.truncate(PIN_MAX_PER_KIND);
    }
    if ids.is_empty() { pins.remove(kind); } else { pins.insert(kind.to_string(), json!(ids)); }

    // No TTL: a pin is durable until the user removes it.
    if let Err(e) = state.storage.state()
        .set(&key, json!({ "owner": principal.id(), "pins": pins }), None).await {
        error!(error = %e, "failed to save pins");
        return (StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "failed to save pins"}))).into_response();
    }
    Json(json!({ "pins": pins })).into_response()
}

/// Cap per kind, so one user cannot grow the row without bound.
const PIN_MAX_PER_KIND: usize = 50;

/// `GET /chat/sessions` — the signed-in principal's own conversations, newest
/// first. Reads that principal's index only, so one user can never enumerate
/// another's sessions regardless of policy.
async fn list_chat_sessions_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    let sessions = crate::handlers::call_agent::list_owner_sessions(
        state.storage.as_ref(), principal.id()).await;
    Json(json!({ "sessions": sessions, "owner": principal.id() })).into_response()
}

/// `GET /chat/sessions/:session_id` — one transcript, as renderable turns.
///
/// Tool traffic stays server-side: only user/assistant messages with text are
/// returned, matching what the chat renders.
async fn get_chat_session_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    Path(session_id): Path<String>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    let key = crate::handlers::call_agent::session_key(&session_id);
    let Ok(Some(row)) = state.storage.state().get(&key).await else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
    };
    let owner = row.get("owner").and_then(|v| v.as_str());
    if !session_policy_allows(&principal, flowr_policy::actions::session_read(),
                              &session_id, owner).await {
        // 404, not 403: confirming a session exists but is somebody else's is
        // itself a disclosure.
        return (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
    }
    let messages: Vec<Value> = row.get("messages").and_then(|v| v.as_array())
        .map(|msgs| msgs.iter().filter(|m| {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
            let has_text = m.get("content").and_then(|v| v.as_str())
                .is_some_and(|c| !c.trim().is_empty());
            (role == "user" || role == "assistant") && has_text
        }).cloned().collect())
        .unwrap_or_default();
    Json(json!({
        "session_id": session_id,
        "owner": owner,
        "updated_at": row.get("updated_at"),
        "messages": messages,
    })).into_response()
}

/// `GET /chat/sessions/:session_id/permissions` — what was allowed or declined
/// in this conversation.
///
/// Gated by the same owner check as reading the transcript: the answers are as
/// personal as the conversation that produced them.
async fn list_permissions_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    Path(session_id): Path<String>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    if !session_permission_allowed(&state, &principal, &session_id,
                                   flowr_policy::actions::session_read()).await {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
    }
    grants_store::load(state.storage.as_ref(), &session_id).await;
    let all = flowr_policy::grants::list(&session_id);
    Json(json!({ "permissions": all, "count": all.len() })).into_response()
}

/// `POST /chat/sessions/:session_id/permissions/lift` — reopen a refusal.
///
/// Body: `{ "key": "<decision key>" }`.
///
/// This REOPENS the question rather than granting it: the next matching call
/// asks again. Granting outright from here would let a stray click hand out a
/// permission with none of the context the prompt provides.
///
/// There is no agent-facing equivalent, and that is the point — an agent able to
/// lift its own refusals could defeat a sticky denial by lifting and re-asking
/// until the user gave in.
async fn lift_permission_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    // Lifting changes what the agent may do, so it takes the DELETE-tier check,
    // not the read one: an InfoSec reader auditing a transcript must not be able
    // to alter the permissions in it.
    if !session_permission_allowed(&state, &principal, &session_id,
                                   flowr_policy::actions::session_delete()).await {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
    }
    let Some(key) = body.get("key").and_then(|v| v.as_str()) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "key is required"}))).into_response();
    };
    // Forgets either verdict: a grant is as revocable as a refusal is liftable.
    // Both re-open the question rather than flipping it, so a click in a list
    // never silently grants or silently blocks anything.
    grants_store::load(state.storage.as_ref(), &session_id).await;
    let lifted = flowr_policy::grants::forget(&session_id, key);
    Json(json!({
        "lifted": lifted,
        "key": key,
        "note": if lifted {
            "The question is open again — the agent will ask next time it needs this."
        } else {
            "Nothing was recorded for that key."
        },
    }))
    .into_response()
}

/// Shared owner check for the permission endpoints: resolve the session's owner
/// and run the same Cedar gate the transcript routes use.
async fn session_permission_allowed(
    state: &Arc<AppState>,
    principal: &Principal,
    session_id: &str,
    action: flowr_policy::Action,
) -> bool {
    let key = crate::handlers::call_agent::session_key(session_id);
    let row = state.storage.state().get(&key).await.ok().flatten();
    let owner = row.as_ref().and_then(|r| r.get("owner")).and_then(|v| v.as_str());
    session_policy_allows(principal, action, session_id, owner).await
}

/// `DELETE /chat/sessions/:session_id` — drop a conversation and its index entry.
///
/// This is the only thing that removes a transcript: sessions are kept until the
/// user deletes them (there is no TTL), so deletion has to be explicit.
async fn delete_chat_session_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    Path(session_id): Path<String>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    let key = crate::handlers::call_agent::session_key(&session_id);
    let row = state.storage.state().get(&key).await.ok().flatten();
    let owner = row.as_ref().and_then(|r| r.get("owner")).and_then(|v| v.as_str());
    if !session_policy_allows(&principal, flowr_policy::actions::session_delete(),
                              &session_id, owner).await {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
    }
    let _ = state.storage.state().delete(&key).await;
    // Clear the index entry for the row's real owner, so an InfoSec delete does
    // not leave a dangling pointer in somebody else's sidebar.
    let index_owner = owner.unwrap_or_else(|| principal.id()).to_string();
    if let Err(e) = crate::handlers::call_agent::remove_from_session_index(
        state.storage.as_ref(), &index_owner, &session_id).await {
        warn!(error = %e, "failed to prune chat session index");
    }
    // Permissions must not outlive the transcript that justified them. Whatever
    // the user allowed this agent to do, they allowed it in the context of THIS
    // conversation; a deleted conversation leaves no standing consent behind.
    flowr_policy::grants::clear(&session_id);
    crate::token_stream::close(&session_id);
    Json(json!({ "deleted": true, "session_id": session_id })).into_response()
}

/// `POST /chat` — AI SDK **UI Message Stream protocol v1** over SSE.
///
/// Bridges an impedance mismatch: `Chat.sendMessage()` expects one request whose
/// body streams the reply, but an A3T chat turn is a queued *workflow* execution
/// decoupled from the HTTP request. So this enqueues the flow, then streams the
/// agent's live chunks translated into protocol frames.
///
/// Authorization is unchanged and not re-implemented here: the run is enqueued
/// **with the caller's principal**, so `flow:start`, `tool:invoke` and every
/// `mcp:call` are gated by Cedar exactly as they are on the webhook path, with
/// `on_behalf_of` intact. An unauthenticated request is refused rather than
/// falling back to a service identity — defaulting a user-facing chat route to a
/// shared identity is the identity-collapse trap, not a convenience.
async fn chat_ui_stream_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    key: Option<Extension<crate::agent_keys::KeyScope>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let Some(Extension(principal)) = principal else {
        return (StatusCode::UNAUTHORIZED,
            Json(json!({"error": "authentication required"}))).into_response();
    };
    let Some(session_id) = body.get("session_id").and_then(|v| v.as_str()).map(str::to_string) else {
        return (StatusCode::BAD_REQUEST,
            Json(json!({"error": "session_id is required"}))).into_response();
    };
    let message = body.get("message").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // An agent key (crate::agent_keys) reaches its own agent only, through the A3T
    // agent template, with the agent's own settings: no other flow, no overrides.
    let key = key.map(|Extension(k)| k);
    if let Some(k) = &key {
        if !k.owns_session(&session_id) {
            return (StatusCode::FORBIDDEN, Json(json!({
                "error": format!("this key calls agent {} only: use session_id \"{}:<conversation>\"", k.agent_id, k.agent_id),
                "code": "key_scope"}))).into_response();
        }
    }
    let (namespace, name) = match &key {
        Some(_) => ("a3t".to_string(), "tmpl_a3t_agent".to_string()),
        None => (
            body.get("namespace").and_then(|v| v.as_str()).unwrap_or("a3t").to_string(),
            body.get("name").and_then(|v| v.as_str()).unwrap_or("tmpl_a3t_agent").to_string(),
        ),
    };

    // Attach *before* enqueueing so nothing this run emits can be missed, and
    // take a live-only subscription: the ring still holds the previous turn
    // (kept so Last-Event-ID resume works), and replaying it here would re-send
    // the last answer as soon as a second message was sent.
    if flowr_policy::namespace::namespace_guard().enforcing() {
        if let Err(resp) = own_or_claim_session(&state, &principal, &session_id).await {
            return resp;
        }
    }
    let rx = crate::token_stream::subscribe_live(&session_id);
    let replay: Vec<crate::token_stream::StreamChunk> = Vec::new();

    let mut input = json!({ "message": message, "session_id": session_id });
    let passed: &[&str] = if key.is_some() { &["context"] } else { &["llm_resource", "enabled_tools", "mcp_servers", "context", "ui_context"] };
    for k in passed {
        if let Some(v) = body.get(*k) { input[*k] = v.clone(); }
    }
    // AC-6: a chat with an agent on a memory branch (the branch comes with each message).
    let on_branch = match flowr_mcp_core::flow_base::run_principal(&principal, &body) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    };
    if let Err(e) = flowr_mcp_core::flow_base::admit(&namespace).await {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": e, "code": "org_quota"}))).into_response();
    }
    let request = flowr_types::ExecutionRequest::new(&namespace, &name)
        .with_input(input)
        .with_principal(on_branch);
    let instance_id = request.instance_id;
    if let Err(e) = state.storage.queue().enqueue(request).await {
        return (StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("failed to start chat run: {}", e)}))).into_response();
    }
    info!(%instance_id, session_id = %session_id, principal = %principal.id(),
          "chat run started (ui-message-stream)");

    // ── Watchdog: a failed run must end the stream, not hang it ──
    //
    // The SSE ends when a `done` chunk arrives, and the agent publishes that on
    // its way out. A run that dies BEFORE that point — an LLM 429, a denied step,
    // a panic in a nested flow — publishes nothing, so the client sat on a typing
    // indicator forever with no way to know it had failed. Observed live: an
    // upstream provider rate-limit left the chat spinning indefinitely.
    //
    // So watch the execution record and, if it reaches a terminal failure without
    // the stream having closed itself, say so in the conversation and close it.
    // Completion needs no handling here: a run that completes has already sent
    // `done`.
    {
        let storage = state.storage.clone();
        let sid = session_id.clone();
        tokio::spawn(async move {
            // Generous cap: long tool chains are legitimate. This only bounds how
            // long the watchdog itself lives, not the run.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(900);
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
            ticker.tick().await;
            while std::time::Instant::now() < deadline {
                ticker.tick().await;
                let Ok(Some(exec)) = storage.executions().get(instance_id).await else { continue };
                match exec.status {
                    flowr_types::ExecutionStatus::Failed
                    | flowr_types::ExecutionStatus::Cancelled => {
                        let reason = exec.error.unwrap_or_else(|| "the run failed".to_string());
                        warn!(%instance_id, session_id = %sid, %reason, "chat run ended without closing its stream");
                        crate::token_stream::publish(&sid, "token",
                            format!("\n\n**The run stopped.** {reason}"));
                        crate::token_stream::publish(&sid, "done", "");
                        return;
                    }
                    flowr_types::ExecutionStatus::Completed => return,
                    _ => {}
                }
            }
        });
    }

    let sse = Sse::new(ui_message_stream(replay, rx))
        .keep_alive(axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(15)));

    // Exactly the header set ai@6's UI_MESSAGE_STREAM_HEADERS expects.
    ([
        ("x-vercel-ai-ui-message-stream", "v1"),
        ("cache-control", "no-cache"),
        ("connection", "keep-alive"),
    ], sse).into_response()
}

/// Translate hub chunks into UI Message Stream v1 frames.
///
/// One agent iteration maps to a `start-step`/`finish-step` pair, and text is
/// bracketed by `text-start`/`text-end` — a multi-iteration run is several steps
/// in one message, which is what lets the client render tool calls inline.
fn ui_message_stream(
    replay: Vec<crate::token_stream::StreamChunk>,
    rx: tokio::sync::broadcast::Receiver<crate::token_stream::StreamChunk>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    struct St {
        rx: tokio::sync::broadcast::Receiver<crate::token_stream::StreamChunk>,
        replay: std::collections::VecDeque<crate::token_stream::StreamChunk>,
        pending: std::collections::VecDeque<Event>,
        text_open: bool,
        step_open: bool,
        text_id: String,
        finished: bool,
    }

    fn frame(v: Value) -> Event { Event::default().data(v.to_string()) }

    /// End the open text part, if any.
    ///
    /// A text part must never be REOPENED after another kind of part interrupts
    /// it. The client settles the text when a tool call or data part arrives, so
    /// a later delta naming the same id is a delta for a part it no longer has —
    /// "Received text-delta for missing text part". Minting a fresh id per block
    /// was not enough on its own, because `text_open` only cleared at `done`, so
    /// text that resumed AFTER a tool call kept writing into the settled part.
    ///
    /// Closing here makes each contiguous run of text a complete
    /// start → deltas → end triple, which is the invariant the protocol wants.
    fn close_text(st: &mut St) {
        if st.text_open {
            st.pending.push_back(frame(json!({"type":"text-end","id":st.text_id})));
            st.text_open = false;
        }
    }

    fn translate(st: &mut St, c: crate::token_stream::StreamChunk) {
        // Anything that is not more text ends the current text part first.
        if c.kind != "token" {
            close_text(st);
        }
        match c.kind.as_str() {
            "step_start" => {
                if st.step_open { st.pending.push_back(frame(json!({"type":"finish-step"}))); }
                st.pending.push_back(frame(json!({"type":"start-step"})));
                st.step_open = true;
            }
            "token" => {
                if !st.text_open {
                    // A FRESH id per text block. `text_id` used to be minted once
                    // per connection, so a turn that produced text, ended it, then
                    // produced more — an approval pause, a tool result followed by
                    // a second answer — reopened a part the client had already
                    // closed with `text-end`. The AI SDK then rejected the stream
                    // with "Received text-delta for missing text part". Suspending
                    // mid-turn for approval makes a second text block the norm
                    // rather than an edge case.
                    st.text_id = format!("msg_{}", Uuid::now_v7());
                    st.pending.push_back(frame(json!({"type":"text-start","id":st.text_id})));
                    st.text_open = true;
                }
                st.pending.push_back(frame(json!({
                    "type":"text-delta","id":st.text_id,"delta":c.data
                })));
            }
            "tool_input" => {
                if let Ok(v) = serde_json::from_str::<Value>(&c.data) {
                    st.pending.push_back(frame(json!({
                        "type":"tool-input-available",
                        "toolCallId": v.get("toolCallId").cloned().unwrap_or(Value::Null),
                        "toolName": v.get("toolName").cloned().unwrap_or(Value::Null),
                        "input": v.get("input").cloned().unwrap_or(json!({})),
                    })));
                }
            }
            "tool_output" => {
                if let Ok(v) = serde_json::from_str::<Value>(&c.data) {
                    st.pending.push_back(frame(json!({
                        "type":"tool-output-available",
                        "toolCallId": v.get("toolCallId").cloned().unwrap_or(Value::Null),
                        "output": v.get("output").cloned().unwrap_or(Value::Null),
                    })));
                }
            }
            // A permission question, and its answer. Surfaced as data parts so the
            // client renders the approval card and can retire it in place once
            // it is answered — the same DataUIPart path the widgets already use.
            //
            // `transient: false` matters here: the card must survive a reload.
            // A question the agent is still suspended on, lost because the tab
            // refreshed, would leave the run hanging with nothing on screen.
            "authz-request" | "authz-resolved" => {
                if let Ok(v) = serde_json::from_str::<Value>(&c.data) {
                    st.pending.push_back(frame(json!({
                        "type": format!("data-{}", c.kind),
                        "id": v.get("request_id").cloned().unwrap_or(Value::Null),
                        "data": v,
                    })));
                }
            }
            // Generic data part: {"name":"flow","data":{…}} → `data-flow` frame.
            // The AI SDK surfaces these as DataUIPart entries in message.parts,
            // which the client renders as widgets.
            "data" => {
                if let Ok(v) = serde_json::from_str::<Value>(&c.data) {
                    if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
                        st.pending.push_back(frame(json!({
                            "type": format!("data-{}", name),
                            "data": v.get("data").cloned().unwrap_or(Value::Null),
                        })));
                    }
                }
            }
            "done" => {
                // close_text() above has already ended any open text part.
                if st.step_open {
                    st.pending.push_back(frame(json!({"type":"finish-step"})));
                    st.step_open = false;
                }
                st.pending.push_back(frame(json!({"type":"finish"})));
                st.pending.push_back(Event::default().data("[DONE]"));
                st.finished = true;
            }
            "error" => {
                st.pending.push_back(frame(json!({"type":"error","errorText":c.data})));
                st.pending.push_back(Event::default().data("[DONE]"));
                st.finished = true;
            }
            _ => {}
        }
    }

    let mut init = std::collections::VecDeque::new();
    init.push_back(Event::default().data(json!({"type":"start"}).to_string()));

    let st = St {
        rx,
        replay: replay.into_iter().collect(),
        pending: init,
        text_open: false,
        step_open: false,
        text_id: format!("msg_{}", Uuid::now_v7()),
        finished: false,
    };

    stream::unfold(st, |mut st| async move {
        loop {
            if let Some(ev) = st.pending.pop_front() {
                return Some((Ok(ev), st));
            }
            if st.finished { return None; }
            if let Some(c) = st.replay.pop_front() {
                translate(&mut st, c);
                continue;
            }
            match st.rx.recv().await {
                Ok(c) => translate(&mut st, c),
                // Lagged: keep going, the client reconciles from the transcript.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    })
}

async fn sse_message_handler(
    State(state): State<Arc<AppState>>,
    principal: Option<Extension<Principal>>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    Json(request): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    let principal = caller(principal);
    // Only to the caller's own SSE stream (`?session_id=`, from its endpoint
    // event); without one the reply goes back in this response alone. Somebody
    // else's stream is refused before the request runs, and looks like none.
    let sid = q.get("session_id").filter(|s| !s.is_empty()).cloned();
    if let Some(sid) = &sid {
        if mcp_stream::may_post(sid, principal.id()).is_err() {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "session not found"}))).into_response();
        }
    }
    let owner = principal.id().to_string();
    let response = handle_request(&state.storage, principal, request).await;
    if let Some(sid) = sid {
        let response_json = serde_json::to_string(&response).unwrap_or_default();
        if mcp_stream::deliver(&sid, &owner, response_json).await.is_err() {
            info!(connection = %sid, "MCP reply had no stream to go to");
        }
    }
    Json(response).into_response()
}

async fn message_handler(
    State(state): State<Arc<AppState>>,
    // E0.4a: the AuthN middleware inserts the caller's Principal into request
    // extensions. Absent (unauthenticated/internal) → the mcp service identity.
    principal: Option<Extension<Principal>>,
    Json(request): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    let response = handle_request(&state.storage, caller(principal), request).await;
    Json(response)
}

/// AO-2: a tool's metrics label: its name if FlowR lists it, else `other`.
fn tool_label(name: &str) -> String {
    static KNOWN: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    let known = KNOWN.get_or_init(|| get_tools().into_iter().map(|t| t.name).collect());
    if known.contains(name) { name.to_string() } else { "other".to_string() }
}

/// The caller identity for a request: the middleware-supplied Principal, or the
/// mcp service identity when none was authenticated.
fn caller(principal: Option<Extension<Principal>>) -> Principal {
    principal.map(|Extension(p)| p).unwrap_or_else(|| Principal::service("mcp"))
}

async fn handle_request(
    storage: &Arc<dyn StorageBackend>,
    principal: Principal,
    request: JsonRpcRequest,
) -> JsonRpcResponse {
    let id = request.id.clone();
    match request.method.as_str() {
        "initialize" => {
            info!("MCP client connected");
            handle_initialize(id)
        }
        "tools/list" => {
            let tools = get_tools();
            let result = ToolsListResult { tools };
            JsonRpcResponse::success(id, serde_json::to_value(result).unwrap())
        }
        "tools/call" => {
            let params: Option<CallToolParams> = request.params
                .and_then(|p| serde_json::from_value(p).ok());
            match params {
                Some(p) => {
                    let t = flowr_metrics::Timer::start();
                    let name = p.name.clone();
                    // Try agent-specific tools first (need flowr-ce-agents)
                    // Direct MCP call: no approver here, so the dispatcher makes the
                    // target decisions itself (pre_authorized = false).
                    let tool_result = match handle_agent_tool_call(storage, &principal, &p.name, &p.arguments, false).await {
                        Some(result) => result,
                        // Fall through to shared handler — authorize the caller.
                        None => handle_tool_call(storage.as_ref(), &principal, &p.name, p.arguments).await,
                    };
                    // AO-2: one line per tool call, with its name, time and result.
                    let ok = !tool_result.is_error.unwrap_or(false);
                    let label = tool_label(&name);
                    flowr_metrics::observe(&flowr_metrics::get().tool_calls, &flowr_metrics::get().tool_seconds, &[label.as_str()], ok, t.took());
                    if t.took() >= flowr_metrics::slow() {
                        warn!(tool = %label, ms = t.ms(), ok, principal = %principal.id(), "slow tool call");
                    } else {
                        info!(tool = %label, ms = t.ms(), ok, "tool call");
                    }
                    JsonRpcResponse::success(id, serde_json::to_value(tool_result).unwrap())
                }
                None => JsonRpcResponse::error(id, error_codes::INVALID_PARAMS, "Invalid params".to_string()),
            }
        }
        method => {
            warn!("Unknown method method={}", method);
            JsonRpcResponse::error(id, error_codes::METHOD_NOT_FOUND, format!("Unknown method: {}", method))
        }
    }
}

fn handle_initialize(id: Option<Value>) -> JsonRpcResponse {
    let result = InitializeResult {
        protocol_version: "2024-11-05".to_string(),
        capabilities: ServerCapabilities {
            tools: ToolsCapability { list_changed: false },
        },
        server_info: ServerInfo {
            name: "clawdflow".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
    };
    JsonRpcResponse::success(id, serde_json::to_value(result).unwrap())
}

// --- Agent MCP tool handlers ---
// These require flowr-ce-agents (TemplateManager, TriggerManager) and can't
// live in the shared flowr-mcp-core crate.

use flowr_mcp_core::protocol::CallToolResult;

/// Handle agent-specific MCP tools. Returns None if tool name doesn't match.
/// Agent-runtime tools (templates, agents, send_message) live in this layer.
/// `pub(crate)` so the in-process agent loop can offer its own tool calls here
/// too — it dispatches straight to `flowr_mcp_core` and otherwise never reaches
/// this interceptor, which is why the chat agent could not list agents.
pub(crate) async fn handle_agent_tool_call(
    storage: &Arc<dyn StorageBackend>,
    principal: &Principal,
    name: &str,
    arguments: &Option<Value>,
    // True when the caller has ALREADY made the target decision — the agent
    // loop does, because only it can put an approval to a person. Direct MCP
    // calls (`/message`) pass false and are gated here, non-interactively.
    // Without this flag it was either gate-twice (refusing a call the user had
    // just approved) or gate-never (direct MCP could deploy to prod unchecked).
    pre_authorized: bool,
) -> Option<CallToolResult> {
    let args = arguments.clone().unwrap_or(json!({}));

    // Projects: only the namespaces, runtimes and deployments the caller may use.
    if let Some(denied) = crate::access::gate_ce_tool(storage, principal, name, &args).await {
        return Some(denied);
    }

    // ── Target decisions for direct MCP callers ──
    // `flow:deploy` on the Runtime and `resource:create` for a new pool. There is
    // no approver on this path, so an Ask degrades to a denial.
    if !pre_authorized && (name == "deploy_flow" || name == "deploy_agent" || name == "create_runtime") {
        let req = if name == "deploy_agent" {
            let id = args.get("agent_id").and_then(|v| v.as_str()).unwrap_or_default();
            crate::canvas::agent_deploy_request(storage.as_ref(), principal, id, &args)
                .await
                .map(|(req, ..)| req)
        } else if name == "deploy_flow" {
            let ns = args.get("namespace").and_then(|v| v.as_str()).unwrap_or("a3t");
            let flow = args.get("name").and_then(|v| v.as_str()).unwrap_or_default();
            let rt = args.get("runtime").and_then(|v| v.as_str());
            crate::canvas::deploy_request(storage.as_ref(), principal, ns, flow, rt, &args)
                .await
                .map(|(req, ..)| req)
        } else {
            let rt_name = args.get("name").and_then(|v| v.as_str()).unwrap_or_default();
            Some(crate::canvas::runtime_create_request(principal, rt_name, &args))
        };
        if let Some(req) = req {
            let decision = flowr_policy::policy_hook().check(&req).await;
            flowr_policy::audit::record(&req, &decision);
            if let flowr_policy::PolicyDecision::Deny { reason, policy_ids } =
                decision.non_interactive()
            {
                return Some(CallToolResult::error(format!(
                    "denied: {name} — {reason} (policies: {})",
                    policy_ids.join(",")
                )));
            }
        }
    }

    // ── Runtime operations (pause/resume/undeploy, runtime state) ──
    // Gated on the Runtime, like deploy. The agent loop already decided (and may
    // have asked the user); direct MCP callers are decided here, non-interactively.
    if crate::ops::OPS_TOOLS.contains(&name) {
        if !pre_authorized {
            if let Some((req, ..)) = crate::ops::ops_request(principal, name, &args) {
                let decision = flowr_policy::policy_hook().check(&req).await;
                flowr_policy::audit::record(&req, &decision);
                if let flowr_policy::PolicyDecision::Deny { reason, policy_ids } =
                    decision.non_interactive()
                {
                    return Some(CallToolResult::error(format!(
                        "denied: {name} — {reason} (policies: {})",
                        policy_ids.join(",")
                    )));
                }
            }
        }
        return match crate::ops::dispatch(storage.as_ref(), principal.id(), name, &args).await {
            Some(Ok(v)) if name == "list_deployments" => Some(CallToolResult::json(crate::access::filter_overview(principal, v).await)),
            Some(Ok(v)) => Some(CallToolResult::json(v)),
            Some(Err(e)) => Some(CallToolResult::error(e)),
            None => None,
        };
    }

    // E2 #5 Phase C: these agent/flow *authoring* tools are dispatched here and
    // historically bypassed the site-A policy hook entirely. Gate the write
    // operations through the hook so authorization (RBAC — e.g. authoring needs
    // the Admin role) actually applies. Reads (list_/get_) fall through untouched.
    // This path also skips the project gate `call_tool` applies, so a role alone
    // would let an Admin overwrite any flow in any project, `system` included.
    if name == "create_flow" {
        if let Some(denied) = flowr_mcp_core::ns_gate::check(storage.as_ref(), principal, name, &args).await {
            return Some(denied);
        }
    }
    const GATED_WRITES: &[&str] =
        &["create_flow", "create_agent", "create_agent_template", "delete_agent"];
    if GATED_WRITES.contains(&name) {
        let req = flowr_policy::ExecutionRequest {
            principal: principal.clone(),
            action: flowr_policy::actions::mcp_call(),
            resource: flowr_policy::Resource::tool(name),
            attributes: Default::default(),
            context: Default::default(),
            params: args.clone(),
        };
        let decision = flowr_policy::policy_hook().check(&req).await;
        flowr_policy::audit::record(&req, &decision);
        // Authoring writes are an HTTP-dispatched path with no approver attached,
        // so `Ask` fails closed here (`non_interactive`) rather than silently
        // behaving like `Allow`.
        if let flowr_policy::PolicyDecision::Deny { reason, policy_ids } =
            decision.non_interactive()
        {
            return Some(CallToolResult::error(format!(
                "denied: {name} — {reason} (policies: {})",
                policy_ids.join(",")
            )));
        }
    }

    // ── Deployment (canvas) ──
    // These read/write canvas configuration; `deploy_flow` is the only one that
    // acts, and it is gated separately on `flow:deploy` in `call_mcp_tool`,
    // where the session is known and an approval can be put to the user.
    let ns_arg = |d: &str| args.get("namespace").and_then(|v| v.as_str()).unwrap_or(d).to_string();
    match name {
        "list_canvas_presets" => {
            return Some(CallToolResult::json(
                crate::canvas::op_list_presets(storage.as_ref()).await,
            ));
        }
        "list_runtimes" => {
            let runtimes = crate::access::filter_runtimes(principal, crate::canvas::collect_runtimes(storage.as_ref()).await).await;
            return Some(CallToolResult::json(json!({ "count": runtimes.len(), "runtimes": runtimes })));
        }
        "list_pools" => {
            // Which pools have a worker claiming (via the engine gateway, or
            // this process's own) and how much work is queued on each.
            let Some(engine) = storage.engine() else {
                return Some(CallToolResult::error("this server runs without the run store".to_string()));
            };
            let mut names: Vec<String> = crate::access::filter_runtimes(principal, crate::canvas::collect_runtimes(storage.as_ref()).await)
                .await
                .iter()
                .map(|r| r.name.clone())
                .collect();
            names.push(flowr_storage::engine::DEFAULT_POOL.to_string());
            names.extend(engine_remote::live_pools());
            names.extend(engine_worker::worker_pools());
            names.sort();
            names.dedup();
            let own = engine_worker::worker_pools();
            let mut pools = Vec::new();
            for p in names {
                let queued = engine.pending(&p).await.unwrap_or(0);
                pools.push(json!({
                    "pool": p,
                    "live": engine_remote::pool_is_live(&p) || own.contains(&p),
                    "served_here": own.contains(&p),
                    "queued": queued,
                }));
            }
            return Some(CallToolResult::json(json!({ "pools": pools, "gateway": std::env::var("FLOWR_ENGINE_TOKEN").map(|t| !t.is_empty()).unwrap_or(false) })));
        }
        "get_canvas" => {
            let Some(n) = args.get("name").and_then(|v| v.as_str()) else {
                return Some(CallToolResult::error("name is required".to_string()));
            };
            return Some(match crate::canvas::op_get_canvas(storage.as_ref(), &ns_arg("a3t"), n).await {
                Ok(v) => CallToolResult::json(v),
                Err(e) => CallToolResult::error(e),
            });
        }
        "preview_placement" => {
            let Some(n) = args.get("name").and_then(|v| v.as_str()) else {
                return Some(CallToolResult::error("name is required".to_string()));
            };
            let chosen = args.get("runtime").and_then(|v| v.as_str());
            return Some(
                match crate::canvas::compute_placement_with(storage.as_ref(), &ns_arg("a3t"), n, chosen).await {
                    Ok(v) => CallToolResult::json(v),
                    Err(e) => CallToolResult::error(e),
                },
            );
        }
        "update_canvas" => {
            let Some(n) = args.get("name").and_then(|v| v.as_str()) else {
                return Some(CallToolResult::error("name is required".to_string()));
            };
            // Pass the whole argument object: op_update_canvas reads `spec`
            // (editor save, replace) or `patch` (agent edit, merge) from it.
            return Some(
                match crate::canvas::op_update_canvas(storage.as_ref(), &ns_arg("a3t"), n, &args).await {
                    Ok(v) => CallToolResult::json(v),
                    Err(e) => CallToolResult::error(e),
                },
            );
        }
        "create_runtime" => {
            // Authorized in `call_mcp_tool` (resource:create), including any
            // approval. Reaching here means it was allowed.
            let Some(n) = args.get("name").and_then(|v| v.as_str()) else {
                return Some(CallToolResult::error("name is required".to_string()));
            };
            let labels = args.get("labels").and_then(|v| v.as_object()).cloned().unwrap_or_default();
            let url = args.get("url").and_then(|v| v.as_str());
            return Some(
                match crate::canvas::op_create_runtime(storage.as_ref(), &ns_arg("default"), n, &labels, url).await {
                    Ok(v) => CallToolResult::json(v),
                    Err(e) => CallToolResult::error(e),
                },
            );
        }
        "clone_canvas" => {
            let (Some(preset), Some(new_name)) = (
                args.get("preset").and_then(|v| v.as_str()),
                args.get("name").and_then(|v| v.as_str()),
            ) else {
                return Some(CallToolResult::error("preset and name are required".to_string()));
            };
            let pns = args.get("preset_namespace").and_then(|v| v.as_str()).unwrap_or("a3t").to_string();
            let patch = args.get("patch").cloned().unwrap_or_else(|| json!({}));
            return Some(
                match crate::canvas::op_clone_preset(
                    storage.as_ref(), &pns, preset, &ns_arg("a3t"), new_name, &patch,
                )
                .await
                {
                    Ok(v) => CallToolResult::json(v),
                    Err(e) => CallToolResult::error(e),
                },
            );
        }
        "bind_canvas" => {
            let (Some(n), Some(flow)) = (
                args.get("name").and_then(|v| v.as_str()),
                args.get("flow").and_then(|v| v.as_str()),
            ) else {
                return Some(CallToolResult::error("name and flow are required".to_string()));
            };
            return Some(
                match crate::canvas::op_bind_canvas(storage.as_ref(), &ns_arg("a3t"), n, flow).await {
                    Ok(v) => CallToolResult::json(v),
                    Err(e) => CallToolResult::error(e),
                },
            );
        }
        "deploy_agent" => {
            let Some(id) = args.get("agent_id").and_then(|v| v.as_str()).filter(|i| !i.is_empty()) else {
                return Some(CallToolResult::error("agent_id is required".to_string()));
            };
            // Gated above (direct MCP) or in the agent loop (with an approver).
            let body = json!({ "from": args.get("from"), "runtime": args.get("runtime") });
            return Some(
                match crate::canvas::op_deploy_agent(storage.as_ref(), principal.id(), id, &body).await {
                    Ok(v) => CallToolResult::json(v),
                    Err((_, e)) => CallToolResult::error(e.get("error").and_then(|v| v.as_str()).unwrap_or("not deployed").to_string()),
                },
            );
        }
        "deploy_flow" => {
            let Some(n) = args.get("name").and_then(|v| v.as_str()) else {
                return Some(CallToolResult::error("name is required".to_string()));
            };
            // Authorization already happened in `call_mcp_tool` — including any
            // approval the user was asked for. Reaching here means it was allowed.
            return Some(
                match crate::canvas::op_deploy_flow(
                    storage.as_ref(), principal.id(), &ns_arg("a3t"), n, args.get("runtime").and_then(|v| v.as_str()),
                ).await {
                    Ok(v) => CallToolResult::json(v),
                    Err(e) => CallToolResult::error(e),
                },
            );
        }
        _ => {}
    }

    match name {
        // Intercept create_flow to handle CNCF DSL 1.0.3 YAML
        "create_flow" => {
            // Check if this is CNCF format (has document: block)
            let yaml_str = args.get("yaml").and_then(|v| v.as_str());
            let json_val = args.get("json");

            let is_cncf = yaml_str.map(|y| y.contains("document:")).unwrap_or(false)
                || json_val.and_then(|j| j.get("document")).is_some();

            if is_cncf {
                Some(mcp_create_flow_cncf(storage, principal, &args).await)
            } else {
                None // Fall through to legacy create_flow
            }
        }
        "create_agent_template" => Some(mcp_create_agent_template(&args).await),
        "list_agent_templates" => Some(mcp_list_agent_templates(storage, &args).await),
        "get_agent_template" => Some(mcp_get_agent_template(storage, &args).await),
        "create_agent" => Some(mcp_create_agent(storage, principal, &args).await),
        "list_agents" => Some(mcp_list_agents(storage, principal, &args).await),
        "get_agent" => Some(mcp_get_agent(storage, principal, &args).await),
        "delete_agent" => Some(mcp_delete_agent(storage, &args).await),
        "send_message" => Some(mcp_send_message(storage, principal, &args).await),
        "query_resource" => Some(mcp_query_resource(storage, &args).await),
        // Who may erase is checked inside (agent_space::erasure), as for its REST route.
        "forget_memory" => Some(match agent_space::erasure::erase(storage.as_ref(), principal, &args).await {
            Ok(v) => CallToolResult::json(v),
            Err(resp) => {
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap_or_default();
                let v: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                CallToolResult::error(v.get("error").and_then(|e| e.as_str()).map(String::from).unwrap_or_else(|| status.to_string()))
            }
        }),
        _ => None,
    }
}

/// `query_resource` — run a query against a resource from the DB console:
/// `{query, resource, namespace?}`. ADB (`adb`, legacy `clawdb`) resources run AQL
/// over HTTP; records come back as flat rows for the console's table view.
async fn mcp_query_resource(storage: &Arc<dyn StorageBackend>, args: &Value) -> CallToolResult {
    let Some(query) = args.get("query").and_then(|v| v.as_str()).map(str::trim).filter(|q| !q.is_empty()) else {
        return CallToolResult::error("query is required".to_string());
    };
    let Some(name) = args.get("resource").and_then(|v| v.as_str()) else {
        return CallToolResult::error("resource is required".to_string());
    };
    let namespace = args.get("namespace").and_then(|v| v.as_str()).unwrap_or("default");
    let resource = match storage.resources().get(namespace, name).await {
        Ok(r) => r,
        Err(e) => return CallToolResult::error(format!("resource {namespace}/{name} not found: {e}")),
    };
    match resource.type_ref.as_str() {
        "adb" | "clawdb" => {
            let ep = match handlers::call_adb::resolve_adb(storage.as_ref(), &format!("{namespace}/{name}")).await {
                Ok(e) => e,
                Err(e) => return CallToolResult::error(e),
            };
            match handlers::call_adb::adb_query(&ep, query, args.get("variables")).await {
                Ok(result) => CallToolResult::json(handlers::call_adb::result_rows(&result)),
                Err(e) => CallToolResult::error(e),
            }
        }
        other => CallToolResult::error(format!("query_resource does not support '{other}' resources yet")),
    }
}

/// Create a workflow from CNCF DSL 1.0.3 YAML (clawdflow layer interceptor)
async fn mcp_create_flow_cncf(
    storage: &Arc<dyn StorageBackend>,
    principal: &Principal,
    args: &Value,
) -> CallToolResult {
    let yaml_str = if let Some(y) = args.get("yaml").and_then(|v| v.as_str()) {
        y.to_string()
    } else if let Some(json_obj) = args.get("json") {
        serde_yaml::to_string(json_obj).unwrap_or_default()
    } else {
        return CallToolResult::error("Either 'yaml' or 'json' is required".to_string());
    };

    // Parse with swf-parser, store as WorkflowRecord
    let mut record = match flowr_types::WorkflowRecord::from_yaml(&yaml_str) {
        Ok(r) => r,
        Err(e) => return CallToolResult::error(format!("Invalid CNCF SWF YAML: {}", e)),
    };
    // A missing base or an overridden lock is refused when the flow is saved.
    if let Err(e) = flowr_mcp_core::flow_base::load_definition(storage.as_ref(), &record).await {
        return CallToolResult::error(format!("Refused: {e}"));
    }
    // AC-4: released versions don't change, and a new one leaves the others in place.
    if let Err(e) = flowr_mcp_core::flow_base::check_version(storage.as_ref(), &record).await {
        return CallToolResult::error(format!("Refused: {e}"));
    }

    // This path also saves a new version of an existing flow. Ownership must survive that: whoever created the flow
    // stays its owner, or anyone able to save would silently take it over —
    // and with it the authority bounding what the flow's agent may be granted.
    // Only a genuinely new flow takes the current caller as owner.
    let existing_owner = storage
        .workflows()
        .get(record.namespace(), record.name())
        .await
        .ok()
        .and_then(|r| r.metadata.owner.clone());
    record.metadata.owner = existing_owner.or_else(|| Some(principal.id().to_string()));

    let namespace = record.namespace().to_string();
    let name = record.name().to_string();
    let version = record.version().to_string();
    let dsl = record.metadata.dsl.clone().unwrap_or_else(|| "1.0.3".to_string());

    match storage.workflows().register(record).await {
        Ok(_) => {
            info!(namespace = %namespace, name = %name, version = %version, "CNCF workflow created");
            CallToolResult::text(format!(
                "Workflow created successfully!\n\n- Namespace: {}\n- Name: {}\n- Version: {}\n- DSL: {}\n\nUse `execute_flow` to run it.",
                namespace, name, version, dsl
            ))
        }
        Err(e) => CallToolResult::error(format!("Failed to create workflow: {}", e)),
    }
}

async fn mcp_create_agent_template(args: &Value) -> CallToolResult {
    let template: flowr_ce_agents::AgentTemplate = match serde_json::from_value(args.clone()) {
        Ok(t) => t,
        Err(e) => return CallToolResult::error(format!("Invalid template: {}", e)),
    };
    let name = template.name.clone();
    match flowr_ce_agents::template_manager().create(template).await {
        Ok(v) => CallToolResult::json(json!({"name": name, "version": v, "created": true})),
        Err(e) => CallToolResult::error(format!("Failed to create template: {}", e)),
    }
}

async fn mcp_list_agent_templates(storage: &Arc<dyn StorageBackend>, args: &Value) -> CallToolResult {
    // Same story as agents: the console reads `template_registry` through the
    // a3t-templates flow, so the tool reads it too rather than the in-process
    // template manager, which only knows templates registered this run.
    let org = args.get("org_id").and_then(|v| v.as_str()).unwrap_or(DEFAULT_ORG);
    let filter = format!("org_id = {}", crate::handlers::call_lancedb::sql_quote(org));
    match crate::handlers::call_lancedb::query_platform_table(
        storage.as_ref(), "template_registry", Some(filter), 200).await
    {
        Ok(rows) => CallToolResult::json(json!({"templates": rows, "count": rows.len()})),
        Err(e) => CallToolResult::error(format!("Failed to list templates: {}", e)),
    }
}

async fn mcp_get_agent_template(storage: &Arc<dyn StorageBackend>, args: &Value) -> CallToolResult {
    let name = match args.get("name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => return CallToolResult::error("name is required".to_string()),
    };
    let ns = args.get("namespace").and_then(|v| v.as_str()).unwrap_or("default");

    // Registry first — that is what list_agent_templates returns and what the
    // console writes. The in-process manager only knows templates registered in
    // this process, so it stays as a fallback rather than the source of truth.
    let q = crate::handlers::call_lancedb::sql_quote(name);
    // Agents reference their template by id (`tpl-…`), the UI usually by name —
    // accept either so a lookup from an agent resolves.
    if let Ok(rows) = crate::handlers::call_lancedb::query_platform_table(
        storage.as_ref(), "template_registry", Some(format!("id = {q} OR name = {q}")), 1).await {
        if let Some(row) = rows.into_iter().next() {
            return CallToolResult::json(row);
        }
    }

    match flowr_ce_agents::template_manager().resolve(ns, name).await {
        Some(t) => CallToolResult::json(serde_json::to_value(t).unwrap_or(json!({}))),
        None => CallToolResult::error(format!("Template '{}' not found", name)),
    }
}

/// `create_agent` — the same agent the console's Agents › New makes: a record in
/// `agent_configs`, made by `a3t/flow_a3t_agent_control` (action create) as the
/// caller, so its project access and the flow's own policies apply as they do in
/// the console. The template is resolved there: its id (or `ns/id`, `id@version`),
/// at its current version unless one is pinned.
///
/// It creates the agent and nothing else: no resources, no triggers. Its first
/// key is made by the flow, but the secret is not handed back here — a tool
/// result is kept in the conversation and its memory, and a key must not be.
async fn mcp_create_agent(
    storage: &Arc<dyn StorageBackend>,
    principal: &Principal,
    args: &Value,
) -> CallToolResult {
    let input = match create_agent_input(args) {
        Ok(i) => i,
        Err(e) => return CallToolResult::error(e),
    };
    // The tool's own gate (write on the project) is the decision. The control
    // flow's steps are platform machinery (its record writes): run them as the
    // person the agent acts for, with no more than the agent's roles, as the
    // console's Agents › New does — not as the agent, which the baseline keeps
    // from writing data itself (UAT V1).
    let actor = person_for(principal);
    let r = flowr_mcp_core::tools::dispatch_tool_call(
        storage.as_ref(), &actor, "execute_flow",
        Some(json!({ "namespace": "a3t", "name": "flow_a3t_agent_control", "input": input })),
    ).await;
    let text = r.content.iter()
        .map(|c| match c { flowr_mcp_core::protocol::ToolContent::Text { text } => text.as_str() })
        .collect::<Vec<_>>().join("\n");
    if r.is_error == Some(true) {
        let reason = text.split_once("- Error: ").map(|(_, e)| e.trim()).unwrap_or(text.trim());
        return CallToolResult::error(format!("create_agent failed: {reason}"));
    }
    let Some(out) = text.split_once("Output:\n").and_then(|(_, o)| serde_json::from_str::<Value>(o.trim()).ok()) else {
        return CallToolResult::error(format!("create_agent failed: the agent control flow gave no result ({})",
            text.lines().find(|l| l.contains("Status")).unwrap_or("no status").trim()));
    };
    CallToolResult::json(created_agent_result(&out))
}

/// The person an agent acts for, with no more than the agent's own roles (its
/// ceiling already narrowed them); anyone else is themselves.
fn person_for(principal: &Principal) -> Principal {
    match principal {
        Principal::Agent { on_behalf_of: Some(user), roles, memory_branch, session, .. } => Principal::Human {
            user_id: user.clone(), roles: roles.clone(), memory_branch: memory_branch.clone(),
            impersonated_by: None, session: session.clone(),
        },
        p => p.clone(),
    }
}

/// The control flow's input for a `create_agent` call. Only what the tool
/// declares is passed on: `org_id` and the creator come from the flow (the
/// signed-in principal), never from the model.
fn create_agent_input(args: &Value) -> Result<Value, String> {
    let s = |k: &str| args.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty());
    let template = s("template").ok_or("template is required: the template's id from list_agent_templates, e.g. \"tmpl_a3t_agent\"")?;
    let project = s("project").ok_or("project is required: the project the agent belongs to, e.g. \"shop-demo\"")?;
    let name = s("name").ok_or("name is required: the agent's function in a few words, e.g. \"acme_support\"")?;
    let mut input = json!({
        "action": "create",
        "from": { "kind": "template", "id": template },
        "mode": "template",
        "name": name,
        "project": project,
    });
    if let Some(v) = s("version") { input["from"]["version"] = json!(v); }
    if let Some(m) = s("agent_mode") { input["agent_mode"] = json!(m); }
    match args.get("values") {
        None | Some(Value::Null) => {}
        Some(v @ Value::Object(_)) => input["values"] = v.clone(),
        Some(_) => return Err("values must be an object, e.g. {\"system_prompt\": \"…\"}".to_string()),
    }
    Ok(input)
}

/// What `create_agent` answers: the agent (id, project, template and version),
/// its endpoints, and its key without the secret.
fn created_agent_result(out: &Value) -> Value {
    let agent = out.get("agent").cloned().unwrap_or(Value::Null);
    let key = out.get("key").filter(|k| k.is_object()).map(|k| json!({
        "id": k.get("id"), "name": k.get("name"), "prefix": k.get("prefix"),
        "note": "Its first key was made; the secret is not shown in chat. Make a key to copy on the agent's Keys tab.",
    }));
    json!({
        "created": true,
        "id": agent.get("id"),
        "name": agent.get("name"),
        "namespace": agent.get("namespace"),
        "template": agent.get("template_id"),
        "template_version": agent.get("template_version"),
        "status": agent.get("status"),
        "status_meaning": agent_status_meaning(agent.get("status").and_then(|v| v.as_str()).unwrap_or("")),
        "agent": agent,
        "endpoints": out.get("endpoints"),
        "key": key,
    })
}

/// What an agent's status means for whether it answers — the wording of the
/// agent's page (ui agentData.ts), so the chat and the console say the same.
fn agent_status_meaning(status: &str) -> &'static str {
    match status {
        "draft" => "Draft: defined, not deployed. It answers on its endpoint now, through the shared runtime; deploying it gives it a runtime of its own.",
        "active" | "deployed" => "Deployed: it answers on its endpoint from its own runtime.",
        "paused" => "Paused: its deployment is paused, so its endpoint gives the paused response.",
        "blocked" => "Blocked by its owner: it takes no calls until it is unblocked.",
        _ => "",
    }
}

/// Default tenant. The registry rows are scoped by `org_id`, matching what the
/// console passes to the `a3t-agents` CRUD flow.
const DEFAULT_ORG: &str = "org-default";

async fn mcp_list_agents(storage: &Arc<dyn StorageBackend>, principal: &Principal, args: &Value) -> CallToolResult {
    // Reads the SAME table the console's a3t-agents flow reads. This used to scan
    // the state key `agent:registry`, which nothing ever writes, so the tool
    // answered "no agents" while the console listed several.
    let org = args.get("org_id").and_then(|v| v.as_str()).unwrap_or(DEFAULT_ORG);
    let filter = format!("org_id = {}", crate::handlers::call_lancedb::sql_quote(org));
    match crate::handlers::call_lancedb::query_platform_table(
        storage.as_ref(), "agent_configs", Some(filter), 200).await
    {
        Ok(rows) => {
            let rows = crate::access::filter_items(principal, flowr_policy::namespace::ItemKind::Agent, rows).await;
            CallToolResult::json(json!({"agents": rows, "count": rows.len()}))
        }
        Err(e) => CallToolResult::error(format!("Failed to list agents: {}", e)),
    }
}

/// `get_agent` — one agent's record, what its status means, and its activity
/// from its turn log (`a3t_agent_turns`): the figures its Metrics tab shows.
async fn mcp_get_agent(storage: &Arc<dyn StorageBackend>, principal: &Principal, args: &Value) -> CallToolResult {
    let Some(agent_id) = args.get("agent_id").and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()) else {
        return CallToolResult::error("agent_id is required".to_string());
    };
    let q = crate::handlers::call_lancedb::sql_quote(agent_id);
    let rows = match crate::handlers::call_lancedb::query_platform_table(
        storage.as_ref(), "agent_configs", Some(format!("id = {q} OR name = {q}")), 1).await {
        Ok(r) => r,
        Err(e) => return CallToolResult::error(format!("get_agent failed: the agents table could not be read: {e}")),
    };
    let rows = crate::access::filter_items(principal, flowr_policy::namespace::ItemKind::Agent, rows).await;
    let Some(row) = rows.into_iter().next() else {
        return CallToolResult::error(format!("No agent {agent_id} that you can see. list_agents gives the ids."));
    };
    let id = row.get("id").and_then(|v| v.as_str()).unwrap_or(agent_id).to_string();
    let turns = crate::handlers::call_lancedb::query_platform_table(
        storage.as_ref(), "a3t_agent_turns",
        Some(format!("agent_id = {}", crate::handlers::call_lancedb::sql_quote(&id))), 2000).await;
    let activity = match turns {
        Ok(t) => turn_activity(&t, &chrono::Utc::now().format("%Y-%m-%d").to_string()),
        Err(e) => json!({ "error": format!("its turn log could not be read: {e}") }),
    };
    let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
    CallToolResult::json(json!({
        "id": id,
        "name": row.get("name"),
        "namespace": row.get("namespace"),
        "status": status,
        "status_meaning": agent_status_meaning(&status),
        "activity": activity,
        "config": row,
    }))
}

/// An agent's figures from its turn rows — the same count the Metrics tab makes
/// (flow_a3t_agent_control action turns): every turn, the failed ones (an
/// outcome other than answered), today's (UTC), and the latest.
fn turn_activity(turns: &[Value], today: &str) -> Value {
    let at = |t: &Value| t.get("at").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let failed = turns.iter().filter(|t| {
        let o = t.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
        !o.is_empty() && o != "answered" && o != "null"
    }).count();
    let today_n = turns.iter().filter(|t| at(t).starts_with(today)).count();
    let last = turns.iter().max_by_key(|t| at(t));
    json!({
        "source": "its turn log (a3t_agent_turns), as on its Metrics tab",
        "turns": turns.len(),
        "failed": failed,
        "turns_today": today_n,
        "last_turn_at": last.map(at),
        "last_outcome": last.and_then(|t| t.get("outcome")).cloned(),
    })
}

async fn mcp_delete_agent(storage: &Arc<dyn StorageBackend>, args: &Value) -> CallToolResult {
    let agent_id = match args.get("agent_id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => return CallToolResult::error("agent_id is required".to_string()),
    };

    // Delete config + session state
    let had_config = storage.state().delete(&format!("agent:config:{}", agent_id)).await.unwrap_or(false);
    let had_session = storage.state().delete(&format!("agent:session:{}", agent_id)).await.unwrap_or(false);

    // Delete triggers
    let triggers = flowr_ce_agents::trigger_manager().list().await;
    let mut removed = 0;
    for t in &triggers {
        if t.name.starts_with(agent_id) {
            if flowr_ce_agents::trigger_manager().delete(&t.id).await.is_ok() {
                removed += 1;
            }
        }
    }

    if removed > 0 {
        persist_triggers().await;
    }

    // Nothing of it existed: say so, never "deleted". (This is the built-in agent
    // runner's agent; A3T agents are deleted with flow_a3t_agents action delete.)
    if !had_config && !had_session && removed == 0 {
        return CallToolResult::error(format!(
            "No built-in agent '{agent_id}', so nothing was deleted. An A3T agent is deleted with a3t/flow_a3t_agents (action delete, id, org_id)."
        ));
    }

    info!(agent_id = %agent_id, triggers_removed = removed, "Agent deleted");

    CallToolResult::json(json!({
        "agent_id": agent_id,
        "deleted": true,
        "triggers_removed": removed,
    }))
}

async fn mcp_send_message(storage: &Arc<dyn StorageBackend>, principal: &Principal, args: &Value) -> CallToolResult {
    let agent_id = match args.get("agent_id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => return CallToolResult::error("agent_id is required".to_string()),
    };
    let message = match args.get("message").and_then(|v| v.as_str()) {
        Some(m) => m,
        None => return CallToolResult::error("message is required".to_string()),
    };
    let context = args.get("context").cloned();

    // Load agent config to get template defaults
    let agent_config = match storage.state().get(&format!("agent:config:{}", agent_id)).await {
        Ok(Some(cfg)) => cfg.get("config").cloned().unwrap_or(json!({})),
        Ok(None) => {
            // No registered agent — use agent_id as session, execute with defaults
            json!({})
        }
        Err(e) => return CallToolResult::error(format!("Failed to load agent config: {}", e)),
    };

    // Build execution input for the core agent, system/tmpl_system_agent_engine
    let mut template_input = json!({
        "session_id": agent_id,
        "message": message,
    });
    if let Some(ctx) = context {
        // The core agent (system/tmpl_system_agent_engine) reads what the user is
        // looking at as `ui_context`.
        template_input["ui_context"] = ctx;
    }
    template_input["config"] = agent_config;

    // Execute the core agent (system/tmpl_system_agent_engine) as the message sender (E0.4b/E2 #3):
    // the flow runs under the caller's identity, so the agent it spawns acts
    // on-behalf-of a real principal (not ambient) and its tool calls are gated
    // by the template ceiling rather than refused as ambient-agent.
    let on_branch = match flowr_mcp_core::flow_base::run_principal(principal, args) {
        Ok(p) => p,
        Err(e) => return CallToolResult::error(e),
    };
    let request = ExecutionRequest::new("system", "tmpl_system_agent_engine")
        .with_input(template_input)
        .with_principal(on_branch);
    let instance_id = request.instance_id;

    match storage.queue().enqueue(request).await {
        Ok(_) => {
            info!(agent_id = %agent_id, instance_id = %instance_id, "Agent message queued");

            // Wait for execution to complete (poll with timeout)
            let start = std::time::Instant::now();
            let timeout = std::time::Duration::from_secs(60);

            loop {
                if start.elapsed() > timeout {
                    return CallToolResult::json(json!({
                        "agent_id": agent_id,
                        "instance_id": instance_id.to_string(),
                        "status": "timeout",
                        "message": "Agent execution timed out. Use get_execution_status to check."
                    }));
                }

                tokio::time::sleep(std::time::Duration::from_millis(200)).await;

                match storage.executions().get(instance_id).await {
                    Ok(Some(state)) => {
                        match state.status {
                            ExecutionStatus::Completed => {
                                let output = state.output.unwrap_or(json!({}));
                                return CallToolResult::json(json!({
                                    "agent_id": agent_id,
                                    "content": output.get("content").cloned().unwrap_or(json!(null)),
                                    "session_id": output.get("session_id").cloned().unwrap_or(json!(agent_id)),
                                    "tool_calls_made": output.get("tool_calls_made").cloned().unwrap_or(json!(0)),
                                    "iterations": output.get("iterations").cloned().unwrap_or(json!(0)),
                                    "procedural_hit": output.get("procedural_hit").cloned().unwrap_or(json!(false)),
                                }));
                            }
                            ExecutionStatus::Failed => {
                                return CallToolResult::error(format!(
                                    "Agent execution failed: {}",
                                    state.error.unwrap_or_else(|| "unknown error".to_string())
                                ));
                            }
                            _ => continue, // Still running
                        }
                    }
                    Ok(None) | Err(_) => continue,
                }
            }
        }
        Err(e) => CallToolResult::error(format!("Failed to queue agent execution: {}", e)),
    }
}

// --- Stdio server ---

async fn run_stdio_server(storage: Arc<dyn StorageBackend>) -> anyhow::Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let reader = BufReader::new(stdin);
    let mut lines = reader.lines();

    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() { continue; }
        match serde_json::from_str::<JsonRpcRequest>(&line) {
            Ok(request) => {
                // Local stdio channel: no HTTP auth, so the runtime service is
                // the caller identity.
                let response = handle_request(&storage, Principal::service("mcp-stdio"), request).await;
                write_response(&mut stdout, &response).await?;
            }
            Err(e) => {
                let response = JsonRpcResponse::error(None, error_codes::PARSE_ERROR, format!("Parse error: {}", e));
                write_response(&mut stdout, &response).await?;
            }
        }
    }
    Ok(())
}

async fn write_response<W: AsyncWriteExt + Unpin>(writer: &mut W, response: &JsonRpcResponse) -> anyhow::Result<()> {
    let json = serde_json::to_string(response)?;
    writer.write_all(json.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

// --- Execution worker ---

async fn run_worker(storage: Arc<dyn StorageBackend>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    info!("Execution worker started");
    // The deployment ledger must be in memory before the first run is admitted,
    // or a paused deployment would serve whatever was queued at startup.
    ops::load(storage.as_ref()).await;
    mark_interrupted(storage.as_ref()).await;
    if gateway::serves_gateway() {
        gateway::seed(storage.as_ref()).await;
    }
    if let Some(engine) = storage.engine() {
        // The process that holds the store serves it to runtimes and decides
        // where runs go; a runtime (remote store) only works its pools.
        if !engine_remote_enabled() {
            engine_remote::spawn_gateway(engine.clone());
            flowr_storage::engine::set_pool_router(router::route);
            // The router reads the ledger (where each deployed agent and flow
            // runs). Another console may deploy: follow its changes, as for triggers.
            if std::env::var("FLOWR_REGISTRY_ADB").map(|u| !u.is_empty()).unwrap_or(false) {
                let storage = storage.clone();
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
                    loop {
                        tick.tick().await;
                        ops::load(storage.as_ref()).await;
                    }
                });
            }
        }
        install_inline_runner(storage.clone());
        return engine_worker::run(storage, engine, engine_worker::worker_pools()).await;
    }

    // Executions currently running. Compaction waits for this to reach zero:
    // it rewrites the executions table's files, and a status update committing
    // to the same file at that moment would fail.
    let in_flight = Arc::new(AtomicUsize::new(0));
    // Executions finished since the last compaction — skip compaction when
    // there is nothing new to fold in.
    let finished = Arc::new(AtomicUsize::new(0));
    // First pass soon after start (the table may have been left fragmented by
    // an earlier build that never compacted), then periodically.
    let interval = std::time::Duration::from_secs(
        std::env::var("FLOWR_COMPACT_INTERVAL_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(600),
    );
    let mut next_compact = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut first_pass = true;

    loop {
        // Poll the queue for execution requests
        match storage.queue().dequeue(std::time::Duration::from_millis(100)).await {
            Ok(Some(request)) => {
                let storage_clone = storage.clone();
                let http_client = swf_runtime::handlers::call_http::shared_client();

                info!(
                    instance_id = %request.instance_id,
                    namespace = %request.namespace,
                    name = %request.name,
                    "Processing execution request"
                );

                in_flight.fetch_add(1, Ordering::SeqCst);
                let in_flight_c = in_flight.clone();
                let finished_c = finished.clone();
                tokio::spawn(async move {
                    match execute_workflow(storage_clone, &http_client, request).await {
                        Ok(state) => {
                            info!(
                                instance_id = %state.instance_id,
                                status = ?state.status,
                                "Workflow execution completed"
                            );
                        }
                        Err(e) => {
                            error!(error = %e, "Workflow execution failed");
                        }
                    }
                    finished_c.fetch_add(1, Ordering::SeqCst);
                    in_flight_c.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Ok(None) => {
                // Idle. Compact here, inline: while this runs no new execution
                // is dequeued, and in_flight == 0 means none is still writing.
                // A long-running execution simply postpones compaction.
                if std::time::Instant::now() >= next_compact
                    && in_flight.load(Ordering::SeqCst) == 0
                    && (first_pass || finished.load(Ordering::SeqCst) > 0)
                {
                    finished.store(0, Ordering::SeqCst);
                    first_pass = false;
                    match storage.maintain().await {
                        Ok(summary) if !summary.is_empty() => info!(%summary, "storage maintenance"),
                        Ok(_) => {}
                        // Not fatal: reads stay correct, just slower. Retried next interval.
                        Err(e) => warn!(error = %e, "storage maintenance failed"),
                    }
                    next_compact = std::time::Instant::now() + interval;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => {
                error!(error = %e, "Failed to dequeue execution request");
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

/// Runs a previous process left queued, running or suspended. The queue, the
/// running tasks and their waits lived in that process's memory, so none of them
/// will finish; without this they show as running forever. Recorded as failed,
/// with the reason, before this process takes new work.
async fn mark_interrupted(storage: &dyn StorageBackend) {
    let open = match storage.executions().list_open().await {
        Ok(open) => open,
        Err(e) => {
            warn!(error = %e, "could not list unfinished executions");
            return;
        }
    };
    for state in open {
        let id = state.instance_id;
        if let Err(e) = storage.executions().save(state.fail("interrupted by restart")).await {
            warn!(instance_id = %id, error = %e, "could not mark an interrupted execution");
        }
    }
}

/// Execute a workflow using CNCF SWF runtime (swf-parser + swf-runtime)
pub async fn execute_workflow(
    storage: Arc<dyn StorageBackend>,
    _http_client: &reqwest::Client,
    request: flowr_types::ExecutionRequest,
) -> anyhow::Result<ExecutionState> {
    run_request(storage, request, true, None).await
}

/// CA-33: `execute_flow` runs a transient flow here when the router would place it
/// on a pool this process claims; otherwise the call goes through the queue.
fn install_inline_runner(storage: Arc<dyn StorageBackend>) {
    flowr_mcp_core::tools::set_inline_runner(Arc::new(move |req: flowr_types::ExecutionRequest| {
        let storage = storage.clone();
        Box::pin(async move {
            let pool = router::route(&req.namespace, &req.name, &req.input);
            if !engine_worker::worker_pools().contains(&pool) {
                return None;
            }
            Some(match run_request(storage, req, false, None).await {
                Ok(state) => match state.status {
                    flowr_types::ExecutionStatus::Completed => Ok(state.output.unwrap_or(serde_json::Value::Null)),
                    _ => Err(state.error.unwrap_or_else(|| "failed".into())),
                },
                Err(e) => Err(e.to_string()),
            })
        })
    }));
}

/// Run one request. With `persist`, the execution record is written at start
/// and end (the in-memory queue's worker) and a refusal is an `Err`; without it
/// nothing is written — the engine worker records the outcome when it releases
/// the run — and a refusal comes back as a failed state.
pub(crate) async fn run_request(
    storage: Arc<dyn StorageBackend>,
    request: flowr_types::ExecutionRequest,
    persist: bool,
    hook: Option<Arc<dyn swf_runtime::StepHook>>,
) -> anyhow::Result<ExecutionState> {
    // AO-3: every run this process executes, by durability (journaled or not) and
    // outcome, with one `info` line when it ends.
    let durability = if hook.is_some() { "durable" } else { "transient" };
    let m = flowr_metrics::get();
    m.runs_started.with_label_values(&[durability]).inc();
    m.runs_active.with_label_values(&[durability]).inc();
    let flow = format!("{}/{}", request.namespace, request.name);
    let t = flowr_metrics::Timer::start();
    let r = run_request_raw(storage, request, persist, hook).await;
    m.runs_active.with_label_values(&[durability]).dec();
    let outcome = match &r {
        Ok(state) => match state.status {
            ExecutionStatus::Completed => "completed",
            ExecutionStatus::Failed => "failed",
            ExecutionStatus::Cancelled => "cancelled",
            ExecutionStatus::Suspended => "suspended",
            _ => "other",
        },
        Err(_) => "error",
    };
    m.runs_finished.with_label_values(&[durability, outcome]).inc();
    m.run_seconds.with_label_values(&[durability]).observe(t.took().as_secs_f64());
    info!(flow = %flow, durability, outcome, ms = t.ms(), "run finished");
    r
}

async fn run_request_raw(
    storage: Arc<dyn StorageBackend>,
    request: flowr_types::ExecutionRequest,
    persist: bool,
    hook: Option<Arc<dyn swf_runtime::StepHook>>,
) -> anyhow::Result<ExecutionState> {
    let start = std::time::Instant::now();

    // Admission: the backstop for every path — runs queued before a pause, chat,
    // execute_flow, send_message. A refused run is recorded as failed with the
    // reason, so whoever is waiting on it sees why.
    let flow_ref = format!("{}/{}", request.namespace, request.name);
    let agent = request.input.get("session_id").and_then(|v| v.as_str()).and_then(ops::agent_of_session).map(str::to_string);
    if let Err(b) = ops::admit(storage.as_ref(), Some(&flow_ref), agent.as_deref()).await {
        let state = ExecutionState::new(&request, "unknown").fail(format!("refused: {b}"));
        if !persist {
            return Ok(state);
        }
        let _ = storage.executions().save(state).await;
        return Err(anyhow::anyhow!("refused: {}", b));
    }
    // Registered for as long as it runs, so Terminate can stop it. The guard
    // unregisters on every exit path.
    let (stop, stop_reason, _run_guard) = ops::register_run(request.instance_id, &flow_ref, agent.as_deref());

    // Load WorkflowRecord from storage
    // A pinned version (a resumed run) loads exactly that definition.
    let record = match request.version.as_deref() {
        Some(v) => storage.workflows().get_version(&request.namespace, &request.name, v).await,
        None => storage.workflows().get(&request.namespace, &request.name).await,
    };
    let record = match record {
        Ok(r) => r,
        Err(e) => {
            let error_msg = format!("Failed to load workflow: {}", e);
            let mut state = ExecutionState::new(&request, "unknown");
            state = state.fail(error_msg.clone());
            if !persist {
                return Ok(state);
            }
            let _ = storage.executions().save(state).await;
            return Err(anyhow::anyhow!("{}", error_msg));
        }
    };

    let mut state = ExecutionState::new(&request, record.version());
    if persist {
        if let Err(e) = storage.executions().save(state.clone()).await {
            error!(error = %e, "Failed to save initial state");
        }
    }

    // Parse stored CNCF YAML via swf-parser
    let swf_workflow = match flowr_mcp_core::flow_base::load_definition(storage.as_ref(), &record).await {
        Ok(wf) => wf,
        Err(e) => {
            let error_msg = format!("Failed to parse workflow: {}", e);
            state = state.fail(error_msg.clone());
            if !persist {
                return Ok(state);
            }
            let _ = storage.executions().save(state.clone()).await;
            return Err(anyhow::anyhow!("{}", error_msg));
        }
    };

    // Create executor with all handlers
    let mut executor = swf_runtime::WorkflowExecutor::new();
    swf_runtime::handlers::register_builtin_handlers(&mut executor);
    handlers::register_clawdflow_handlers(&mut executor);
    if let Some(h) = hook {
        executor.set_step_hook(h);
    }

    // Wire flowr-expr jq engine for runtime expressions
    let expr_engine = flowr_expr::ExpressionEngine::new();
    let wf_namespace = request.namespace.clone();
    let wf_name = request.name.clone();
    let wf_version = record.version().to_string();
    let wf_instance_id = request.instance_id.to_string();
    executor.set_eval_fn(move |input, expr, context| {
        use flowr_expr::Scope;
        let scope = Scope::builder()
            .context(context.clone())
            .workflow(serde_json::json!({
                "id": wf_instance_id,
                "name": wf_name,
                "namespace": wf_namespace,
                "version": wf_version,
            }))
            .runtime(serde_json::json!({
                "name": "clawdflow",
                "version": env!("CARGO_PKG_VERSION"),
            }))
            .build();
        expr_engine.eval(input, expr, &scope)
            .map_err(|e| e.to_string())
    });

    // Create execution context
    let mut exec_ctx = swf_runtime::ExecutionContext {
        limits: Default::default(),
        instance_id: request.instance_id.to_string(),
        namespace: request.namespace.clone(),
        name: request.name.clone(),
        version: record.version().to_string(),
        context: serde_json::Value::Null,
        secrets: Default::default(),
        runtime: swf_runtime::RuntimeInfo::default(),
        storage: {
            let sb: Arc<dyn StorageBackend> = storage.clone();
            Some(Arc::new(sb) as Arc<dyn std::any::Any + Send + Sync>)
        },
        http_client: None,
        extensions: if let Some(ref use_block) = swf_workflow.use_block {
            swf_runtime::ResolvedExtension::resolve_all(&use_block.extensions)
        } else {
            Vec::new()
        },
        eval_fn: None,
        // E0.4b/E2: the top-level principal is whoever initiated the flow, carried
        // on the queued request (JWT user, acting agent, or trigger service). Falls
        // back to the runtime-service default when the enqueuer set no identity.
        principal: request
            .principal
            .clone()
            .unwrap_or_else(swf_runtime::default_flow_principal),
        template_meta: Default::default(),
    };

    // Execute
    // Raced against the stop signal: Terminate drops the executor future at its
    // next await point, which is what actually stops an LLM call or a wait.
    // Starting the flow is a decision of its own: `flow:start` on `Flow{ns/name}`,
    // as a subflow's start already is — so a policy about flows (`resource is
    // Flow`) applies to every run, however it was started. The baseline permits
    // people, agents acting for one, and the runtime service.
    let flow_id = format!("{}/{}", request.namespace, request.name);
    let start_req = flowr_policy::ExecutionRequest {
        principal: exec_ctx.principal.clone(),
        action: flowr_policy::actions::flow_start(),
        resource: flowr_policy::Resource::new("Flow", flow_id.clone())
            .with_attr("name", flow_id.clone())
            .with_attr("namespace", request.namespace.clone())
            .with_attr("task_type", "run"),
        context: Default::default(),
        attributes: Default::default(),
        params: serde_json::Value::Null,
    };
    let start_decision = flowr_policy::policy_hook().check(&start_req).await.non_interactive();
    let refused = match start_decision {
        flowr_policy::PolicyDecision::Deny { reason, policy_ids } => {
            flowr_policy::audit::record(&start_req, &flowr_policy::PolicyDecision::Deny { reason: reason.clone(), policy_ids: policy_ids.clone() });
            Some(swf_runtime::RuntimeError::Denied { task: "flow:start".to_string(), reason, policy_ids })
        }
        _ => None,
    };
    let result = match refused {
        Some(e) => Some(Err(e)),
        None => tokio::select! {
            r = executor.execute(&swf_workflow, request.input.clone(), &mut exec_ctx) => Some(r),
            _ = stop.notified() => None,
        },
    };

    let duration_us = start.elapsed().as_micros() as u64;
    state = match result {
        Some(Ok(output)) => state.complete(output, duration_us),
        Some(Err(e)) => state.fail(e.to_string()),
        None => {
            let why = stop_reason.lock().unwrap().clone().unwrap_or_else(|| "terminated".to_string());
            info!(instance_id = %request.instance_id, reason = %why, "execution cancelled");
            state.cancel(why, duration_us)
        }
    };

    if persist {
        storage.executions().save(state.clone()).await
            .map_err(|e| anyhow::anyhow!("Failed to save execution state: {}", e))?;
    }

    Ok(state)
}

// Old execute_workflow DELETED — replaced by execute_workflow (now renamed to execute_workflow above)

#[cfg(test)]
mod flow_version_tests {
    use super::*;

    fn flow(version: &str, title: &str) -> Value {
        json!({ "yaml": format!("document:\n  dsl: 1.0.3\n  namespace: t\n  name: pinned\n  version: {version}\n  title: {title}\ndo:\n- a:\n    set:\n      ok: true\n") })
    }

    /// AC-4 on the path HTTP saves take, on the real store: a released version never
    /// changes, and a new version leaves the old ones in place to pin.
    #[tokio::test]
    async fn a_save_keeps_old_versions_and_refuses_a_changed_one() {
        let dir = tempfile::tempdir().unwrap();
        let storage = init_storage_with(dir.path().to_str().unwrap(), true).await.unwrap();
        let alice = Principal::human("alice", vec!["Admin".to_string()]);
        let bob = Principal::human("bob", vec!["Admin".to_string()]);
        let failed = |r: &CallToolResult| r.is_error == Some(true);

        assert!(!failed(&mcp_create_flow_cncf(&storage, &alice, &flow("1.0.0", "first")).await));
        // The same content again is harmless.
        assert!(!failed(&mcp_create_flow_cncf(&storage, &alice, &flow("1.0.0", "first")).await));
        // Other content at that version is refused and changes nothing.
        let refused = mcp_create_flow_cncf(&storage, &alice, &flow("1.0.0", "changed")).await;
        assert!(failed(&refused) && format!("{refused:?}").contains("version_exists"), "{refused:?}");
        assert!(storage.workflows().get_version("t", "pinned", "1.0.0").await.unwrap().raw_yaml.contains("first"));

        // A new version: active, the old one still there, the owner unchanged.
        assert!(!failed(&mcp_create_flow_cncf(&storage, &bob, &flow("1.1.0", "second")).await));
        let (versions, active) = storage.workflows().versions("t", "pinned").await.unwrap();
        assert_eq!((versions.len(), active.as_str()), (2, "1.1.0"), "{versions:?}");
        assert!(storage.workflows().get_version("t", "pinned", "1.0.0").await.unwrap().raw_yaml.contains("first"));
        assert_eq!(storage.workflows().get("t", "pinned").await.unwrap().metadata.owner.as_deref(), Some("alice"));
    }
}

#[cfg(test)]
mod cron_dedupe_tests {
    use super::*;
    use flowr_ce_agents::triggers::WorkflowExecutor as _;

    const QUICK: &str = "document:\n  dsl: 1.0.3\n  namespace: t\n  name: tick\n  version: 1.0.0\ndo:\n- a:\n    set:\n      ok: true\n";

    /// A cron tick delivered twice (e.g. around a restart) starts one run.
    #[tokio::test]
    async fn a_cron_tick_delivered_twice_starts_one_run() {
        let dir = tempfile::tempdir().unwrap();
        let s = init_storage_with(dir.path().to_str().unwrap(), true).await.unwrap();
        let _ = build_ce_router(s.clone());
        let storage = GLOBAL_STORAGE.get().unwrap().clone();
        storage.workflows().register(flowr_types::WorkflowRecord::from_yaml(QUICK).unwrap()).await.unwrap();
        let adapter = TriggerWorkflowAdapter { principal: None, blocked: Default::default() };
        let tick = |minute: &str| json!({ "trigger": "cron", "trigger_id": "trg-1", "minute": minute, "fired_at": "x" });
        let a = adapter.execute_workflow("t", "tick", tick("2026-11-01T12:00Z")).await.unwrap();
        let b = adapter.execute_workflow("t", "tick", tick("2026-11-01T12:00Z")).await.unwrap();
        let c = adapter.execute_workflow("t", "tick", tick("2026-11-01T12:01Z")).await.unwrap();
        assert_eq!(a, b, "the same tick is one run");
        assert_ne!(a, c, "the next tick is another");
        let runs = storage
            .engine()
            .unwrap()
            .list(flowr_storage::engine::RunQuery { flow: Some("tick".into()), limit: 10, ..Default::default() })
            .await
            .unwrap();
        assert_eq!(runs.items.len(), 2);
        assert!(runs.items.iter().all(|r| r.trigger == "cron:trg-1"));
    }
}

#[cfg(test)]
mod webhook_signature_tests {
    use super::webhook_signature_ok;
    use hmac::{Hmac, Mac};

    fn sign(secret: &str, body: &[u8]) -> String {
        let mut m = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        m.update(body);
        format!("sha256={}", hex::encode(m.finalize().into_bytes()))
    }

    #[test]
    fn only_the_right_secret_and_body_pass() {
        let secret = "0123456789abcdef-secret";
        let body = br#"{"a":1}"#;
        assert!(webhook_signature_ok(secret, body, &sign(secret, body)));
        assert!(!webhook_signature_ok(secret, br#"{"a":2}"#, &sign(secret, body)), "another body");
        assert!(!webhook_signature_ok(secret, body, &sign("another-secret-0123456", body)), "another secret");
        assert!(!webhook_signature_ok(secret, body, "sha256=zz"), "not hex");
        assert!(!webhook_signature_ok(secret, body, &sign(secret, body).replace("sha256=", "")), "no scheme");
    }
}

#[cfg(test)]
mod agent_tool_tests {
    use super::*;

    #[test]
    fn create_agent_runs_the_control_flow_as_the_person_with_the_agents_roles() {
        let agent = Principal::Agent { agent_id: flowr_policy::AgentId("agent_a3t_assistant".into()), on_behalf_of: Some("jay".into()),
            flow_id: None, roles: vec!["Viewer".into()], owner: None, memory_branch: None, session: None, via: vec![], project: None };
        match person_for(&agent) {
            Principal::Human { user_id, roles, impersonated_by, .. } => {
                assert_eq!(user_id, "jay");
                assert_eq!(roles, vec!["Viewer".to_string()], "never more than the agent carried");
                assert!(impersonated_by.is_none());
            }
            p => panic!("expected the person, got {p:?}"),
        }
        let svc = Principal::service("svc");
        assert!(matches!(person_for(&svc), Principal::Service { .. }), "anyone else is themselves");
    }

    #[test]
    fn create_agent_passes_the_template_as_given_to_the_control_flow() {
        let i = create_agent_input(&json!({"template": "tmpl_a3t_agent", "project": "shop-demo", "name": "acme_support",
            "values": {"system_prompt": "Answer in JSON."}})).unwrap();
        assert_eq!(i["action"], "create");
        assert_eq!(i["from"], json!({"kind": "template", "id": "tmpl_a3t_agent"}), "no version: its current one");
        assert_eq!((i["project"].as_str(), i["name"].as_str(), i["mode"].as_str()), (Some("shop-demo"), Some("acme_support"), Some("template")));
        assert_eq!(i["values"]["system_prompt"], "Answer in JSON.");
        assert!(i.get("org_id").is_none() && i.get("user_id").is_none(), "who and where come from the flow");
        let pinned = create_agent_input(&json!({"template": "tmpl_a3t_agent", "version": "4.7.2", "project": "p", "name": "n"})).unwrap();
        assert_eq!(pinned["from"]["version"], "4.7.2");
    }

    #[test]
    fn create_agent_says_what_is_missing() {
        assert!(create_agent_input(&json!({"project": "p", "name": "n"})).unwrap_err().contains("tmpl_a3t_agent"));
        assert!(create_agent_input(&json!({"template": "t", "name": "n"})).unwrap_err().starts_with("project is required"));
        assert!(create_agent_input(&json!({"template": "t", "project": "p"})).unwrap_err().starts_with("name is required"));
        assert!(create_agent_input(&json!({"template": "t", "project": "p", "name": "n", "values": "x"})).is_err());
    }

    #[test]
    fn a_created_agent_is_named_by_its_record_and_its_key_stays_out_of_the_chat() {
        let out = json!({"ok": true,
            "agent": {"id": "agent_shop_demo_acme_support", "name": "agent_shop_demo_acme_support", "namespace": "shop-demo",
                      "template_id": "tmpl_a3t_agent", "template_version": "4.7.3", "status": "draft"},
            "key": {"id": "k1", "name": "default", "prefix": "a3tk_123", "key": "a3tk_secret_value"},
            "endpoints": {"control": "/agents/agent_shop_demo_acme_support"}});
        let r = created_agent_result(&out);
        assert_eq!((r["id"].as_str(), r["namespace"].as_str(), r["template_version"].as_str()),
                   (Some("agent_shop_demo_acme_support"), Some("shop-demo"), Some("4.7.3")));
        assert!(r["status_meaning"].as_str().unwrap().contains("shared runtime"));
        assert!(!r.to_string().contains("a3tk_secret_value"), "the key's secret is not in the tool result");
        assert_eq!(r["key"]["prefix"], "a3tk_123");
    }

    #[test]
    fn activity_counts_the_turns_the_metrics_tab_counts() {
        let t = |at: &str, o: &str| json!({"at": at, "outcome": o});
        let turns = vec![t("2026-11-29T09:00:00Z", "answered"), t("2026-11-29T10:00:00Z", "max_iterations"),
                         t("2026-11-28T10:00:00Z", "answered"), t("2026-11-29T11:00:00Z", "answered")];
        let a = turn_activity(&turns, "2026-11-29");
        assert_eq!((a["turns"].as_u64(), a["failed"].as_u64(), a["turns_today"].as_u64()), (Some(4), Some(1), Some(3)));
        assert_eq!(a["last_turn_at"], "2026-11-29T11:00:00Z");
        assert_eq!(turn_activity(&[], "2026-11-29")["turns"], 0);
    }

    #[test]
    fn a_draft_is_said_to_answer_on_the_shared_runtime() {
        let m = agent_status_meaning("draft");
        assert!(m.contains("answers") && m.contains("shared runtime") && !m.contains("until"));
    }
}
