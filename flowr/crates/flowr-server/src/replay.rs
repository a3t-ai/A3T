//! Replay a policy change against past decisions (GOV-2).
//!
//! `POST /security/orgs/{org}/replay` `{files?: [{path, content}], removed?: [path],
//! switch_on?: [path], days?: 7, limit?: 2000}` — the org's decisions of the last
//! `days` (from the durable decision log), each rebuilt as a request and decided
//! twice: by the policies enforced now, and by the same policies with the org's
//! files changed as asked. The decisions that would flip are listed. Nothing is
//! saved or enforced.
//!
//! A decision is rebuilt from what the log keeps (who, their roles, for whom,
//! which agent, the action, the resource and its project); attributes the log
//! doesn't keep (a flow's tags, a call's arguments) are absent from both runs,
//! so a flip is the change's own effect. Events that are not policy checks
//! (approvals answered, keys made, files saved…) are skipped.

use std::sync::Arc;

use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::{json, Value};

use flowr_ce::flowr_storage::StorageBackend;
use flowr_policy::{AgentId, ExecutionRequest, PolicyDecision, PolicyHook, Principal, Resource};

/// Actions written by events, not by a policy check: nothing to replay.
const EVENTS: &[&str] = &["approval:", "input:", "policy:", "agent_policy:", "key:", "auth:", "project:access", "session:"];

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string()
}

/// A logged decision, rebuilt as the request it decided.
pub fn request_of(r: &Value) -> Option<ExecutionRequest> {
    let action = flowr_policy::Action::new(&s(r, "action")).ok()?;
    let roles: Vec<String> = r.get("roles").and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let opt = |k: &str| Some(s(r, k)).filter(|x| !x.is_empty());
    let via: Vec<String> = r.get("via").and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let principal = match s(r, "principal_kind").as_str() {
        "human" => Principal::Human { user_id: s(r, "principal_id"), roles, memory_branch: None, impersonated_by: None, session: None },
        "agent" => Principal::Agent { via, project: opt("project"), session: None,
            agent_id: AgentId(s(r, "principal_id")), on_behalf_of: opt("on_behalf_of"), flow_id: opt("flow"),
            roles, owner: opt("agent_owner"), memory_branch: None,
        },
        "service" => Principal::Service { service_id: s(r, "principal_id"), memory_branch: None },
        _ => return None,
    };
    let (rtype, rid) = (s(r, "resource_type"), s(r, "resource_id"));
    if rtype.is_empty() {
        return None;
    }
    let mut resource = Resource::new(&rtype, rid.clone());
    if matches!(rtype.as_str(), "Tool" | "Llm") {
        resource = resource.with_attr("name", rid.as_str());
    }
    if let Some(p) = opt("project") {
        resource.attributes.insert("namespace".into(), json!(p));
    }
    let mut attributes = serde_json::Map::new();
    if let Some(a) = opt("agent") {
        attributes.insert("template".into(), json!({ "agent": a }));
    }
    Some(ExecutionRequest { principal, action, resource, context: Default::default(), attributes, params: Value::Null })
}

fn list(b: &Value, k: &str) -> Vec<String> {
    b.get(k).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn drafts_of(b: &Value) -> Vec<(String, String)> {
    b.get("files").and_then(|v| v.as_array()).map(|a| a.iter()
        .map(|f| (s(f, "path"), s(f, "content"))).filter(|(p, _)| !p.is_empty()).collect()).unwrap_or_default()
}

/// The names agent `id`'s own policy goes by in the live set: its own, and in
/// each agent that inherits it (`agents`: itself first, then the inheritors),
/// broken or not.
pub fn agent_policy_names(id: &str, agents: &[(String, String)]) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::from([format!("agent-{id}"), format!("agent-{id}-broken")]);
    for (a, _) in agents.iter().skip(1) {
        out.insert(format!("agent-{a}-from-{id}"));
        out.insert(format!("agent-{a}-from-{id}-broken"));
    }
    out
}

fn word(d: &PolicyDecision) -> &'static str {
    d.label()
}

#[cfg(feature = "ee")]
pub async fn replay_handler(
    principal: Option<Extension<Principal>>,
    Extension(storage): Extension<Arc<dyn StorageBackend>>,
    Path(org): Path<String>,
    Json(b): Json<Value>,
) -> Response {
    let refuse = |code: StatusCode, msg: String| (code, Json(json!({ "error": msg }))).into_response();
    let Some(Extension(p)) = principal else { return refuse(StatusCode::UNAUTHORIZED, "Sign in first.".into()) };
    let st = storage.as_ref();
    if !flowr_ce::decision_log::installed() {
        return refuse(StatusCode::NOT_IMPLEMENTED, "Replaying needs the durable decision log (ADB).".into());
    }
    let days = b.get("days").and_then(|v| v.as_u64()).unwrap_or(7).clamp(1, 30);
    let limit = b.get("limit").and_then(|v| v.as_u64()).unwrap_or(2000).clamp(1, 10_000) as usize;
    let since = (chrono::Utc::now() - chrono::Duration::days(days as i64)).timestamp_millis() as u64;
    let base = |orgs: Vec<String>| flowr_ce::decision_log::Query { orgs, since_ms: Some(since), limit: 500, ..Default::default() };
    let now_set = crate::collect_registry_cedar_policies(&storage).await;

    // The candidate set, and the decisions it is replayed against.
    let (cand_set, queries) = if let Some(id) = flowr_ce::org_policy::agent_key(&org) {
        // An agent's own file: the set with that file changed (for the agent and
        // for every agent that inherits it), against those agents' decisions.
        let scope = match flowr_ce::agent_space::security::replay_scope(st, &p, id).await {
            Ok(sc) => sc,
            Err(r) => return r,
        };
        let yaml = match flowr_ce::agent_space::security::draft_of(id, &b) {
            Ok(Some(d)) => d,
            Ok(None) => flowr_ce::agent_space::security::policy_of(st, id).await.map(|r| s(&r, "policy")),
            Err(r) => return r,
        };
        let names = agent_policy_names(id, &scope.agents);
        let mut cand: Vec<(String, String, String)> = now_set.iter().filter(|(_, n, _)| !names.contains(n)).cloned().collect();
        if let Some(y) = yaml.filter(|y| !y.trim().is_empty()) {
            for (i, (a, project)) in scope.agents.iter().enumerate() {
                match a3t_security::policy_files::compile_agent_policy(project, a, &y) {
                    Ok(c) => cand.push(("a3t".to_string(), if i == 0 { format!("agent-{a}") } else { format!("agent-{a}-from-{id}") }, c.cedar)),
                    Err(e) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": "the change doesn't compile", "errors": [e] }))).into_response(),
                }
            }
        }
        let queries = scope.log_orgs.iter().flat_map(|o| scope.agents.iter().map(move |(a, _)| (o.clone(), a.clone())))
            .map(|(o, a)| flowr_ce::decision_log::Query { agent: Some(a), ..base(vec![o]) }).collect::<Vec<_>>();
        (cand, queries)
    } else {
        if let Err(r) = flowr_ce::org_policy::allowed(st, &p, &org).await {
            return r;
        }
        // The candidate: the owner's files as they would be.
        let (projects, files) = flowr_ce::org_policy::candidate(st, &org, &drafts_of(&b), &list(&b, "removed"), &list(&b, "switch_on")).await;
        let org_files: Vec<a3t_security::policy_files::OrgFile> = files.iter()
            .map(|(path, content)| a3t_security::policy_files::OrgFile { path: path.clone(), content: content.clone() }).collect();
        let set = match a3t_security::policy_files::compile_org_set(&org, &projects, &org_files) {
            Ok(set) => set,
            Err(errors) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": "the change doesn't compile", "errors": errors }))).into_response(),
        };
        let mine = format!("org.{org}.");
        let mut cand: Vec<(String, String, String)> = now_set.iter()
            .filter(|(_, n, _)| !n.starts_with(&mine) && !n.starts_with(&format!("{}{mine}", a3t_security::SHADOW_PREFIX)) && n != &format!("org-{org}-broken"))
            .cloned().collect();
        cand.extend(set.policies);
        let queries = match flowr_ce::org_policy::owner_of(st, &org).await {
            Some(flowr_ce::org_policy::Owner::Org { id }) => vec![base(vec![id])],
            // A personal space: its projects' decisions (kept in the platform's
            // log), and its agents' (an agent's turn may name no project).
            Some(flowr_ce::org_policy::Owner::Personal { .. }) => {
                let mut q: Vec<_> = projects.iter().map(|ns| flowr_ce::decision_log::Query { project: Some(ns.clone()), ..base(vec!["platform".into()]) }).collect();
                for a in flowr_ce::agent_space::agent_ids_in(st, &projects).await {
                    q.push(flowr_ce::decision_log::Query { agent: Some(a), ..base(vec!["platform".into()]) });
                }
                q
            }
            None => return refuse(StatusCode::NOT_FOUND, format!("no org or personal space {org:?}")),
        };
        (cand, queries)
    };
    let (schema_base, fragments) = crate::collect_registry_schema(&storage).await;
    let build = |ps: &[(String, String, String)]| a3t_security::CedarHook::with_named_policies(&crate::named(ps), schema_base.as_deref(), &fragments).map(|h| h.quiet());
    let (now_hook, cand_hook) = match (build(&now_set), build(&cand_set)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, format!("the policies don't load: {e}")),
    };

    // Each query's decisions of the last `days`, newest first, paged; a decision
    // two queries both find is replayed once.
    let (mut replayed, mut skipped, mut read) = (0usize, 0usize, 0usize);
    let mut flips: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for mut q in queries {
    while read < limit {
        let page = match flowr_ce::decision_log::recall(&q).await {
            Ok((rows, _)) => rows,
            Err(e) => return refuse(StatusCode::SERVICE_UNAVAILABLE, format!("the decision log can't be read: {e}")),
        };
        if page.is_empty() {
            break;
        }
        for r in &page {
            if !seen.insert(s(r, "id")) {
                continue;
            }
            read += 1;
            let action = s(r, "action");
            if EVENTS.iter().any(|e| action.starts_with(e)) {
                skipped += 1;
                continue;
            }
            let Some(req) = request_of(r) else { skipped += 1; continue };
            replayed += 1;
            let (before, after) = (now_hook.check(&req).await, cand_hook.check(&req).await);
            if word(&before) != word(&after) {
                let (ids, reason) = match &after {
                    PolicyDecision::Deny { policy_ids, reason } | PolicyDecision::Ask { policy_ids, reason, .. } => (policy_ids.clone(), reason.clone()),
                    PolicyDecision::Allow => match &before {
                        PolicyDecision::Deny { policy_ids, .. } | PolicyDecision::Ask { policy_ids, .. } => (policy_ids.clone(), String::new()),
                        PolicyDecision::Allow => (vec![], String::new()),
                    },
                };
                if flips.len() < 500 {
                    flips.push(json!({
                        "ts_ms": r.get("ts_ms"), "id": s(r, "id"), "principal": s(r, "principal_id"), "on_behalf_of": s(r, "on_behalf_of"),
                        "agent": s(r, "agent"), "action": action, "resource": format!("{}::{}", s(r, "resource_type"), s(r, "resource_id")),
                        "project": s(r, "project"), "logged": s(r, "decision"), "before": word(&before), "after": word(&after),
                        "policy_ids": ids, "reason": reason,
                    }));
                }
            }
        }
        let last = page.last().and_then(|r| r["ts_ms"].as_u64());
        if page.len() < q.limit || last.is_none() {
            break;
        }
        q.before_ms = last;
    }
    }
    let flipped = flips.len();
    Json(json!({
        "org": org, "days": days, "read": read, "replayed": replayed, "skipped": skipped,
        "flipped": flipped, "unchanged": replayed - flipped.min(replayed), "flips": flips,
        "note": "Each decision is rebuilt from the log and decided by today's policies and by the changed ones; attributes the log doesn't keep are absent from both.",
    })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_change_replaces_its_policy_and_what_inherits_it() {
        let agents = vec![("gov".to_string(), "p".to_string()), ("ops".to_string(), "p".to_string())];
        let n = agent_policy_names("gov", &agents);
        for want in ["agent-gov", "agent-gov-broken", "agent-ops-from-gov", "agent-ops-from-gov-broken"] {
            assert!(n.contains(want), "{want}");
        }
        // Not ops's own policy, nor what it inherits from others.
        assert!(!n.contains("agent-ops") && !n.contains("agent-ops-from-other"));
    }

    #[test]
    fn a_logged_decision_rebuilds_its_request() {
        let r = json!({ "principal_kind": "agent", "principal_id": "agent:a1:s1", "roles": ["Operator"], "on_behalf_of": "u1",
            "agent": "a1", "agent_owner": "u1", "action": "mcp:call", "resource_type": "Tool", "resource_id": "delete_flow", "project": "acme-web" });
        let req = request_of(&r).expect("rebuilt");
        assert_eq!(req.principal.kind(), "agent");
        assert_eq!(req.principal.on_behalf_of(), Some("u1"));
        assert_eq!(req.resource.attributes["namespace"], json!("acme-web"));
        assert_eq!(req.resource.attributes["name"], json!("delete_flow"));
        assert_eq!(req.attributes["template"]["agent"], json!("a1"));
        assert!(request_of(&json!({ "principal_kind": "x", "action": "mcp:call", "resource_type": "Tool" })).is_none());
    }
}
