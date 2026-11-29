//! Canvas deploy path (CE, P1) — resolve a flow's effective canvas, pick the
//! runtime it maps to, and report the placement. See `.ai/A3T_CANVAS_SPEC.md`.
//!
//! Runtimes and canvases are ordinary registry resources
//! (`type_ref = "runtime"` / `"canvas"`), so CRUD is the existing registry. This
//! module adds only the *resolution* + *placement* logic:
//! - `GET  /canvas/runtimes`                    — list runtime pools
//! - `GET  /canvas/flows/:ns/:name/placement`   — dry-run: resolved canvas + chosen runtime
//! - `POST /canvas/flows/:ns/:name/deploy`      — CE logical placement (no k8s yet)
//! - `POST /canvas/canvases/:ns/:name/deploy`   — deploy a stored canvas (a flow's or an agent's)
//! - `GET|PUT /canvas/agents/:id`, `POST /canvas/agents/:id/deploy` — an agent as a deploy target
//!
//! In CE this is a *logical* placement: it validates the canvas and resolves the
//! target runtime (label mapping), but does not orchestrate containers — that is
//! the EE controller (P3). Placement is Cedar-gated in P2.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde_json::json;

use flowr_storage::StorageBackend;
use flowr_types::canvas::{
    apply_patch, bind_to_flow, select_runtime, CanvasAttachment, CanvasSpec, RuntimeSpec,
};

pub struct CanvasState {
    pub storage: Arc<dyn StorageBackend>,
}

pub fn canvas_router(storage: Arc<dyn StorageBackend>) -> Router {
    let state = Arc::new(CanvasState { storage });
    Router::new()
        .route("/runtimes", get(list_runtimes))
        .route("/schema", get(canvas_schema))
        .route("/deployments", get(list_deployments))
        .route("/flows/:ns/:name/placement", get(preview_placement))
        .route("/flows/:ns/:name/deploy", post(deploy_flow))
        .route("/canvases/:ns/:name/deploy", post(deploy_canvas_resource))
        // Presets: the deployment shapes a user picks from, reviews, and either
        // reuses or clones. A preset deploys nothing until it is bound.
        .route("/presets", get(list_presets))
        .route("/presets/:ns/:name/clone", post(clone_preset))
        .route("/canvases/:ns/:name/bind", post(bind_canvas))
        // Agents are deploy targets too: each through a canvas of its own.
        .route("/agents/:id", get(get_agent_deploy).put(put_agent_canvas))
        .route("/agents/:id/deploy", post(deploy_agent))
        .with_state(state)
}

/// Authorize placing a flow into a runtime pool.
///
/// Deployment had NO gate at all: `deploy_flow` took no principal and never
/// reached the policy hook, so anyone who could call the endpoint could place any
/// flow into any pool, production included. This is that choke point.
///
/// The resource is the TARGET, not the flow — the decision is which pool and
/// namespace work may be placed into, so the pool's labels ride as attributes and
/// a policy can say "prod tier needs Admin" without naming flows.
///
/// `Ask` is honoured the same way it is everywhere else: an agent acting for
/// someone who WOULD be allowed produces a question rather than a refusal, which
/// is what lets a model propose a production deploy and a person confirm it. A
/// request with no interactive approver degrades to a denial via
/// `non_interactive()`.
async fn authorize_deploy(
    principal: &flowr_policy::Principal,
    runtime: Option<&RuntimeSpec>,
    namespace: &str,
    mode: &str,
) -> Result<(), axum::response::Response> {
    // An unmatched selector has no pool to authorize against. Deploying nowhere
    // is not a privilege, and the caller already reports `matched: false`, so let
    // it through to that clearer error rather than denying on a missing resource.
    let Some(rt) = runtime else { return Ok(()) };

    let resource = flowr_policy::Resource::runtime(
        rt.name.clone(),
        namespace.to_string(),
        mode.to_string(),
        rt.labels.iter().map(|(k, v)| (k.clone(), v.clone())),
    );
    let req = flowr_policy::ExecutionRequest {
        principal: principal.clone(),
        action: flowr_policy::actions::flow_deploy(),
        resource,
        context: Default::default(),
        attributes: Default::default(),
        params: serde_json::Value::Null,
    };
    let decision = flowr_policy::policy_hook().check(&req).await;
    flowr_policy::audit::record(&req, &decision);

    match decision.non_interactive() {
        flowr_policy::PolicyDecision::Allow => Ok(()),
        flowr_policy::PolicyDecision::Deny { reason, policy_ids } => Err((
            axum::http::StatusCode::FORBIDDEN,
            Json(json!({
                "deployed": false,
                "error": "forbidden",
                "reason": reason,
                "policies": policy_ids,
                "runtime": rt.name,
                "namespace": namespace,
                "mode": mode,
            })),
        )
            .into_response()),
        flowr_policy::PolicyDecision::Ask { .. } => unreachable!(
            "non_interactive() collapses Ask into Deny"
        ),
    }
}

/// Read every stored canvas as a typed spec, paired with its registry identity.
pub(crate) async fn stored_canvases(storage: &dyn StorageBackend) -> Vec<(String, String, CanvasSpec)> {
    let mut out = Vec::new();
    for ns in crate::registry::resource_namespaces(storage).await {
        let Ok(list) = storage.resources().list(&ns).await else { continue };
        for r in list.into_iter().filter(|r| r.type_ref == "canvas") {
            if let Ok(spec) = serde_json::from_value::<CanvasSpec>(r.config.clone()) {
                out.push((r.namespace.clone(), r.name.clone(), spec));
            }
        }
    }
    out
}

/// A preset rendered for review: enough to DECIDE on, not the whole spec.
///
/// "prod-ha" says nothing about whether it is isolated or how far it scales, so
/// the summary carries exactly the facts someone weighs when choosing — mode,
/// where it lands, how far it scales, what happens on failure, and whether state
/// survives between triggers.
fn preset_summary(ns: &str, name: &str, spec: &CanvasSpec) -> serde_json::Value {
    json!({
        "namespace": ns,
        "name": name,
        "description": spec.description,
        "shared": spec.is_protected_preset(),
        "mode": spec.placement.mode,
        "targetNamespace": spec.placement.namespace,
        "selector": spec.placement.runtime_selector,
        "tolerations": spec.placement.tolerations,
        "scaling": spec.lifecycle.scaling,
        "restart": spec.lifecycle.restart,
        "session": spec.lifecycle.session,
        "dependsOn": spec.health.depends_on,
    })
}

/// `GET /canvas/presets` — the deployment shapes available to choose from.
///
/// A preset is a canvas with no `flowRef`. Bound canvases are excluded: they
/// belong to a flow already and are not something to pick from a menu.
async fn list_presets(State(state): State<Arc<CanvasState>>) -> impl IntoResponse {
    Json(op_list_presets(&*state.storage).await)
}

/// `POST /canvas/presets/:ns/:name/clone` — copy a preset, with changes.
///
/// Body: `{ "name": "...", "namespace": "...", "patch": { … } }`.
///
/// The source preset is read and never written: cloning is how one team adapts a
/// shared shape without altering anyone else's. The patch is validated through
/// `apply_patch`, so a clone that would not deploy is refused here rather than
/// discovered later.
async fn clone_preset(
    State(state): State<Arc<CanvasState>>,
    Path((ns, name)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    // Delegates to the same operation the tool uses, so the HTTP route and chat
    // cannot clone differently (e.g. one forgetting to mark the copy as the
    // caller's own).
    let Some(new_name) = body.get("name").and_then(|v| v.as_str()) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name is required for the clone" }))).into_response();
    };
    let new_ns = body.get("namespace").and_then(|v| v.as_str()).unwrap_or(&ns).to_string();
    let patch = body.get("patch").cloned().unwrap_or_else(|| json!({}));
    match op_clone_preset(&*state.storage, &ns, &name, &new_ns, new_name, &patch).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": e }))).into_response(),
    }
}

/// `POST /canvas/canvases/:ns/:name/bind` — attach a canvas to a flow.
///
/// Body: `{ "flow": "namespace/name" }`.
///
/// This is the step that makes a canvas deployable, so the reference has to be
/// well-formed. Binding still places nothing — deploy does.
async fn bind_canvas(
    State(state): State<Arc<CanvasState>>,
    Path((ns, name)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let Some(flow) = body.get("flow").and_then(|v| v.as_str()) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(json!({ "error": "flow is required, as 'namespace/name'" }))).into_response();
    };
    match op_bind_canvas(&*state.storage, &ns, &name, flow).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": e }))).into_response(),
    }
}

// ── Tool-facing operations ──
//
// Plain functions over storage, called by both the HTTP routes and the MCP
// tools. Kept here beside the handlers so the two cannot answer differently:
// a preview shown in chat must be the preview the deploy then acts on.

/// Every preset available to choose from, as review summaries.
pub(crate) async fn op_list_presets(storage: &dyn StorageBackend) -> serde_json::Value {
    let presets: Vec<serde_json::Value> = stored_canvases(storage)
        .await
        .into_iter()
        .filter(|(_, _, spec)| spec.is_preset())
        .map(|(ns, name, spec)| preset_summary(&ns, &name, &spec))
        .collect();
    json!({ "count": presets.len(), "presets": presets })
}

/// One canvas, preset or bound, as stored.
pub(crate) async fn op_get_canvas(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
) -> Result<serde_json::Value, String> {
    let res = storage
        .resources()
        .get(ns, name)
        .await
        .map_err(|e| format!("canvas '{ns}/{name}' not found: {e}"))?;
    if res.type_ref != "canvas" {
        return Err(format!("'{ns}/{name}' is type '{}', not 'canvas'", res.type_ref));
    }
    let spec: CanvasSpec = serde_json::from_value(res.config.clone())
        .map_err(|e| format!("stored canvas is not a valid spec: {e}"))?;
    Ok(json!({
        "namespace": ns,
        "name": name,
        "isPreset": spec.is_preset(),
        "summary": preset_summary(ns, name, &spec),
        "spec": spec,
    }))
}

/// Copy a preset, optionally with changes. Never mutates the source.
pub(crate) async fn op_clone_preset(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
    new_ns: &str,
    new_name: &str,
    patch: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let src = storage
        .resources()
        .get(ns, name)
        .await
        .map_err(|e| format!("preset '{ns}/{name}' not found: {e}"))?;
    if src.type_ref != "canvas" {
        return Err(format!("'{ns}/{name}' is type '{}', not 'canvas'", src.type_ref));
    }
    let base: CanvasSpec = serde_json::from_value(src.config.clone())
        .map_err(|e| format!("stored canvas is not a valid spec: {e}"))?;
    let mut cloned = apply_patch(&base, patch)
        .map_err(|problems| format!("patch produced an invalid canvas: {}", problems.join("; ")))?;
    // A clone is the caller's own copy, never a shared preset — whatever the
    // patch said — so it can be edited before it is bound.
    cloned.shared = false;

    let resource = flowr_types::Resource::new(
        new_name.to_string(),
        "canvas",
        serde_json::to_value(&cloned).unwrap_or(json!({})),
    )
    .with_namespace(new_ns.to_string())
    .with_description(cloned.description.clone());
    storage
        .resources()
        .create(resource)
        .await
        .map_err(|e| format!("failed to store clone: {e}"))?;
    Ok(json!({
        "cloned": true,
        "from": format!("{ns}/{name}"),
        "canvas": format!("{new_ns}/{new_name}"),
        "summary": preset_summary(new_ns, new_name, &cloned),
        "note": "Nothing is deployed yet. Bind it to a flow, then deploy.",
    }))
}

/// Attach a canvas to a flow — the step that makes it deployable.
pub(crate) async fn op_bind_canvas(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
    flow: &str,
) -> Result<serde_json::Value, String> {
    let res = storage
        .resources()
        .get(ns, name)
        .await
        .map_err(|e| format!("canvas '{ns}/{name}' not found: {e}"))?;
    if res.type_ref != "canvas" {
        return Err(format!("'{ns}/{name}' is type '{}', not 'canvas'", res.type_ref));
    }
    let spec: CanvasSpec = serde_json::from_value(res.config.clone())
        .map_err(|e| format!("stored canvas is not a valid spec: {e}"))?;
    let bound = bind_to_flow(&spec, flow)
        .map_err(|problems| format!("cannot bind: {}", problems.join("; ")))?;
    let cfg = serde_json::to_value(&bound).unwrap_or(json!({}));
    storage
        .resources()
        .update(ns, name, cfg)
        .await
        .map_err(|e| format!("failed to bind: {e}"))?;
    Ok(json!({
        "bound": true,
        "canvas": format!("{ns}/{name}"),
        "flow": flow,
        "note": "Nothing is deployed yet. Preview the placement, then deploy.",
    }))
}

/// Deploy a flow into the runtime its canvas selects.
///
/// Carries NO authorization of its own: the caller gates first
/// (`gate_placement` for HTTP, the `flow:deploy` check in the agent loop for the
/// tool path), because only the caller knows whether an approval can be put to a
/// human. Two gates in two places is what refused a call the user had just
/// granted, earlier in this work; one gate, at the layer that can prompt.
pub(crate) async fn op_deploy_flow(
    storage: &dyn StorageBackend,
    by: &str,
    ns: &str,
    name: &str,
    runtime: Option<&str>,
) -> Result<serde_json::Value, String> {
    // Resolve against the requested runtime first; only if it actually matches
    // is the pin written to the canvas. A deploy that fails to place leaves the
    // stored configuration exactly as it was.
    let mut p = compute_placement_with(storage, ns, name, runtime).await?;
    if let Some(rt) = runtime.filter(|r| !r.is_empty()) {
        if p.get("matched").and_then(|v| v.as_bool()).unwrap_or(false) {
            pin_runtime(storage, &format!("{ns}/{name}"), rt).await?;
        }
    }
    let (canvas, spec) = resolve_flow_canvas(storage, ns, name).await?;
    if !p.get("matched").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err(format!(
            "no runtime matches this flow's placement selector — available: {}",
            p.get("availableRuntimes").map(|v| v.to_string()).unwrap_or_default()
        ));
    }
    if let Some(obj) = p.as_object_mut() {
        obj.insert("deployed".to_string(), json!(true));
        // Say plainly what happened. Placement in CE is logical: the flow is
        // mapped to a pool, not moved into a separate sandbox. Calling that
        // "deployed" without qualification is how people come to believe they
        // have isolation they do not have.
        obj.insert(
            "note".to_string(),
            json!("Placement resolved and recorded. In CE this is a logical mapping; \
isolation requires the EE controller."),
        );
    }
    // Leave a record behind. Without one there is nothing to list, pause or
    // undeploy later — which is exactly how deployments used to vanish.
    let rec = record_deployment(storage, by, &canvas, &spec, None).await?;
    if let Some(obj) = p.as_object_mut() {
        obj.insert("deployment".to_string(), rec);
    }
    tracing::info!(flow = %format!("{ns}/{name}"), "flow deployed via tool");
    Ok(p)
}

/// Write the deployment record for a placement that just succeeded: placed from
/// `spec`, the canvas stored as `canvas` (`ns/name`; empty for an inline or
/// default canvas).
async fn record_deployment(
    storage: &dyn StorageBackend,
    by: &str,
    canvas: &str,
    spec: &CanvasSpec,
    runtime: Option<&str>,
) -> Result<serde_json::Value, String> {
    let (rt, eff_ns, mode) = spec_target(storage, spec, runtime)
        .await
        .ok_or_else(|| "placement resolved but could not be recorded".to_string())?;
    let d = crate::ops::record_deploy(storage, by, canvas, spec, &rt.name, &eff_ns, &mode).await?;
    Ok(serde_json::to_value(d).unwrap_or(json!({})))
}

/// The deployment record for a flow deployed from its own (resolved) canvas.
async fn record_flow_deployment(storage: &dyn StorageBackend, by: &str, ns: &str, name: &str) -> Result<serde_json::Value, String> {
    let (canvas, spec) = resolve_flow_canvas(storage, ns, name).await?;
    record_deployment(storage, by, &canvas, &spec, None).await
}

/// Record a runtime pin on the canvas bound to `flow_ref`.
async fn pin_runtime(storage: &dyn StorageBackend, flow_ref: &str, runtime: &str) -> Result<(), String> {
    let (cns, cname, spec) = flow_canvas(storage, flow_ref)
        .await
        .ok_or_else(|| format!("no canvas is bound to {flow_ref} — bind one before choosing a runtime"))?;
    let pinned = apply_patch(&spec, &json!({ "placement": { "runtime": runtime } }))
        .map_err(|p| format!("cannot pin runtime: {}", p.join("; ")))?;
    storage
        .resources()
        .update(&cns, &cname, serde_json::to_value(&pinned).unwrap_or(json!({})))
        .await
        .map_err(|e| format!("failed to record the runtime on the canvas: {e}"))?;
    Ok(())
}

/// Change a canvas the caller owns — never a preset.
///
/// A preset is shared; editing it in place would change the deployment shape of
/// every flow that later reuses it, which is precisely what cloning exists to
/// prevent. So presets are refused here with a pointer to `clone_canvas`.
pub(crate) async fn op_update_canvas(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
    patch: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let res = storage
        .resources()
        .get(ns, name)
        .await
        .map_err(|e| format!("canvas '{ns}/{name}' not found: {e}"))?;
    if res.type_ref != "canvas" {
        return Err(format!("'{ns}/{name}' is type '{}', not 'canvas'", res.type_ref));
    }
    let spec: CanvasSpec = serde_json::from_value(res.config.clone())
        .map_err(|e| format!("stored canvas is not a valid spec: {e}"))?;
    if spec.is_protected_preset() {
        return Err(format!(
            "'{ns}/{name}' is a shared preset and is not edited in place — clone it with clone_canvas and change the copy"
        ));
    }
    // Two shapes: a `patch` merged over the current spec (what the agent sends),
    // or a whole `spec` from the editor. The editor case REPLACES rather than
    // merges — otherwise deleting a key in the editor would silently keep it.
    let updated = match patch.get("spec").filter(|v| v.is_object()) {
        Some(full) => {
            let replaced: CanvasSpec = serde_json::from_value(full.clone())
                .map_err(|e| format!("not a valid canvas spec: {e}"))?;
            let errs = replaced.validate();
            if !errs.is_empty() {
                return Err(format!("invalid canvas: {}", errs.join("; ")));
            }
            replaced
        }
        None => apply_patch(&spec, patch.get("patch").unwrap_or(patch))
            .map_err(|p| format!("patch produced an invalid canvas: {}", p.join("; ")))?,
    };
    storage
        .resources()
        .update(ns, name, serde_json::to_value(&updated).unwrap_or(json!({})))
        .await
        .map_err(|e| format!("failed to update canvas: {e}"))?;
    Ok(json!({
        "updated": true,
        "canvas": format!("{ns}/{name}"),
        "summary": preset_summary(ns, name, &updated),
        "note": "Configuration only — nothing is redeployed until deploy_flow.",
    }))
}

/// Register a new runtime pool.
///
/// Authorization is the caller's (registry governance: `resource:create`), done
/// where an approval can be put to a person. This only validates and stores.
///
/// Honest about what it creates: a runtime here is a REGISTERED pool — labels and
/// an optional endpoint that placement can select. It does not start a process
/// or a sandbox. Saying "created a runtime" without that qualification is how
/// people come to believe they have isolation they do not.
pub(crate) async fn op_create_runtime(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
    labels: &serde_json::Map<String, serde_json::Value>,
    url: Option<&str>,
) -> Result<serde_json::Value, String> {
    let valid = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid(name) {
        return Err(format!("runtime name '{name}' must be letters, digits, '-' or '_'"));
    }
    if storage.resources().get(ns, name).await.is_ok() {
        return Err(format!("'{ns}/{name}' already exists"));
    }
    let mut lbl = std::collections::BTreeMap::new();
    for (k, v) in labels {
        let Some(v) = v.as_str() else {
            return Err(format!("label '{k}' must be a string"));
        };
        lbl.insert(k.clone(), v.to_string());
    }
    let spec = RuntimeSpec {
        name: name.to_string(),
        namespace: ns.to_string(),
        labels: lbl,
        url: url.filter(|u| !u.is_empty()).map(str::to_string),
        default: false,
        ..Default::default()
    };
    let resource = flowr_types::Resource::new(
        name.to_string(),
        "runtime",
        serde_json::to_value(&spec).unwrap_or(json!({})),
    )
    .with_namespace(ns.to_string())
    .with_description(format!("Runtime pool {name}"));
    storage
        .resources()
        .create(resource)
        .await
        .map_err(|e| format!("failed to register runtime: {e}"))?;
    Ok(json!({
        "created": true,
        "runtime": spec,
        "note": "Registered as a placement target. This does not start a process or a sandbox.",
    }))
}

/// The `flow:deploy` request for deploying `ns/name` (onto `runtime`, if chosen).
///
/// ONE builder for every path that can deploy — the agent loop, direct MCP calls
/// and the HTTP routes — so they cannot ask different questions. Returns `None`
/// when nothing matches, which is not a privilege and is reported by the deploy
/// itself as "no runtime matches".
pub(crate) async fn deploy_request(
    storage: &dyn StorageBackend,
    principal: &flowr_policy::Principal,
    ns: &str,
    name: &str,
    runtime: Option<&str>,
    params: &serde_json::Value,
) -> Option<(flowr_policy::ExecutionRequest, RuntimeSpec, String, String)> {
    let (rt, eff_ns, mode) = placement_target(storage, ns, name, runtime).await?;
    Some((placement_request(principal, &rt, &eff_ns, &mode, params), rt, eff_ns, mode))
}

/// `flow:deploy` on runtime `rt` (into `eff_ns`, as `mode`): what every deploy is decided on.
fn placement_request(
    principal: &flowr_policy::Principal,
    rt: &RuntimeSpec,
    eff_ns: &str,
    mode: &str,
    params: &serde_json::Value,
) -> flowr_policy::ExecutionRequest {
    flowr_policy::ExecutionRequest {
        principal: principal.clone(),
        action: flowr_policy::actions::flow_deploy(),
        resource: flowr_policy::Resource::runtime(
            rt.name.clone(),
            eff_ns.to_string(),
            mode.to_string(),
            rt.labels.iter().map(|(k, v)| (k.clone(), v.clone())),
        ),
        context: Default::default(),
        attributes: Default::default(),
        params: params.clone(),
    }
}

/// The `resource:create` request for registering runtime `name`.
pub(crate) fn runtime_create_request(
    principal: &flowr_policy::Principal,
    name: &str,
    params: &serde_json::Value,
) -> flowr_policy::ExecutionRequest {
    flowr_policy::ExecutionRequest {
        principal: principal.clone(),
        action: flowr_policy::actions::resource_create(),
        resource: flowr_policy::Resource::registry("runtime", name),
        context: Default::default(),
        attributes: Default::default(),
        params: params.clone(),
    }
}

/// The runtime a flow's canvas would place it into, for the deployment gate.
///
/// Returns the pool, the effective namespace and the mode — exactly what the
/// `flow:deploy` decision is made against, so the gate authorizes the placement
/// that would actually happen rather than an approximation of it.
pub(crate) async fn placement_target(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
    runtime_override: Option<&str>,
) -> Option<(RuntimeSpec, String, String)> {
    let spec = resolve_canvas(storage, ns, name).await.ok()?;
    spec_target(storage, &spec, runtime_override).await
}

fn mode_str(m: flowr_types::canvas::PlacementMode) -> &'static str {
    match m {
        flowr_types::canvas::PlacementMode::Isolated => "isolated",
        flowr_types::canvas::PlacementMode::Shared => "shared",
    }
}

/// Where a canvas lands: the pool, the effective namespace and the mode, with an
/// optional runtime pin applied on top. `None`: no runtime takes it.
///
/// The one placement rule for flows and agents alike — the gate, the record and
/// the reschedule all read it, so they cannot disagree about where it goes.
pub(crate) async fn spec_target(
    storage: &dyn StorageBackend,
    spec: &CanvasSpec,
    runtime_override: Option<&str>,
) -> Option<(RuntimeSpec, String, String)> {
    let mut spec = spec.clone();
    if let Some(rt) = runtime_override.filter(|r| !r.is_empty()) {
        spec.placement.runtime = Some(rt.to_string());
    }
    let runtimes = policy_runtimes(storage, &spec).await;
    let placed = select_runtime(&spec.placement, &runtimes)?.clone();
    let effective_ns = if !spec.placement.namespace.is_empty() {
        spec.placement.namespace.clone()
    } else {
        placed.namespace.clone()
    };
    Some((placed, effective_ns, mode_str(spec.placement.mode).to_string()))
}

/// Resolve where a flow would land and authorize that placement.
///
/// Shared by both deploy routes so they cannot drift apart — one of them being
/// gated and the other not is exactly how the original hole would come back.
async fn gate_placement(
    storage: &dyn StorageBackend,
    principal: &flowr_policy::Principal,
    ns: &str,
    name: &str,
) -> Result<(), axum::response::Response> {
    match resolve_canvas(storage, ns, name).await {
        Ok(spec) => gate_spec(storage, principal, &spec).await,
        // A canvas that will not resolve cannot be deployed either; let the
        // deploy path report that in its own words rather than as a denial.
        Err(_) => Ok(()),
    }
}

/// Authorize placing `spec` where it would land (the `flow:deploy` decision).
async fn gate_spec(
    storage: &dyn StorageBackend,
    principal: &flowr_policy::Principal,
    spec: &CanvasSpec,
) -> Result<(), axum::response::Response> {
    let runtimes = policy_runtimes(storage, spec).await;
    let placed = select_runtime(&spec.placement, &runtimes);
    let effective_ns = if !spec.placement.namespace.is_empty() {
        spec.placement.namespace.clone()
    } else {
        placed.map(|r| r.namespace.clone()).unwrap_or_else(|| spec.project().unwrap_or("default").to_string())
    };
    authorize_deploy(principal, placed, &effective_ns, mode_str(spec.placement.mode)).await
}

/// Collect all registered runtime pools (`type_ref == "runtime"`) as typed specs.
pub(crate) async fn collect_runtimes(storage: &dyn StorageBackend) -> Vec<RuntimeSpec> {
    let mut out = Vec::new();
    for ns in &crate::registry::resource_namespaces(storage).await {
        if let Ok(resources) = storage.resources().list(ns).await {
            for r in resources {
                if r.type_ref != "runtime" {
                    continue;
                }
                let mut spec: RuntimeSpec = serde_json::from_value(r.config.clone()).unwrap_or_default();
                // The resource identity is authoritative over the config body.
                spec.name = r.name.clone();
                spec.namespace = r.namespace.clone();
                out.push(spec);
            }
        }
    }
    out
}

/// The stored canvas a FLOW is deployed from: one whose `flowRef` targets it and
/// that deploys no agent. Agents run on shared turn flows (`a3t/tmpl_a3t_agent`),
/// so "the canvas whose flowRef is X" would otherwise pick up some agent's canvas.
pub(crate) async fn flow_canvas(storage: &dyn StorageBackend, flow_ref: &str) -> Option<(String, String, CanvasSpec)> {
    stored_canvases(storage)
        .await
        .into_iter()
        .find(|(_, _, s)| s.flow_ref == flow_ref && s.agent_ref.is_empty())
}

/// A stored canvas by name, as a typed spec.
pub(crate) async fn load_canvas(storage: &dyn StorageBackend, ns: &str, name: &str) -> Result<CanvasSpec, String> {
    let res = storage
        .resources()
        .get(ns, name)
        .await
        .map_err(|e| format!("canvas '{ns}/{name}' not found: {e}"))?;
    if res.type_ref != "canvas" {
        return Err(format!("'{ns}/{name}' is type '{}', not 'canvas'", res.type_ref));
    }
    serde_json::from_value(res.config).map_err(|e| format!("invalid canvas '{ns}/{name}': {e}"))
}

/// Resolve a flow's effective canvas: the inline block, the referenced canvas
/// resource, a standalone canvas that targets this flow, or a default canvas.
pub(crate) async fn resolve_canvas(storage: &dyn StorageBackend, ns: &str, name: &str) -> Result<CanvasSpec, String> {
    resolve_flow_canvas(storage, ns, name).await.map(|(_, spec)| spec)
}

/// [`resolve_canvas`], with the stored canvas it came from (`ns/name`; empty for
/// an inline or default canvas).
pub(crate) async fn resolve_flow_canvas(storage: &dyn StorageBackend, ns: &str, name: &str) -> Result<(String, CanvasSpec), String> {
    let wf = storage
        .workflows()
        .get(ns, name)
        .await
        .map_err(|e| format!("flow '{ns}/{name}' not found: {e}"))?;
    let flow_ref = format!("{ns}/{name}");

    let attachment = wf
        .metadata
        .metadata
        .as_ref()
        .and_then(|m| m.get("a3t"))
        .and_then(|a| a.get("canvas"))
        .cloned();

    let (id, mut spec) = match attachment {
        // No inline/ref on the flow — the canvas owns the flowRef, so look for a
        // standalone canvas resource whose flowRef targets this flow (the
        // K8s-native direction). Fall back to a default canvas if none exists.
        None => match flow_canvas(storage, &flow_ref).await {
            Some((cns, cname, spec)) => (format!("{cns}/{cname}"), spec),
            None => (String::new(), CanvasSpec::default()),
        },
        Some(v) => {
            let att: CanvasAttachment =
                serde_json::from_value(v).map_err(|e| format!("invalid metadata.a3t.canvas: {e}"))?;
            match att {
                CanvasAttachment::Inline { inline } => (String::new(), *inline),
                CanvasAttachment::Ref { r#ref: canvas_ref } => {
                    let (cns, cname) = canvas_ref
                        .split_once('/')
                        .ok_or_else(|| format!("canvas ref must be 'namespace/name', got '{canvas_ref}'"))?;
                    let spec = load_canvas(storage, cns, cname).await?;
                    (canvas_ref.clone(), spec)
                }
            }
        }
    };
    if spec.flow_ref.is_empty() {
        spec.flow_ref = flow_ref;
    }
    Ok((id, spec))
}

/// The canvas a deployment was placed from: its recorded canvas, else its flow's.
pub(crate) async fn deployment_canvas(storage: &dyn StorageBackend, d: &crate::ops::Deployment) -> Result<(String, CanvasSpec), String> {
    if let Some((cns, cname)) = d.canvas.split_once('/') {
        return Ok((d.canvas.clone(), load_canvas(storage, cns, cname).await?));
    }
    let (fns, fname) = d
        .flow_ref
        .split_once('/')
        .ok_or_else(|| format!("deployment {} has no canvas or flow to place", d.id))?;
    resolve_flow_canvas(storage, fns, fname).await
}

/// The runtimes a canvas may be placed on: the runtime policy
/// (`access::eligible_runtimes`) of the project it belongs to — an isolated org
/// or project runs only on its own runtimes, and nothing runs on another org's.
/// An agent's project is the agent's, not its turn flow's.
async fn policy_runtimes(storage: &dyn StorageBackend, spec: &CanvasSpec) -> Vec<RuntimeSpec> {
    eligible_for(spec, collect_runtimes(storage).await).await
}

/// [`policy_runtimes`] over a given list.
pub(crate) async fn eligible_for(spec: &CanvasSpec, runtimes: Vec<RuntimeSpec>) -> Vec<RuntimeSpec> {
    let name = spec.agent_id().or_else(|| spec.flow_ref.split_once('/').map(|(_, n)| n)).unwrap_or_default();
    crate::access::eligible_runtimes(spec.project().unwrap_or("default"), name, runtimes).await
}

pub(crate) async fn compute_placement(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
) -> Result<serde_json::Value, String> {
    compute_placement_with(storage, ns, name, None).await
}

/// Placement with an optional runtime pin applied on top of the stored canvas.
///
/// The override is TRANSIENT: previewing "what if I put it on rt-x" must not
/// rewrite the canvas. `op_deploy_flow` persists the pin only once the deploy
/// has been authorized.
pub(crate) async fn compute_placement_with(
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
    runtime_override: Option<&str>,
) -> Result<serde_json::Value, String> {
    let spec = resolve_canvas(storage, ns, name).await?;
    placement_of(storage, &spec, runtime_override).await
}

/// Where a canvas would land, as plain data (preview and deploy answers).
async fn placement_of(
    storage: &dyn StorageBackend,
    spec: &CanvasSpec,
    runtime_override: Option<&str>,
) -> Result<serde_json::Value, String> {
    let mut spec = spec.clone();
    if let Some(rt) = runtime_override.filter(|r| !r.is_empty()) {
        spec.placement.runtime = Some(rt.to_string());
    }
    let errs = spec.validate();
    if !errs.is_empty() {
        return Err(format!("invalid canvas: {}", errs.join("; ")));
    }
    let runtimes = policy_runtimes(storage, &spec).await;
    let placed = select_runtime(&spec.placement, &runtimes);
    let effective_ns = if !spec.placement.namespace.is_empty() {
        spec.placement.namespace.clone()
    } else {
        placed.map(|r| r.namespace.clone()).unwrap_or_else(|| spec.project().unwrap_or("default").to_string())
    };
    Ok(json!({
        "flow": spec.flow_ref,
        "agent": spec.agent_ref,
        "mode": spec.placement.mode,
        "namespace": effective_ns,
        "selector": spec.placement.runtime_selector,
        "placedRuntime": placed.map(|r| r.name.clone()),
        "matched": placed.is_some(),
        "availableRuntimes": runtimes.iter().map(|r| &r.name).collect::<Vec<_>>(),
        "scaling": spec.lifecycle.scaling,
        "session": spec.lifecycle.session,
    }))
}

async fn list_runtimes(
    State(state): State<Arc<CanvasState>>,
    principal: Option<axum::Extension<flowr_policy::Principal>>,
) -> impl IntoResponse {
    let who = principal.map(|axum::Extension(p)| p).unwrap_or_else(|| flowr_policy::Principal::service("canvas"));
    let runtimes = crate::access::filter_runtimes(&who, collect_runtimes(&*state.storage).await).await;
    Json(json!({ "count": runtimes.len(), "runtimes": runtimes }))
}

/// The published CanvasSpec JSON Schema — the single source of truth the editor
/// scaffolds the full spec from, and the reference for hand-authoring/verification.
async fn canvas_schema() -> impl IntoResponse {
    Json(flowr_types::canvas::canvas_json_schema())
}

/// Live deployment status from the A3T controller (EE). CE has no controller, so
/// this returns an empty list with `controller: false` — the UI shows canvases as
/// registry-only (undeployed) in that case.
async fn list_deployments(State(_state): State<Arc<CanvasState>>) -> impl IntoResponse {
    let url = match std::env::var("A3T_CONTROLLER_URL").ok().filter(|u| !u.is_empty()) {
        Some(u) => u,
        None => return Json(json!({ "controller": false, "canvases": [] })).into_response(),
    };
    let mut req = reqwest::Client::new().get(format!("{}/v1/canvas", url.trim_end_matches('/')));
    if let Ok(tok) = std::env::var("A3T_CONTROLLER_TOKEN") {
        if !tok.is_empty() {
            req = req.bearer_auth(tok);
        }
    }
    match req.send().await {
        Ok(resp) => match resp.json::<serde_json::Value>().await {
            Ok(v) => Json(json!({ "controller": true, "canvases": v.get("canvases").cloned().unwrap_or(json!([])) })).into_response(),
            Err(e) => (axum::http::StatusCode::BAD_GATEWAY, Json(json!({ "controller": true, "error": e.to_string() }))).into_response(),
        },
        Err(e) => (axum::http::StatusCode::BAD_GATEWAY, Json(json!({ "controller": true, "error": e.to_string() }))).into_response(),
    }
}

async fn preview_placement(
    State(state): State<Arc<CanvasState>>,
    Path((ns, name)): Path<(String, String)>,
) -> impl IntoResponse {
    match compute_placement(&*state.storage, &ns, &name).await {
        Ok(p) => Json(p).into_response(),
        Err(e) => (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": e }))).into_response(),
    }
}

async fn deploy_flow(
    State(state): State<Arc<CanvasState>>,
    principal: Option<axum::Extension<flowr_policy::Principal>>,
    Path((ns, name)): Path<(String, String)>,
) -> impl IntoResponse {
    // Deploying places workloads, so it is never anonymous. Refusing outright
    // rather than falling back to a service identity is the same rule the chat
    // route follows: defaulting a privileged action to a shared identity is the
    // identity-collapse trap.
    let Some(axum::Extension(principal)) = principal else {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({ "deployed": false, "error": "authentication required" })),
        )
            .into_response();
    };

    // Authorize against the pool this would actually land in, before anything is
    // pushed anywhere.
    if let Err(denied) = gate_placement(&*state.storage, &principal, &ns, &name).await {
        return denied;
    }

    match compute_placement(&*state.storage, &ns, &name).await {
        Ok(mut p) => {
            let matched = p.get("matched").and_then(|v| v.as_bool()).unwrap_or(false);
            if !matched {
                return (
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({
                        "deployed": false,
                        "error": "no runtime matches the canvas placement selector",
                        "placement": p,
                    })),
                )
                    .into_response();
            }

            // EE: hand the canvas to the A3T controller, which owns the k8s client.
            // flowr itself stays k8s-free — this is an ordinary outbound HTTP call.
            // CE never sets A3T_CONTROLLER_URL, so it falls through to logical placement.
            let controller_url = std::env::var("A3T_CONTROLLER_URL").ok().filter(|u| !u.is_empty());
            if let Some(url) = controller_url {
                match push_to_controller(&url, &*state.storage, &ns, &name).await {
                    Ok(applied) => {
                        if let Some(obj) = p.as_object_mut() {
                            obj.insert("deployed".into(), json!(true));
                            obj.insert("edition".into(), json!("ee"));
                            obj.insert("controller".into(), applied);
                        }
                        match record_flow_deployment(&*state.storage, &principal.id(), &ns, &name).await {
                            Ok(rec) => { if let Some(obj) = p.as_object_mut() { obj.insert("deployment".into(), rec); } }
                            Err(e) => tracing::warn!(error = %e, "deployment not recorded"),
                        }
                        tracing::info!(flow = %format!("{ns}/{name}"), "canvas pushed to controller (EE)");
                        return Json(p).into_response();
                    }
                    Err(e) => {
                        return (
                            axum::http::StatusCode::BAD_GATEWAY,
                            Json(json!({ "deployed": false, "error": format!("controller push failed: {e}"), "placement": p })),
                        )
                            .into_response();
                    }
                }
            }

            // CE (or EE without a controller): logical placement only.
            match record_flow_deployment(&*state.storage, &principal.id(), &ns, &name).await {
                Ok(rec) => { if let Some(obj) = p.as_object_mut() { obj.insert("deployment".into(), rec); } }
                Err(e) => tracing::warn!(error = %e, "deployment not recorded"),
            }
            if let Some(obj) = p.as_object_mut() {
                obj.insert("deployed".into(), json!(true));
                obj.insert("edition".into(), json!("ce"));
                obj.insert(
                    "note".into(),
                    json!("CE logical placement — flow mapped to runtime; EE controller performs container orchestration"),
                );
            }
            tracing::info!(flow = %format!("{ns}/{name}"), "canvas placement resolved (CE)");
            Json(p).into_response()
        }
        Err(e) => (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": e }))).into_response(),
    }
}

/// The Canvas CR name for a flow or canvas name: Kubernetes names are DNS-1123
/// labels (lowercase letters, digits and '-', at most 63), and flow names are
/// `flow_<ns>_<fn>`. A name that had to change gets a short stable hash, so two
/// names that map to the same text (`a_b`, `a-b`) never share a CR. Deploy and
/// undeploy both name the CR with this.
/// Where the controller puts a canvas of A3T project `ns`: every project's in the
/// one Kubernetes namespace A3T runs in (`A3T_CONTROLLER_NAMESPACE`, default
/// `a3t`; decided 15 Nov 2026), its CR named `<project>--<name>` so projects can't
/// collide. A canvas of that namespace itself keeps its plain name.
pub(crate) fn controller_target(ns: &str, name: &str) -> (String, String) {
    let k8s = std::env::var("A3T_CONTROLLER_NAMESPACE").ok().filter(|n| !n.is_empty()).unwrap_or_else(|| "a3t".into());
    let cr = if ns == k8s { cr_name(name) } else { cr_name(&format!("{ns}--{name}")) };
    (k8s, cr)
}

pub(crate) fn cr_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() { out.push(c) } else if !out.ends_with('-') { out.push('-') }
    }
    let out = out.trim_matches('-').to_string();
    if out == name && !out.is_empty() && out.len() <= 63 { return out; }
    // FNV-1a: stable across builds (std's hasher is not).
    let h = name.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    let base: String = out.chars().take(54).collect::<String>().trim_end_matches('-').to_string();
    format!("{}-{:08x}", if base.is_empty() { "canvas" } else { &base }, h as u32)
}

/// Push a canvas spec to the A3T controller's HTTP API (`POST /v1/canvas`) under
/// the CR name `name`. The controller applies the `Canvas` CR → Sandbox; flowr
/// holds no k8s client.
async fn push_spec_to_controller(
    url: &str,
    ns: &str,
    name: &str,
    spec: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (k8s_ns, cr) = controller_target(ns, name);
    let body = json!({ "namespace": k8s_ns, "name": cr, "spec": spec });
    let mut req = reqwest::Client::new()
        .post(format!("{}/v1/canvas", url.trim_end_matches('/')))
        .json(&body);
    if let Ok(tok) = std::env::var("A3T_CONTROLLER_TOKEN") {
        if !tok.is_empty() {
            req = req.bearer_auth(tok);
        }
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let v: serde_json::Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        return Err(format!("controller returned {status}: {v}"));
    }
    Ok(v)
}

/// Deploy-by-flow: resolve the flow's effective canvas, push under the flow name.
async fn push_to_controller(
    url: &str,
    storage: &dyn StorageBackend,
    ns: &str,
    name: &str,
) -> Result<serde_json::Value, String> {
    let spec = resolve_canvas(storage, ns, name).await?;
    let spec_val = serde_json::to_value(spec).map_err(|e| e.to_string())?;
    push_spec_to_controller(url, ns, name, &spec_val).await
}

/// `POST /canvas/canvases/:ns/:name/deploy` — deploy a stored canvas: a flow's,
/// or an agent's (`agentRef`). The deployment is named after what it deploys and
/// placed from THIS canvas, so several agents on one turn flow each keep their
/// own placement, scaling and record. CE records a logical placement; EE also
/// hands the canvas to the controller under the canvas's own CR name.
async fn deploy_canvas_resource(
    State(state): State<Arc<CanvasState>>,
    principal: Option<axum::Extension<flowr_policy::Principal>>,
    Path((ns, name)): Path<(String, String)>,
) -> impl IntoResponse {
    let Some(axum::Extension(principal)) = principal else {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({ "deployed": false, "error": "authentication required" })),
        )
            .into_response();
    };
    if let Err(e) = crate::access::rest_write(&principal, &ns).await {
        return e.into_response();
    }
    let spec = match load_canvas(&*state.storage, &ns, &name).await {
        Ok(s) => s,
        Err(e) => return (axum::http::StatusCode::NOT_FOUND, Json(json!({ "deployed": false, "error": e }))).into_response(),
    };
    if let Err(denied) = gate_spec(&*state.storage, &principal, &spec).await {
        return denied;
    }
    match op_deploy_canvas(&*state.storage, principal.id(), &ns, &name, &spec).await {
        Ok(v) => Json(v).into_response(),
        Err((code, v)) => (code, Json(v)).into_response(),
    }
}

/// Deploy stored canvas `cns/cname` (`spec`). The caller has authorized it
/// ([`gate_spec`]). A preset, an invalid canvas, a missing flow or a placement no
/// runtime takes is refused before anything is pushed or recorded.
pub(crate) async fn op_deploy_canvas(
    storage: &dyn StorageBackend,
    by: &str,
    cns: &str,
    cname: &str,
    spec: &CanvasSpec,
) -> Result<serde_json::Value, (axum::http::StatusCode, serde_json::Value)> {
    use axum::http::StatusCode;
    let refuse = |code: StatusCode, e: String| (code, json!({ "deployed": false, "error": e }));
    if spec.is_preset() {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY,
            format!("'{cns}/{cname}' is a preset: copy it for a flow or an agent, then deploy the copy")));
    }
    let mut p = placement_of(storage, spec, None).await.map_err(|e| refuse(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    if let Some((fns, fname)) = spec.flow_ref.split_once('/') {
        if storage.workflows().get(fns, fname).await.is_err() {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, format!("its flow {} does not exist", spec.flow_ref)));
        }
    }
    if !p.get("matched").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, json!({
            "deployed": false, "error": "no runtime matches the canvas placement selector", "placement": p,
        })));
    }
    let canvas = format!("{cns}/{cname}");
    let controller = match std::env::var("A3T_CONTROLLER_URL").ok().filter(|u| !u.is_empty()) {
        Some(url) => {
            let body = serde_json::to_value(spec).unwrap_or(json!({}));
            Some(push_spec_to_controller(&url, cns, cname, &body).await
                .map_err(|e| refuse(StatusCode::BAD_GATEWAY, format!("controller push failed: {e}")))?)
        }
        None => None,
    };
    let rec = record_deployment(storage, by, &canvas, spec, None).await.map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let id = rec.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    if controller.is_some() {
        // The CR is this canvas's own, not the flow's: say so on the record, for undeploy (CA-36).
        let (k, c) = controller_target(cns, cname);
        crate::ops::set_controller_cr(storage, &id, &format!("{k}/{c}")).await.map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    let deployment = crate::ops::deployment_by_id(storage, &id).await.map(|d| serde_json::to_value(d).unwrap_or_default()).unwrap_or(rec);
    if let Some(obj) = p.as_object_mut() {
        obj.insert("deployed".into(), json!(true));
        obj.insert("edition".into(), json!(if controller.is_some() { "ee" } else { "ce" }));
        obj.insert("canvas".into(), json!(canvas));
        obj.insert("deployment".into(), deployment);
        if let Some(c) = controller {
            obj.insert("controller".into(), c);
        } else {
            obj.insert("note".into(), json!("CE logical placement — mapped to its runtime; the EE controller runs the instances"));
        }
    }
    tracing::info!(canvas = %canvas, flow = %spec.flow_ref, agent = %spec.agent_ref, "canvas deployed");
    Ok(p)
}

// ── Agents as deploy targets ──
//
// An agent is deployed through a canvas of its own: `agentRef = <project>/<id>`,
// `flowRef` = the turn flow it runs on (its `variables.target`, default
// `a3t/tmpl_a3t_agent`). The canvas is the only record of the binding; it lives
// in the agent's project and is found by its `agentRef`, never by name.

/// The agent's turn flow when its record names none.
pub const AGENT_TURN_FLOW: &str = "a3t/tmpl_a3t_agent";

/// What deploying an agent needs from its record.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeployAgent {
    pub id: String,
    pub name: String,
    pub project: String,
    pub org_id: String,
    /// The flow every turn of it runs (`ns/name`).
    pub turn_flow: String,
    /// `session` | `ephemeral` | `persistent` | `reactive` (an ephemeral agent keeps no memory).
    pub mode: String,
}

impl DeployAgent {
    /// From an `agent_configs` row.
    pub(crate) fn from_row(row: &serde_json::Value) -> Option<Self> {
        let s = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let id = s("id");
        if id.is_empty() {
            return None;
        }
        let vars: serde_json::Value = serde_json::from_str(&s("variables")).unwrap_or_default();
        let target = vars.get("target").and_then(|v| v.as_str()).map(str::trim).filter(|t| !t.is_empty());
        let turn_flow = match target {
            Some(t) if t.contains('/') => t.to_string(),
            Some(t) => format!("a3t/{t}"),
            None => AGENT_TURN_FLOW.to_string(),
        };
        let project = Some(s("namespace")).filter(|p| !p.is_empty()).unwrap_or_else(|| "default".into());
        let mode = Some(s("mode")).filter(|m| !m.is_empty()).unwrap_or_else(|| "session".into());
        Some(Self { name: Some(s("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone()), id, project, org_id: s("org_id"), turn_flow, mode })
    }

    pub(crate) fn agent_ref(&self) -> String {
        format!("{}/{}", self.project, self.id)
    }

    /// The name a new canvas for it gets, by the ID standard (a3t/NAMING.md):
    /// `cnv_<namespace>_<function>` — the agent's function is its id less
    /// `agent_<namespace>_`, and the namespace is written with `_` for `-`.
    pub(crate) fn canvas_name(&self) -> String {
        let snake = |t: &str| -> String { t.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect() };
        let ns = snake(&self.project);
        let id = snake(&self.id);
        let function = id.strip_prefix(&format!("agent_{ns}_")).or_else(|| id.strip_prefix("agent_")).unwrap_or(&id);
        format!("cnv_{ns}_{function}")
    }

    /// `base` made this agent's canvas: its turn flow, its ref, never shared.
    pub(crate) fn bind(&self, base: &CanvasSpec) -> Result<CanvasSpec, String> {
        let mut spec = base.clone();
        spec.flow_ref = self.turn_flow.clone();
        spec.agent_ref = self.agent_ref();
        spec.shared = false;
        if spec.description.trim().is_empty() {
            spec.description = format!("Deployment of agent {}", self.name);
        }
        let errs = spec.validate();
        if errs.is_empty() { Ok(spec) } else { Err(format!("invalid canvas: {}", errs.join("; "))) }
    }
}

async fn agent_for_deploy(storage: &dyn StorageBackend, id: &str) -> Result<DeployAgent, (axum::http::StatusCode, String)> {
    use crate::handlers::call_lancedb::{query_platform_table, sql_quote};
    let rows = query_platform_table(storage, "agent_configs", Some(format!("id = {}", sql_quote(id))), 1)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    rows.first().and_then(DeployAgent::from_row).ok_or_else(|| (axum::http::StatusCode::NOT_FOUND, format!("no agent {id:?}")))
}

/// The canvas that deploys agent `id`, wherever it is stored.
pub(crate) async fn agent_canvas(storage: &dyn StorageBackend, id: &str) -> Option<(String, String, CanvasSpec)> {
    stored_canvases(storage).await.into_iter().find(|(_, _, s)| s.agent_id() == Some(id))
}

/// Everything the console shows about deploying agent `a`: its canvas, where
/// that lands, its live deployment, and the ONE memory space every instance of
/// it reads and writes (scaling adds instances, never memories).
async fn agent_deploy_view(storage: &dyn StorageBackend, a: &DeployAgent) -> serde_json::Value {
    let canvas = agent_canvas(storage, &a.id).await;
    let placement = match &canvas {
        Some((_, _, spec)) => placement_of(storage, spec, None).await.unwrap_or_else(|e| json!({ "error": e })),
        None => serde_json::Value::Null,
    };
    crate::ops::load(storage).await;
    let deployment = crate::ops::deployment_of_agent(&a.id);
    let memory = agent_memory(a, crate::agent_space::space_of(storage, &a.id).await.as_ref());
    json!({
        "agent": { "id": a.id, "name": a.name, "project": a.project, "agentRef": a.agent_ref(), "flowRef": a.turn_flow },
        "canvas": canvas.map(|(ns, name, spec)| json!({ "namespace": ns, "name": name, "summary": preset_summary(&ns, &name, &spec), "spec": spec })),
        "placement": placement,
        "deployment": deployment,
        "memory": memory,
        "presets": op_list_presets(storage).await.get("presets").cloned().unwrap_or(json!([])),
    })
}

/// The memory every instance of agent `a` reads and writes, as its turns resolve
/// it (`call_agent.rs`, phase 3): its own space (`agent_memory`) if it has one;
/// else, on the A3T turn flow, the namespace that flow names — the agent's id —
/// in the engine's default memory ADB; none for an ephemeral agent. A turn flow
/// of its own sets its memory itself (`source: flow`).
pub(crate) fn agent_memory(a: &DeployAgent, own: Option<&crate::agent_space::Space>) -> serde_json::Value {
    let default_ns = crate::agent_space::default_namespace(&a.project, &a.id);
    if let Some(sp) = own {
        return json!({ "resource": sp.resource, "namespace": sp.namespace, "own": true, "source": "own" });
    }
    if a.turn_flow == AGENT_TURN_FLOW {
        if a.mode == "ephemeral" {
            return json!({ "resource": null, "namespace": null, "own": false, "source": "off", "defaultNamespace": default_ns });
        }
        // tmpl_a3t_agent: memory_namespace = its space // its id, in the core's
        // memory_resource (system/tmpl_system_agent_engine: a3t/db_a3t_adb).
        return json!({ "resource": AGENT_TURN_MEMORY, "namespace": a.id, "own": false, "source": "agent", "defaultNamespace": default_ns });
    }
    json!({ "resource": null, "namespace": null, "own": false, "source": "flow", "defaultNamespace": default_ns })
}

/// The memory ADB the core agent uses when an agent names none
/// (`system/tmpl_system_agent_engine`, `memory_resource`).
pub const AGENT_TURN_MEMORY: &str = "a3t/db_a3t_adb";

fn principal_of(p: Option<axum::Extension<flowr_policy::Principal>>) -> Option<flowr_policy::Principal> {
    p.map(|axum::Extension(p)| p)
}

fn http_err(code: axum::http::StatusCode, e: impl Into<String>) -> axum::response::Response {
    (code, Json(json!({ "error": e.into() }))).into_response()
}

/// `GET /canvas/agents/:id` — the agent's deployment, as [`agent_deploy_view`].
async fn get_agent_deploy(
    State(state): State<Arc<CanvasState>>,
    principal: Option<axum::Extension<flowr_policy::Principal>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let Some(principal) = principal_of(principal) else { return http_err(axum::http::StatusCode::UNAUTHORIZED, "authentication required") };
    let a = match agent_for_deploy(&*state.storage, &id).await { Ok(a) => a, Err((c, e)) => return http_err(c, e) };
    if !crate::access::can_read_item(&principal, flowr_policy::namespace::ItemKind::Agent, &a.project, &a.name, "").await {
        return http_err(axum::http::StatusCode::NOT_FOUND, format!("no agent {id:?}"));
    }
    Json(agent_deploy_view(&*state.storage, &a).await).into_response()
}

/// Make or change agent `a`'s canvas. Body: `{ from?: "ns/name", spec?: {…} }` —
/// `spec` replaces the whole canvas (the designer's form), `from` copies a
/// preset's shape; neither keeps the canvas it has, or a default one (shared
/// pool, one instance). Whatever the body says, it deploys this agent on its turn
/// flow.
pub(crate) async fn op_put_agent_canvas(
    storage: &dyn StorageBackend,
    a: &DeployAgent,
    body: &serde_json::Value,
) -> Result<(String, String, CanvasSpec), String> {
    let existing = agent_canvas(storage, &a.id).await;
    let spec = planned_agent_canvas(storage, a, body, existing.as_ref().map(|(_, _, s)| s)).await?;
    let cfg = serde_json::to_value(&spec).unwrap_or(json!({}));
    let (ns, name) = match existing {
        Some((ns, name, _)) => {
            storage.resources().update(&ns, &name, cfg).await.map_err(|e| format!("failed to update canvas: {e}"))?;
            (ns, name)
        }
        None => {
            let (ns, name) = (a.project.clone(), a.canvas_name());
            let resource = flowr_types::Resource::new(name.clone(), "canvas", cfg)
                .with_namespace(ns.clone())
                .with_description(spec.description.clone());
            storage.resources().create(resource).await.map_err(|e| format!("failed to store canvas: {e}"))?;
            (ns, name)
        }
    };
    Ok((ns, name, spec))
}

/// The canvas agent `a` gets from `body` — `spec` (the whole canvas), else
/// `from` (a preset's shape), else what it has (`existing`), else the default —
/// with `runtime` (a pool chosen by name) pinned on top, bound to the agent.
/// Nothing is written: the gate decides on exactly this before anything is.
pub(crate) async fn planned_agent_canvas(
    storage: &dyn StorageBackend,
    a: &DeployAgent,
    body: &serde_json::Value,
    existing: Option<&CanvasSpec>,
) -> Result<CanvasSpec, String> {
    let mut base: CanvasSpec = if let Some(full) = body.get("spec").filter(|v| v.is_object()) {
        serde_json::from_value(full.clone()).map_err(|e| format!("not a valid canvas spec: {e}"))?
    } else if let Some(from) = body.get("from").and_then(|v| v.as_str()).filter(|f| !f.is_empty()) {
        let (pns, pname) = from.split_once('/').ok_or_else(|| format!("from must be 'namespace/name', got '{from}'"))?;
        let mut shape = load_canvas(storage, pns, pname).await?;
        // A copy takes the preset's shape, not its words or binding.
        shape.description = String::new();
        shape
    } else if let Some(spec) = existing {
        spec.clone()
    } else {
        CanvasSpec::default()
    };
    if let Some(rt) = body.get("runtime").and_then(|v| v.as_str()).filter(|r| !r.is_empty()) {
        base.placement.runtime = Some(rt.to_string());
    }
    a.bind(&base)
}

/// Whether a deploy body changes the canvas (else the agent's own is deployed as it is).
fn changes_canvas(body: &serde_json::Value) -> bool {
    ["spec", "from", "runtime"].iter().any(|k| body.get(*k).is_some_and(|v| !v.is_null()))
}

/// The `flow:deploy` request for deploying agent `id` with `body` (as
/// `POST /canvas/agents/:id/deploy` takes it): decided on the placement its
/// canvas would actually get. ONE builder for HTTP, direct MCP and the agent
/// loop. `None`: no such agent, an invalid canvas, or no runtime takes it — the
/// deploy itself reports which.
pub(crate) async fn agent_deploy_request(
    storage: &dyn StorageBackend,
    principal: &flowr_policy::Principal,
    id: &str,
    body: &serde_json::Value,
) -> Option<(flowr_policy::ExecutionRequest, RuntimeSpec, String, String)> {
    let a = agent_for_deploy(storage, id).await.ok()?;
    let existing = agent_canvas(storage, id).await;
    let spec = planned_agent_canvas(storage, &a, body, existing.as_ref().map(|(_, _, s)| s)).await.ok()?;
    let (rt, eff_ns, mode) = spec_target(storage, &spec, None).await?;
    Some((placement_request(principal, &rt, &eff_ns, &mode, body), rt, eff_ns, mode))
}

/// Deploy agent `id` (the caller has gated it, [`agent_deploy_request`]): its
/// canvas made or changed from `body` first when `body` asks, then placed.
pub(crate) async fn op_deploy_agent(
    storage: &dyn StorageBackend,
    by: &str,
    id: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, (axum::http::StatusCode, serde_json::Value)> {
    use axum::http::StatusCode;
    let a = agent_for_deploy(storage, id).await.map_err(|(c, e)| (c, json!({ "deployed": false, "error": e })))?;
    let (ns, name, spec) = match agent_canvas(storage, id).await {
        Some(found) if !changes_canvas(body) => found,
        _ => op_put_agent_canvas(storage, &a, body)
            .await
            .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, json!({ "deployed": false, "error": e })))?,
    };
    let mut v = op_deploy_canvas(storage, by, &ns, &name, &spec).await?;
    v["agent"] = agent_deploy_view(storage, &a).await;
    Ok(v)
}

/// `PUT /canvas/agents/:id` — make or change the agent's canvas ([`op_put_agent_canvas`]).
/// Configuration only: a deployed agent picks it up on its next deploy.
async fn put_agent_canvas(
    State(state): State<Arc<CanvasState>>,
    principal: Option<axum::Extension<flowr_policy::Principal>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> axum::response::Response {
    let Some(principal) = principal_of(principal) else { return http_err(axum::http::StatusCode::UNAUTHORIZED, "authentication required") };
    let a = match agent_for_deploy(&*state.storage, &id).await { Ok(a) => a, Err((c, e)) => return http_err(c, e) };
    if let Err(e) = crate::access::rest_write(&principal, &a.project).await {
        return e.into_response();
    }
    let body = body.map(|Json(b)| b).unwrap_or(json!({}));
    if let Err(e) = op_put_agent_canvas(&*state.storage, &a, &body).await {
        return http_err(axum::http::StatusCode::UNPROCESSABLE_ENTITY, e);
    }
    Json(agent_deploy_view(&*state.storage, &a).await).into_response()
}

/// `POST /canvas/agents/:id/deploy` — deploy the agent: its canvas (made first,
/// from the body as `PUT` takes it, when it has none — so an agent with no
/// canvas deploys on the default shape), gated and placed like any canvas.
async fn deploy_agent(
    State(state): State<Arc<CanvasState>>,
    principal: Option<axum::Extension<flowr_policy::Principal>>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> axum::response::Response {
    let Some(principal) = principal_of(principal) else { return http_err(axum::http::StatusCode::UNAUTHORIZED, "authentication required") };
    let storage = &*state.storage;
    let a = match agent_for_deploy(storage, &id).await { Ok(a) => a, Err((c, e)) => return http_err(c, e) };
    if let Err(e) = crate::access::rest_write(&principal, &a.project).await {
        return e.into_response();
    }
    let body = body.map(|Json(b)| b).unwrap_or(json!({}));
    // Decided on the placement it would get, before its canvas is written.
    let existing = agent_canvas(storage, &id).await;
    let spec = match planned_agent_canvas(storage, &a, &body, existing.as_ref().map(|(_, _, s)| s)).await {
        Ok(s) => s,
        Err(e) => return http_err(axum::http::StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    if let Err(denied) = gate_spec(storage, &principal, &spec).await {
        return denied;
    }
    match op_deploy_agent(storage, principal.id(), &id, &body).await {
        Ok(v) => Json(v).into_response(),
        Err((code, v)) => (code, Json(v)).into_response(),
    }
}

#[cfg(test)]
mod agent_deploy_tests {
    use super::*;

    #[test]
    fn an_agent_row_names_its_turn_flow_and_project() {
        let row = json!({ "id": "agt-7", "name": "Refunds", "namespace": "acme-web", "org_id": "acme",
            "variables": "{\"target\":\"acme-web/flow_acme_turn\"}" });
        let a = DeployAgent::from_row(&row).unwrap();
        assert_eq!((a.turn_flow.as_str(), a.project.as_str(), a.agent_ref()), ("acme-web/flow_acme_turn", "acme-web", "acme-web/agt-7".to_string()));
        assert_eq!(a.canvas_name(), "cnv_acme_web_agt_7");
        let std = DeployAgent::from_row(&json!({ "id": "agent_jay_demo_helpdesk", "namespace": "jay-demo", "org_id": "o" })).unwrap();
        assert_eq!(std.canvas_name(), "cnv_jay_demo_helpdesk", "cnv_<namespace>_<function>");
        let plain = DeployAgent::from_row(&json!({ "id": "agt-8", "variables": "{}" })).unwrap();
        assert_eq!((plain.turn_flow.as_str(), plain.project.as_str(), plain.name.as_str()), (AGENT_TURN_FLOW, "default", "agt-8"));
        let bare = DeployAgent::from_row(&json!({ "id": "agt-9", "variables": "{\"target\":\"tmpl_x\"}" })).unwrap();
        assert_eq!(bare.turn_flow, "a3t/tmpl_x");
        assert!(DeployAgent::from_row(&json!({ "name": "no id" })).is_none());
    }

    #[test]
    fn the_deploy_view_names_the_memory_its_turns_use() {
        let a = DeployAgent::from_row(&json!({ "id": "agt-7", "namespace": "acme" })).unwrap();
        let own = crate::agent_space::Space { agent_id: "agt-7".into(), org_id: "acme".into(), resource: "a3t/db_a3t_adb".into(), namespace: "acme--agt-7".into() };
        assert_eq!(agent_memory(&a, Some(&own))["namespace"], json!("acme--agt-7"));
        let m = agent_memory(&a, None);
        assert_eq!((m["namespace"].as_str(), m["resource"].as_str(), m["source"].as_str()), (Some("agt-7"), Some(AGENT_TURN_MEMORY), Some("agent")));
        let eph = DeployAgent::from_row(&json!({ "id": "agt-8", "mode": "ephemeral" })).unwrap();
        assert_eq!(agent_memory(&eph, None)["source"], json!("off"));
        let custom = DeployAgent::from_row(&json!({ "id": "agt-9", "variables": "{\"target\":\"acme/flow_acme_turn\"}" })).unwrap();
        assert_eq!(agent_memory(&custom, None)["source"], json!("flow"));
    }

    #[test]
    fn binding_makes_it_this_agents_own_canvas_whatever_the_shape_said() {
        let a = DeployAgent::from_row(&json!({ "id": "agt-7", "name": "Refunds", "namespace": "acme-web" })).unwrap();
        let mut preset = CanvasSpec { shared: true, flow_ref: "other/flow".into(), agent_ref: "other/agt-1".into(), ..Default::default() };
        preset.lifecycle.scaling.min = 2;
        preset.lifecycle.scaling.max = 5;
        let spec = a.bind(&preset).unwrap();
        assert_eq!((spec.flow_ref.as_str(), spec.agent_ref.as_str(), spec.shared), (AGENT_TURN_FLOW, "acme-web/agt-7", false));
        assert_eq!((spec.lifecycle.scaling.min, spec.lifecycle.scaling.max), (2, 5), "the shape is kept");
        assert_eq!(spec.description, "Deployment of agent Refunds");
        assert_eq!(spec.project(), Some("acme-web"), "placed by the agent's project, not its turn flow's");
        preset.lifecycle.scaling.max = 1;
        assert!(a.bind(&preset).is_err(), "max below min is refused");
    }

    const TURN: &str = "document:\n  dsl: 1.0.3\n  namespace: a3t\n  name: tmpl_a3t_agent\n  version: 1.0.0\ndo:\n- hi:\n    set:\n      ok: true\n";

    /// Two agents on one turn flow are two deployments, each placed and scaled by
    /// its own canvas — and neither is the flow's canvas.
    #[tokio::test]
    async fn agents_on_one_turn_flow_deploy_apart() {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::init_storage_with(dir.path().to_str().unwrap(), false).await.unwrap();
        let s = &*storage;
        s.workflows().register(flowr_types::WorkflowRecord::from_yaml(TURN).unwrap()).await.unwrap();
        op_create_runtime(s, "a3t", "rt-a", &serde_json::Map::new(), None).await.unwrap();
        let mut big = serde_json::Map::new();
        big.insert("tier".into(), json!("big"));
        op_create_runtime(s, "a3t", "rt-big", &big, None).await.unwrap();
        // A preset: 2–6 instances on the big runtime, isolated.
        let mut preset = CanvasSpec { shared: true, description: "big".into(), ..Default::default() };
        preset.placement.mode = flowr_types::canvas::PlacementMode::Isolated;
        preset.placement.runtime_selector.insert("tier".into(), "big".into());
        preset.lifecycle.scaling.min = 2;
        preset.lifecycle.scaling.max = 6;
        s.resources().create(flowr_types::Resource::new("cnv_a3t_big".to_string(), "canvas", serde_json::to_value(&preset).unwrap())
            .with_namespace("a3t".to_string())).await.unwrap();

        let a1 = DeployAgent::from_row(&json!({ "id": "agt-one", "name": "One", "namespace": "a3t" })).unwrap();
        let a2 = DeployAgent::from_row(&json!({ "id": "agt-two", "name": "Two", "namespace": "a3t" })).unwrap();
        let (n1, c1, s1) = op_put_agent_canvas(s, &a1, &json!({})).await.unwrap();
        let (n2, c2, s2) = op_put_agent_canvas(s, &a2, &json!({ "from": "a3t/cnv_a3t_big" })).await.unwrap();
        assert_eq!((c1.as_str(), c2.as_str()), ("cnv_a3t_agt_one", "cnv_a3t_agt_two"));
        assert_eq!((s2.lifecycle.scaling.min, s2.lifecycle.scaling.max, s2.shared), (2, 6, false), "the preset's shape, as its own copy");
        assert!(flow_canvas(s, AGENT_TURN_FLOW).await.is_none(), "an agent's canvas is never the turn flow's");
        // Asking again changes the same canvas, it does not add one.
        let (_, again, _) = op_put_agent_canvas(s, &a1, &json!({})).await.unwrap();
        assert_eq!(again, c1);

        let d1 = op_deploy_canvas(s, "ada", &n1, &c1, &s1).await.unwrap();
        let d2 = op_deploy_canvas(s, "ada", &n2, &c2, &s2).await.unwrap();
        assert_eq!(d1["placedRuntime"], json!("rt-a"));
        assert_eq!(d2["placedRuntime"], json!("rt-big"));
        let (r1, r2) = (&d1["deployment"], &d2["deployment"]);
        assert_eq!((r1["kind"].as_str(), r1["target"].as_str(), r1["canvas"].as_str()), (Some("agent"), Some("agt-one"), Some("a3t/cnv_a3t_agt_one")));
        assert_eq!((r2["target"].as_str(), r2["runtime"].as_str(), r2["mode"].as_str()), (Some("agt-two"), Some("rt-big"), Some("isolated")));

        // A restart re-places each from ITS canvas (not the first canvas on the flow).
        let again = crate::ops::restart(s, "agent.agt-two", "ada").await.unwrap();
        assert_eq!(again["deployment"]["runtime"], json!("rt-big"));
        assert_eq!(again["deployment"]["canvas"], json!("a3t/cnv_a3t_agt_two"));

        // A preset is not deployed; a canvas whose flow is gone is refused.
        assert!(op_deploy_canvas(s, "ada", "a3t", "cnv_a3t_big", &preset).await.is_err());
        let mut gone = s1.clone();
        gone.flow_ref = "a3t/nope".into();
        assert!(op_deploy_canvas(s, "ada", &n1, &c1, &gone).await.is_err());
    }
}

#[cfg(test)]
mod cr_name_tests {
    use super::cr_name;
    #[test]
    fn names_are_dns_1123_and_distinct() {
        assert_eq!(cr_name("ops-ping"), "ops-ping");
        let a = cr_name("flow_default_refund");
        assert!(a.starts_with("flow-default-refund-") && a.len() <= 63, "{a}");
        assert_ne!(cr_name("a_b"), cr_name("a-b"));
        assert_eq!(cr_name("a_b"), cr_name("a_b"));
        let long = cr_name(&"x_".repeat(60));
        assert!(long.len() <= 63 && long.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'), "{long}");
        assert!(!cr_name("___").starts_with('-'));
    }
}
