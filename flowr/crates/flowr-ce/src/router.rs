//! The router (`.ai/A3T_CLUSTER_ARCHITECTURE.md` §10, G1): which pool a run goes to.
//!
//! Rules, first match wins:
//! 1. `gateway` — the gateway flow (`system-gateway/*`) runs in pool `gateway`, the
//!    only pool holding downstream credentials.
//! 1a. `agent` — a turn of a DEPLOYED agent (the run's `session_id` is
//!    `<agent-id>:…` and the agent's deployment runs this flow) goes where that
//!    deployment is: its isolated sandbox (`canvas/<cr>`), else its runtime —
//!    the first with a live worker. Agents share turn flows (`a3t/tmpl_a3t_agent`,
//!    a platform flow), so the flow alone can never say where one agent runs.
//!    An agent that is not deployed, or whose pools have no live worker, falls
//!    through to the rules below like any other run of its flow.
//! 2. `platform` — A3T's own flows (`a3t`, `system`, `a3t-*`, `system-*`) run on the
//!    console pool (`default`): they read and write the platform store.
//! 3. `canvas` / `deployment` / `default_pool` — a canvas sandbox, else a runtime the
//!    flow is deployed on, else `FLOWR_DEFAULT_POOL`: the first with a live worker.
//! 4. `fallback` — `default`.
//!
//! RT-12: a project of an org that runs on its own runtimes only ("isolated")
//! never uses `FLOWR_DEFAULT_POOL` or the `default` fallback, which are shared:
//! with no live runtime of its own it waits in pool `isolated`, which no shared
//! worker claims, until it is deployed on one.
//!
//! A process that keeps its own store and serves no gateway (a canvas sandbox or a
//! CE install) is the only worker there: its runs go to a pool it claims (`alone`).

use flowr_storage::engine::DEFAULT_POOL;

/// The gateway's pool and the namespace of its flows.
pub const GATEWAY_POOL: &str = "gateway";
pub const GATEWAY_NAMESPACE: &str = "system-gateway";
/// Where an isolated project's run waits for a runtime of its own (RT-12).
pub const ISOLATED_POOL: &str = "isolated";

/// A routing decision: the pool, and the rule that chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub pool: String,
    pub rule: &'static str,
}

impl Route {
    fn new(pool: impl Into<String>, rule: &'static str) -> Self {
        Self { pool: pool.into(), rule }
    }
}

/// The engine's pool router (installed with `flowr_storage::engine::set_pool_router`).
pub(crate) fn route(namespace: &str, flow: &str, input: &serde_json::Value) -> String {
    decide(namespace, flow, agent_of_input(input)).pool
}

/// The agent a run is a turn of: the `<agent-id>` of its `session_id`
/// (`<agent-id>:<conversation>`), as every agent turn is started.
pub(crate) fn agent_of_input(input: &serde_json::Value) -> Option<&str> {
    input.get("session_id").and_then(|v| v.as_str()).and_then(crate::agent_space::agent_of_session)
}

/// Where a run of `namespace/flow` (a turn of `agent`, if any) goes, and why.
pub fn decide(namespace: &str, flow: &str, agent: Option<&str>) -> Route {
    let agent_pools = agent
        .and_then(crate::ops::deployment_of_agent)
        .map(|d| agent_pools(&d, &format!("{namespace}/{flow}")))
        .unwrap_or_default();
    let shared = shared_route(namespace, flow, &agent_pools, &|p| crate::engine_remote::pool_is_live(p), &deployed_on, &crate::access::isolated);
    if shared.rule == "isolated_wait" {
        tracing::warn!(namespace, flow, "router: an isolated project's flow is not deployed on a live runtime of its own; it waits in pool `isolated` (deploy it on its runtime)");
    }
    if shared.rule == "fallback" {
        // No candidate pool has a live worker (none deployed, or its workers are
        // down or not started yet): the run waits in `default` until one claims it.
        tracing::warn!(namespace, flow, pool = %shared.pool, "router: no live pool for this flow; it waits in the default pool");
    }
    let alone = !crate::engine_remote_enabled() && std::env::var("FLOWR_ENGINE_TOKEN").map_or(true, |t| t.is_empty());
    if alone {
        let mine = crate::engine_worker::worker_pools();
        if !mine.is_empty() && !mine.contains(&shared.pool) {
            return Route::new(mine[0].clone(), "alone");
        }
    }
    shared
}

/// The pools a deployed agent's turns of `flow_ref` may run in, best first: its
/// own sandbox (an isolated canvas the controller runs as `canvas/<ns>/<cr>`),
/// then its runtime. None when the deployment is not this flow's (an agent whose
/// turn flow changed since it was deployed runs like an undeployed one).
pub(crate) fn agent_pools(d: &crate::ops::Deployment, flow_ref: &str) -> Vec<String> {
    if d.kind != "agent" || d.flow_ref != flow_ref {
        return Vec::new();
    }
    let mut pools = Vec::new();
    if d.mode == "isolated" && !d.controller_cr.is_empty() {
        pools.push(format!("canvas/{}", d.controller_cr));
    }
    if !d.runtime.is_empty() && !d.runtime.starts_with('(') {
        pools.push(d.runtime.clone());
    }
    pools
}

fn deployed_on(flow_ref: &str) -> Vec<String> {
    // The flow's own deployments only: an agent deployed on a shared turn flow
    // must not move every other agent's (and the flow's own) runs onto its runtime.
    crate::ops::deployments_of_flow(flow_ref)
        .into_iter()
        .filter(|d| d.kind == "flow")
        .map(|d| d.runtime)
        .filter(|r| !r.is_empty() && !r.starts_with('('))
        .collect()
}

/// The rules shared by every process (no local-store special case). `live` and
/// `deployed` are passed in so the rules can be tested without a store.
pub(crate) fn shared_route(namespace: &str, flow: &str, agent_pools: &[String], live: &dyn Fn(&str) -> bool, deployed: &dyn Fn(&str) -> Vec<String>, isolated: &dyn Fn(&str) -> bool) -> Route {
    if namespace == GATEWAY_NAMESPACE {
        return Route::new(GATEWAY_POOL, "gateway");
    }
    if let Some(p) = agent_pools.iter().find(|p| live(p)) {
        return Route::new(p.clone(), "agent");
    }
    if is_platform(namespace) {
        return Route::new(DEFAULT_POOL, "platform");
    }
    let flow_ref = format!("{namespace}/{flow}");
    let mut candidates: Vec<(String, &'static str)> = vec![(format!("canvas/{flow_ref}"), "canvas")];
    candidates.extend(deployed(&flow_ref).into_iter().map(|r| (r, "deployment")));
    let own_only = isolated(namespace);
    if !own_only {
        if let Some(p) = std::env::var("FLOWR_DEFAULT_POOL").ok().filter(|p| !p.is_empty()) {
            candidates.push((p, "default_pool"));
        }
    }
    candidates
        .into_iter()
        .find(|(p, _)| live(p))
        .map(|(p, rule)| Route::new(p, rule))
        .unwrap_or_else(|| if own_only { Route::new(ISOLATED_POOL, "isolated_wait") } else { Route::new(DEFAULT_POOL, "fallback") })
}

pub(crate) fn is_platform(namespace: &str) -> bool {
    matches!(namespace, "a3t" | "system") || namespace.starts_with("a3t-") || namespace.starts_with("system-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Vec<String> {
        vec![]
    }

    #[test]
    fn gateway_flows_go_to_the_gateway_pool_before_the_platform_rule() {
        let r = shared_route(GATEWAY_NAMESPACE, "call", &[], &|_| true, &none, &|_| false);
        assert_eq!(r, Route::new("gateway", "gateway"));
        assert_eq!(shared_route("system-x", "f", &[], &|_| true, &none, &|_| false), Route::new("default", "platform"));
        assert_eq!(shared_route("a3t", "a3t-projects", &[], &|_| true, &none, &|_| false), Route::new("default", "platform"));
    }

    #[test]
    fn user_flows_go_to_the_first_live_candidate() {
        let deployed = |f: &str| if f == "acme/pay" { vec!["worker".to_string()] } else { vec![] };
        assert_eq!(shared_route("acme", "pay", &[], &|p| p == "worker", &deployed, &|_| false), Route::new("worker", "deployment"));
        assert_eq!(shared_route("acme", "pay", &[], &|p| p == "canvas/acme/pay", &deployed, &|_| false), Route::new("canvas/acme/pay", "canvas"));
        assert_eq!(shared_route("acme", "pay", &[], &|_| false, &deployed, &|_| false), Route::new("default", "fallback"));
    }

    fn dep(target: &str, mode: &str, runtime: &str, cr: &str) -> crate::ops::Deployment {
        let now = chrono::Utc::now();
        crate::ops::Deployment {
            id: format!("agent.{target}"), kind: "agent".into(), target: target.into(), flow_ref: "a3t/tmpl_a3t_agent".into(),
            agent_ref: format!("acme/{target}"), canvas: format!("acme/cnv_acme_{target}"), controller_cr: cr.into(),
            runtime: runtime.into(), namespace: "a3t".into(), mode: mode.into(), state: "active".into(),
            paused_response: None, paused_by: None, paused_at: None, pause_reason: None,
            deployed_by: "ada".into(), deployed_at: now, updated_at: now,
        }
    }

    #[test]
    fn a_deployed_agents_turns_go_to_its_pool_and_an_undeployed_ones_stay() {
        let flow = "a3t/tmpl_a3t_agent";
        let one = agent_pools(&dep("agt-1", "isolated", "rt-a", "a3t/acme--cnv-acme-agt-1"), flow);
        assert_eq!(one, vec!["canvas/a3t/acme--cnv-acme-agt-1".to_string(), "rt-a".to_string()]);
        let live = |p: &str| p == "canvas/a3t/acme--cnv-acme-agt-1" || p == "rt-b";
        // Deployed: its sandbox, though the turn flow is a platform flow.
        assert_eq!(shared_route("a3t", "tmpl_a3t_agent", &one, &live, &none, &|_| false), Route::new("canvas/a3t/acme--cnv-acme-agt-1", "agent"));
        // Not deployed: the console pool, as before.
        assert_eq!(shared_route("a3t", "tmpl_a3t_agent", &[], &live, &none, &|_| false), Route::new("default", "platform"));
        // Deployed, but no live worker in its pools yet: it still runs (console).
        assert_eq!(shared_route("a3t", "tmpl_a3t_agent", &one, &|_| false, &none, &|_| false), Route::new("default", "platform"));
    }

    #[test]
    fn two_agents_on_one_turn_flow_route_apart() {
        let flow = "a3t/tmpl_a3t_agent";
        let one = agent_pools(&dep("agt-1", "isolated", "rt-a", "a3t/cr-1"), flow);
        let two = agent_pools(&dep("agt-2", "shared", "rt-b", ""), flow);
        assert_eq!(two, vec!["rt-b".to_string()], "a shared deployment runs on its runtime");
        let live = |p: &str| p == "canvas/a3t/cr-1" || p == "rt-b";
        assert_eq!(shared_route("a3t", "tmpl_a3t_agent", &one, &live, &none, &|_| false).pool, "canvas/a3t/cr-1");
        assert_eq!(shared_route("a3t", "tmpl_a3t_agent", &two, &live, &none, &|_| false).pool, "rt-b");
        // Its deployment runs another flow: not this one's pools.
        assert!(agent_pools(&dep("agt-1", "isolated", "rt-a", "a3t/cr-1"), "acme/other").is_empty());
        // A flow deployment is never an agent's.
        let mut f = dep("acme/pay", "shared", "rt-a", "");
        f.kind = "flow".into();
        assert!(agent_pools(&f, flow).is_empty());
    }

    #[test]
    fn the_agent_comes_from_the_session() {
        assert_eq!(agent_of_input(&serde_json::json!({ "session_id": "agt-1:trigger-x", "message": "hi" })), Some("agt-1"));
        assert_eq!(agent_of_input(&serde_json::json!({ "session_id": "plain" })), None);
        assert_eq!(agent_of_input(&serde_json::json!({ "message": "hi" })), None);
    }

    #[test]
    fn an_isolated_project_never_takes_a_shared_pool() {
        let deployed = |_: &str| vec!["acme-rt".to_string()];
        let nothing = |_: &str| Vec::new();
        let iso = |ns: &str| ns == "acme-web";
        assert_eq!(shared_route("acme-web", "pay", &[], &|p| p == "acme-rt" || p == "shared-rt", &deployed, &iso), Route::new("acme-rt", "deployment"));
        assert_eq!(shared_route("acme-web", "pay", &[], &|p| p == "shared-rt", &nothing, &iso), Route::new(ISOLATED_POOL, "isolated_wait"));
        assert_eq!(shared_route("other", "pay", &[], &|_| false, &nothing, &iso), Route::new("default", "fallback"));
    }
}
