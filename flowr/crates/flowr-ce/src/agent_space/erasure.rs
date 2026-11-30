//! Right to erasure (UAT A4): forget everything memory holds about or for a
//! person, or about a subject, across an agent's memory or a whole project's,
//! with a receipt that proves it.
//!
//! FORGET is ADB's tombstone (decided 13 Nov 2026, `adb-forget-semantics`): no
//! read returns a forgotten record again, nothing is deleted physically (history
//! is kept; a purge is a separate, manual request) and every tombstone is in
//! ADB's log. This module decides **what** to forget and **who** may:
//!
//! - **by person** (`by: "person"`, a user id or an email A3T knows): the records
//!   they own (`owner`, as every chat turn and reflected fact is stored), the facts
//!   about them (`subject` / `object` = `user:<id>`), their conversations' WORKING
//!   memory (by `owner`, and by the sessions of their EPISODIC turns), and their
//!   own context space `_ctx.<id>`; with `mentions`, also any record whose
//!   `content` holds their email;
//! - **by subject** (`by: "subject"`, an entity key such as `person:dana` or a
//!   value such as `ORD-1042`): SEMANTIC facts whose subject or object it is; with
//!   `mentions`, also every record of any memory type whose `content` (or a fact's
//!   subject or object) contains it, in its written, lower, upper and capitalised
//!   forms (ADB's `CONTAINS` matches case).
//!
//! Where: an agent's own space and every branch of it (`<ns>@<branch>`: a branch's
//! own records are its own; what it reads through from main is forgotten with
//! main), or, for a project, every agent's space and branches and the project's
//! own namespace. Attached semantic spaces are other owners' and are not touched.
//!
//! Who: SuperAdmin, platform SecurityAdmin, and the admins and security admins of
//! the org that owns the project (in a personal space, its owner) — and the
//! policy's `memory:erase` on top, so InfoSec can narrow it further.
//!
//! REST (signed in):
//!
//! | Route | |
//! |---|---|
//! | `POST /agents/{id}/memory/erase` | `{by, target, mentions?, reason?, confirm?}`: without `confirm`, a preview (counts per space and memory type); with it, the erasure and its receipt |
//! | `POST /projects/{project}/memory/erase` | the same, across the project |
//! | `GET /agents/{id}/memory/erasures`, `GET /projects/{project}/memory/erasures` | the receipts |
//!
//! MCP: `forget_memory` (`{agent_id | project, …}`), the same calls.
//!
//! A receipt (platform table `memory_erasures`) says what was forgotten (the
//! target, the places, the count per memory type), by whom (their role, and who
//! acted for them when impersonating), when and why, and what a read finds after:
//! the erasure counts again, and `status` is `done` only when nothing is left.

use super::*;
use crate::handlers::agent_memory::{aql_str, records, user_entity};
use crate::handlers::call_adb::{adb_query, AdbEndpoint};

/// The receipts.
pub const TABLE: &str = "memory_erasures";
const COLUMNS: [&str; 16] = [
    "id", "org_id", "project", "agent_id", "scope", "by_kind", "target", "mentions", "reason",
    "requested_by", "role", "impersonated_by", "at", "total", "status", "detail",
];
const TYPES: [&str; 4] = ["WORKING", "EPISODIC", "SEMANTIC", "PROCEDURAL"];
/// Forget, count again, and again while a read still finds something (records
/// written meanwhile): at most this many rounds, then the receipt says what is left.
const ROUNDS: usize = 3;
const TARGET_MAX: usize = 200;

/// Whom or what to forget.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Person { user_id: String, email: Option<String> },
    Subject(String),
}

impl Target {
    fn kind(&self) -> &'static str {
        match self {
            Target::Person { .. } => "person",
            Target::Subject(_) => "subject",
        }
    }
    fn label(&self) -> String {
        match self {
            Target::Person { user_id, email: Some(e) } => format!("{user_id} ({e})"),
            Target::Person { user_id, .. } => user_id.clone(),
            Target::Subject(s) => s.clone(),
        }
    }
}

/// A place the erasure covers: a memory namespace, and why it is in.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub namespace: String,
    pub resource: String,
    /// `agent` (its own space), `branch`, `project` (the project's namespace) or
    /// `person` (the person's own context space).
    pub kind: &'static str,
    pub agent: Option<String>,
}

/// What a memory type's records must match to be forgotten (`None`: all of them).
pub type Selection = Vec<(&'static str, Option<String>)>;

/// The text forms `CONTAINS` is asked for: as written, lower, upper, capitalised.
fn forms(s: &str) -> Vec<String> {
    let cap = {
        let mut c = s.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase()).unwrap_or_default()
    };
    let mut out: Vec<String> = Vec::new();
    for v in [s.to_string(), s.to_lowercase(), s.to_uppercase(), cap] {
        if !v.is_empty() && !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn any_contains(fields: &[&str], text: &str) -> Vec<String> {
    forms(text).iter().flat_map(|v| fields.iter().map(move |f| format!("{f} CONTAINS {}", aql_str(v)))).collect()
}

/// The selection in a memory space for `target`. `sessions`: the person's
/// conversations found there (their WORKING memory is kept by session).
pub fn selection(target: &Target, mentions: bool, sessions: &[String]) -> Selection {
    let or = |c: Vec<String>| Some(c.join(" OR "));
    match target {
        Target::Person { user_id, email } => {
            let (u, e) = (aql_str(user_id), aql_str(&user_entity(user_id)));
            let text: Vec<String> = match email {
                Some(m) if mentions => any_contains(&["content"], m),
                _ => Vec::new(),
            };
            TYPES
                .iter()
                .map(|&t| {
                    let mut c = vec![format!("owner = {u}")];
                    if t == "WORKING" {
                        if !sessions.is_empty() {
                            c.push(format!("session_id IN [{}]", sessions.iter().map(|s| aql_str(s)).collect::<Vec<_>>().join(", ")));
                        }
                    } else {
                        c.push(format!("subject = {e}"));
                        c.push(format!("object = {e}"));
                    }
                    c.extend(text.iter().cloned());
                    (t, or(c))
                })
                .collect()
        }
        Target::Subject(s) => {
            let q = aql_str(s);
            TYPES
                .iter()
                .filter_map(|&t| {
                    let mut c = Vec::new();
                    if t == "SEMANTIC" {
                        c.push(format!("subject = {q}"));
                        c.push(format!("object = {q}"));
                        if mentions {
                            c.extend(any_contains(&["content", "subject", "object"], s));
                        }
                    } else if mentions {
                        c.extend(any_contains(&["content"], s));
                    }
                    (!c.is_empty()).then(|| (t, or(c)))
                })
                .collect()
        }
    }
}

fn where_of(cond: &Option<String>) -> String {
    cond.as_ref().map(|c| format!(" WHERE {c}")).unwrap_or_default()
}

pub fn count_aql(memory: &str, cond: &Option<String>, ns: &str) -> String {
    format!("RECALL FROM {memory}{} NAMESPACE {} AGGREGATE COUNT(*) AS n", where_of(cond), aql_str(ns))
}

pub fn forget_aql(memory: &str, cond: &Option<String>, ns: &str) -> String {
    format!("FORGET FROM {memory}{} NAMESPACE {}", where_of(cond), aql_str(ns))
}

/// Who may erase, by the order of roles (29 Nov 2026): the role they erase as,
/// or `None`. `platform`: their platform role (`superadmin`, `securityadmin`);
/// `org_role`: theirs in the org that owns the project; `personal_owner`: the
/// project is their personal space.
pub fn erase_role(platform: Option<&'static str>, owner_kind: &str, org_role: &str, personal_owner: bool) -> Option<&'static str> {
    if let Some(p) = platform {
        return Some(p);
    }
    match owner_kind {
        "org" => match org_role {
            "admin" => Some("org-admin"),
            "securityadmin" => Some("org-securityadmin"),
            _ => None,
        },
        _ if personal_owner => Some("owner"),
        _ => None,
    }
}

/// The project's owner row: (owner_kind, owner slug, owner id).
async fn project_owner(s: &dyn StorageBackend, project: &str) -> Result<(String, String, String), Response> {
    let rows = query_platform_table(s, "projects", Some(format!("namespace = {}", sql_quote(project))), 1)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let r = rows.first().ok_or_else(|| err(StatusCode::NOT_FOUND, format!("no project {project:?}")))?;
    Ok((col(r, "owner_kind"), col(r, "owner"), col(r, "owner_id")))
}

/// The role `principal` erases as in `project`, or a 403 naming who may.
async fn may_erase(s: &dyn StorageBackend, principal: &Principal, project: &str) -> Result<(String, String), Response> {
    let (kind, owner, owner_id) = project_owner(s, project).await?;
    let roles = principal.roles();
    let platform = if roles.iter().any(|r| r == flowr_policy::roles::SUPER_ADMIN) {
        Some("superadmin")
    } else if roles.iter().any(|r| r == flowr_policy::roles::SECURITY_ADMIN) {
        Some("securityadmin")
    } else {
        None
    };
    let org_role = if platform.is_none() && kind == "org" { crate::policy_changes::org_role(s, principal, &owner).await } else { String::new() };
    let personal = kind != "org" && flowr_policy::namespace::acting_user(principal).is_some_and(|u| u == owner_id);
    let org_id = if kind == "org" { owner_id.clone() } else { String::new() };
    match erase_role(platform, &kind, &org_role, personal) {
        Some(r) => Ok((r.to_string(), org_id)),
        None => {
            let whose = if kind == "org" { format!("the admins and security admins of {owner}") } else { format!("{owner}, whose personal space it is") };
            Err(err(StatusCode::FORBIDDEN, format!("Erasing memory in {project} is for SuperAdmin, platform SecurityAdmin and {whose}.")))
        }
    }
}

/// What the request names: `{by, target, mentions?}`.
async fn target_of(s: &dyn StorageBackend, b: &Value) -> Result<(Target, bool), Response> {
    let target = col(b, "target").trim().to_string();
    if target.is_empty() || target.chars().count() > TARGET_MAX {
        return Err(err(StatusCode::BAD_REQUEST, format!("target: who or what to forget, 1–{TARGET_MAX} characters")));
    }
    // A subject is forgotten wherever it is written unless told otherwise: someone
    // erasing "ORD-1042" means its conversations too, not only facts about it
    // (UAT R8). A person: their records, facts about them and their sessions.
    let by = col(b, "by");
    let mentions = b.get("mentions").and_then(|v| v.as_bool()).unwrap_or(by == "subject");
    let t = match by.as_str() {
        "person" | "user" => {
            // An email A3T knows is its user; anything else is taken as the user id.
            let by_email = if target.contains('@') {
                query_platform_table(s, "profiles", Some(format!("email = {}", sql_quote(&target.to_lowercase()))), 1)
                    .await
                    .ok()
                    .and_then(|r| r.into_iter().next())
                    .map(|r| col(&r, "user_id"))
                    .filter(|u| !u.is_empty())
            } else {
                None
            };
            match by_email {
                Some(user_id) => Target::Person { user_id, email: Some(target) },
                None => {
                    let email = query_platform_table(s, "profiles", Some(format!("user_id = {}", sql_quote(&target))), 1)
                        .await
                        .ok()
                        .and_then(|r| r.into_iter().next())
                        .map(|r| col(&r, "email"))
                        .filter(|e| !e.is_empty());
                    Target::Person { user_id: target, email }
                }
            }
        }
        "subject" => Target::Subject(target),
        other => return Err(err(StatusCode::BAD_REQUEST, format!("by {other:?}: person or subject"))),
    };
    Ok((t, mentions))
}

/// An agent's own space and its branches.
async fn agent_places(s: &dyn StorageBackend, sp: &Space) -> Result<Vec<Place>, Response> {
    let mut out = vec![Place { namespace: sp.namespace.clone(), resource: sp.resource.clone(), kind: "agent", agent: Some(sp.agent_id.clone()) }];
    let listed = adb(s, sp, "branch_list", json!({})).await?;
    for b in listed.get("branches").and_then(|v| v.as_array()).into_iter().flatten() {
        let name = col(b, "name");
        if !name.is_empty() && name != "main" {
            out.push(Place { namespace: format!("{}@{name}", sp.namespace), resource: sp.resource.clone(), kind: "branch", agent: Some(sp.agent_id.clone()) });
        }
    }
    Ok(out)
}

/// The places of a scope, each once.
async fn places(s: &dyn StorageBackend, scope: &Scope, target: &Target) -> Result<Vec<Place>, Response> {
    let mut out: Vec<Place> = Vec::new();
    match scope {
        Scope::Agent { space, .. } => out.extend(agent_places(s, space).await?),
        Scope::Project { project, org_id } => {
            for id in agent_ids_in(s, &[project.clone()]).await {
                if let Some(sp) = space_of(s, &id).await {
                    out.extend(agent_places(s, &sp).await?);
                }
            }
            let base = default_namespace(project, "");
            out.push(Place { namespace: base.trim_end_matches("--").to_string(), resource: org_adb(org_id), kind: "project", agent: None });
        }
    }
    if let Target::Person { user_id, .. } = target {
        let resource = out.first().map(|p| p.resource.clone()).unwrap_or_else(|| org_adb(""));
        out.push(Place { namespace: crate::user_context::namespace(user_id), resource, kind: "person", agent: None });
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.namespace.clone()));
    Ok(out)
}

enum Scope {
    Agent { id: String, project: String, space: Space },
    Project { project: String, org_id: String },
}

impl Scope {
    fn kind(&self) -> &'static str {
        match self {
            Scope::Agent { .. } => "agent",
            Scope::Project { .. } => "project",
        }
    }
    fn project(&self) -> &str {
        match self {
            Scope::Agent { project, .. } | Scope::Project { project, .. } => project,
        }
    }
    fn agent(&self) -> Option<&str> {
        match self {
            Scope::Agent { id, .. } => Some(id),
            Scope::Project { .. } => None,
        }
    }
}

/// The selection for one place: the person's own context space is theirs whole.
async fn selection_at(ep: &AdbEndpoint, place: &Place, target: &Target, mentions: bool) -> Result<Selection, Response> {
    if place.kind == "person" {
        return Ok(vec![("WORKING", None)]);
    }
    let sessions = match target {
        Target::Person { user_id, .. } => {
            let aql = format!("RECALL FROM EPISODIC WHERE owner = {} NAMESPACE {} LIMIT 10000", aql_str(user_id), aql_str(&place.namespace));
            let r = adb_query(ep, &aql, None).await.map_err(|e| adb_refusal(&e))?;
            let mut s: Vec<String> = records(&r).iter().filter_map(|x| x.pointer("/data/session_id").and_then(|v| v.as_str()).map(String::from)).collect();
            s.sort();
            s.dedup();
            s
        }
        Target::Subject(_) => Vec::new(),
    };
    Ok(selection(target, mentions, &sessions))
}

async fn count(ep: &AdbEndpoint, memory: &str, cond: &Option<String>, ns: &str) -> Result<u64, Response> {
    let r = adb_query(ep, &count_aql(memory, cond, ns), None).await.map_err(|e| adb_refusal(&e))?;
    Ok(r.pointer("/data/values/n").or_else(|| r.pointer("/values/n")).and_then(|v| v.as_u64()).unwrap_or(0))
}

async fn endpoint(s: &dyn StorageBackend, eps: &mut std::collections::HashMap<String, AdbEndpoint>, resource: &str) -> Result<AdbEndpoint, Response> {
    if let Some(e) = eps.get(resource) {
        return Ok(e.clone());
    }
    let e = resolve_adb(s, resource).await.map_err(|e| err(StatusCode::BAD_GATEWAY, e))?;
    eps.insert(resource.to_string(), e.clone());
    Ok(e)
}

fn per_type(m: &[(&str, u64)]) -> Value {
    Value::Object(m.iter().map(|(t, n)| (t.to_ascii_lowercase(), json!(n))).collect())
}

/// Preview (`confirm` false) or erase, in `scope`, after the checks.
async fn run(s: &dyn StorageBackend, principal: &Principal, scope: Scope, b: &Value) -> Result<Value, Response> {
    let project = scope.project().to_string();
    let (role, org_id) = may_erase(s, principal, &project).await?;
    allowed(principal, flowr_policy::actions::MEMORY_ERASE, scope.agent().unwrap_or(&project)).await?;
    let (target, mentions) = target_of(s, b).await?;
    let confirm = b.get("confirm").and_then(|v| v.as_bool()).unwrap_or(false);
    let reason = col(b, "reason").chars().take(500).collect::<String>();
    let mut eps = std::collections::HashMap::new();
    let mut out = Vec::new();
    let (mut total, mut left) = (0u64, 0u64);
    for place in places(s, &scope, &target).await? {
        let ep = endpoint(s, &mut eps, &place.resource).await?;
        let sel = selection_at(&ep, &place, &target, mentions).await?;
        let mut found = Vec::new();
        for (t, c) in &sel {
            found.push((*t, count(&ep, t, c, &place.namespace).await?));
        }
        let mut forgotten = vec![0u64; sel.len()];
        let mut remaining: Vec<u64> = found.iter().map(|(_, n)| *n).collect();
        if confirm {
            for _ in 0..ROUNDS {
                if remaining.iter().all(|n| *n == 0) {
                    break;
                }
                for (i, (t, c)) in sel.iter().enumerate() {
                    if remaining[i] == 0 {
                        continue;
                    }
                    adb_query(&ep, &forget_aql(t, c, &place.namespace), None).await.map_err(|e| adb_refusal(&e))?;
                    remaining[i] = count(&ep, t, c, &place.namespace).await?;
                    // What a read no longer returns: the same count the preview made,
                    // before less after (ADB's own FORGET count can differ — UAT R6).
                    forgotten[i] = found[i].1.saturating_sub(remaining[i]);
                }
            }
        }
        let n: u64 = if confirm { forgotten.iter().sum() } else { found.iter().map(|(_, n)| n).sum() };
        total += n;
        left += remaining.iter().sum::<u64>();
        let mut row = json!({ "namespace": place.namespace, "kind": place.kind, "agent": place.agent, "total": n });
        if confirm {
            let names: Vec<&str> = sel.iter().map(|(t, _)| *t).collect();
            row["forgotten"] = per_type(&names.iter().copied().zip(forgotten.iter().copied()).collect::<Vec<_>>());
            row["remaining"] = per_type(&names.iter().copied().zip(remaining.iter().copied()).collect::<Vec<_>>());
        } else {
            row["counts"] = per_type(&found);
        }
        out.push(row);
    }
    let resolved = match &target {
        Target::Person { user_id, email } => json!({ "user_id": user_id, "email": email }),
        Target::Subject(s) => json!({ "subject": s }),
    };
    let head = json!({ "scope": { "kind": scope.kind(), "project": project, "agent": scope.agent() }, "by": target.kind(),
        "target": resolved, "mentions": mentions, "role": role });
    if !confirm {
        let mut v = head;
        v["preview"] = json!(true);
        v["places"] = json!(out);
        v["total"] = json!(total);
        return Ok(v);
    }
    let at = chrono::Utc::now().to_rfc3339();
    let id = format!("erase-{}", uuid::Uuid::now_v7());
    let status = if left == 0 { "done" } else { "incomplete" };
    let receipt = json!({
        "id": id, "at": at, "status": status, "total": total, "remaining": left,
        "requested_by": { "user": principal.id(), "role": role, "impersonated_by": principal.impersonated_by() },
        "reason": reason, "places": out,
        "note": "Forgotten as ADB tombstones: no read returns these records again. They stay in ADB's history (a purge is a separate, manual request).",
    });
    let mut row = Map::new();
    for (k, v) in [
        ("id", id.clone()), ("org_id", org_id.clone()), ("project", project.clone()), ("agent_id", scope.agent().unwrap_or_default().to_string()),
        ("scope", scope.kind().into()), ("by_kind", target.kind().into()), ("target", target.label()), ("mentions", mentions.to_string()),
        ("reason", reason.clone()), ("requested_by", principal.id().to_string()), ("role", role.clone()),
        ("impersonated_by", principal.impersonated_by().unwrap_or_default().to_string()), ("at", at.clone()),
        ("total", total.to_string()), ("status", status.into()), ("detail", receipt.to_string()),
    ] {
        row.insert(k.into(), json!(v));
    }
    let db = open_platform_db(s, Some(platform_db_resource()), default_platform_db_path()).await;
    let schema: Map<String, Value> = COLUMNS.iter().map(|c| (c.to_string(), json!("string"))).collect();
    let saved = match db.create_table(TABLE, Some(&schema), "create_if_not_exists").await {
        Ok(_) => db.insert(TABLE, &[Value::Object(row)]).await.map(|_| ()),
        Err(e) => Err(e),
    };
    // Each agent's history says its memory was erased (not whose: the receipt does).
    let agents: std::collections::BTreeSet<String> = out.iter().filter_map(|p| p.get("agent").and_then(|a| a.as_str()).map(String::from)).collect();
    for a in &agents {
        let ev = json!({ "id": format!("{a}-evt-{id}"), "agent_config_id": a, "event_type": "memory_erased",
            "payload": json!({ "receipt": id, "by": target.kind(), "total": total, "status": status }).to_string(), "created_at": at });
        if let Err(e) = db.insert("agent_events", &[ev]).await {
            tracing::warn!(agent = %a, error = %e, "memory erasure: the agent's history was not written");
        }
    }
    flowr_policy::audit::event(principal, flowr_policy::actions::MEMORY_ERASE, if scope.agent().is_some() { "Agent" } else { "Project" },
        scope.agent().unwrap_or(&project), Some(&project), Some(&org_id).filter(|o| !o.is_empty()).map(|x| x.as_str()), None,
        Some(&format!("{id}: {total} records forgotten by {} ({status})", target.kind())));
    tracing::info!(receipt = %id, project = %project, total, left, "memory erased");
    let mut v = head;
    v["receipt"] = receipt;
    if let Err(e) = saved {
        // The records are forgotten either way; the answer is the proof then.
        v["receipt_error"] = json!(format!("the receipt was not saved: {e}"));
    }
    Ok(v)
}

async fn agent_scope(s: &dyn StorageBackend, principal: &Principal, id: &str) -> Result<Scope, Response> {
    let (row, space) = agent_space(s, principal, id, false).await?;
    Ok(Scope::Agent { id: id.to_string(), project: project_of(&row), space })
}

/// A project's scope; who may erase there is checked by [`may_erase`] (an
/// unknown project is a 404).
async fn project_scope(s: &dyn StorageBackend, _principal: &Principal, project: &str) -> Result<Scope, Response> {
    let (kind, _, owner_id) = project_owner(s, project).await?;
    Ok(Scope::Project { project: project.to_string(), org_id: if kind == "org" { owner_id } else { String::new() } })
}

/// The erasure, for REST and MCP: `{agent_id | project, by, target, mentions?, reason?, confirm?}`.
pub async fn erase(s: &dyn StorageBackend, principal: &Principal, b: &Value) -> Result<Value, Response> {
    let scope = match (col(b, "agent_id"), col(b, "project")) {
        (a, _) if !a.is_empty() => agent_scope(s, principal, &a).await?,
        (_, p) if !p.is_empty() => project_scope(s, principal, &p).await?,
        _ => return Err(err(StatusCode::BAD_REQUEST, "name agent_id or project")),
    };
    run(s, principal, scope, b).await
}

async fn receipts(s: &dyn StorageBackend, principal: &Principal, project: &str, filter: String) -> Result<Value, Response> {
    may_erase(s, principal, project).await?;
    let mut rows = query_platform_table(s, TABLE, Some(filter), 1000).await.unwrap_or_default();
    rows.sort_by(|a, b| col(b, "at").cmp(&col(a, "at")));
    let list: Vec<Value> = rows.iter().map(|r| serde_json::from_str::<Value>(&col(r, "detail")).map(|mut d| {
        d["scope"] = json!({ "kind": col(r, "scope"), "project": col(r, "project"), "agent": Some(col(r, "agent_id")).filter(|a| !a.is_empty()) });
        d["by"] = json!(col(r, "by_kind"));
        d["target"] = json!(col(r, "target"));
        d
    }).unwrap_or_else(|_| r.clone())).collect();
    Ok(json!({ "erasures": list }))
}

fn with_scope(b: Option<Json<Value>>, key: &str, value: &str) -> Value {
    let mut b = b.map(|Json(b)| b).unwrap_or_else(|| json!({}));
    if let Some(m) = b.as_object_mut() {
        m.remove("agent_id");
        m.remove("project");
        m.insert(key.into(), json!(value));
    }
    b
}

async fn erase_agent(State(s): St, p: P, Path(id): Path<String>, body: Option<Json<Value>>) -> Response {
    let b = with_scope(body, "agent_id", &id);
    both(erase(s.as_ref(), &who(p), &b).await.map(|v| Json(v).into_response()))
}

async fn erase_project(State(s): St, p: P, Path(project): Path<String>, body: Option<Json<Value>>) -> Response {
    let b = with_scope(body, "project", &project);
    both(erase(s.as_ref(), &who(p), &b).await.map(|v| Json(v).into_response()))
}

async fn agent_receipts(State(s): St, p: P, Path(id): Path<String>) -> Response {
    both(async {
        let principal = who(p);
        let scope = agent_scope(s.as_ref(), &principal, &id).await?;
        // The agent's own, and the project's that covered it.
        let filter = format!("agent_id = {} OR (scope = 'project' AND project = {})", sql_quote(&id), sql_quote(scope.project()));
        let mut v = receipts(s.as_ref(), &principal, scope.project(), filter).await?;
        if let Some(list) = v.get_mut("erasures").and_then(|l| l.as_array_mut()) {
            list.retain(|r| r.pointer("/scope/kind").and_then(|k| k.as_str()) == Some("agent")
                || r.get("places").and_then(|p| p.as_array()).is_some_and(|ps| ps.iter().any(|x| x.get("agent").and_then(|a| a.as_str()) == Some(id.as_str()))));
        }
        Ok(Json(v).into_response())
    }.await)
}

async fn project_receipts(State(s): St, p: P, Path(project): Path<String>) -> Response {
    both(async {
        let principal = who(p);
        project_scope(s.as_ref(), &principal, &project).await?;
        let v = receipts(s.as_ref(), &principal, &project, format!("project = {}", sql_quote(&project))).await?;
        Ok(Json(v).into_response())
    }.await)
}

pub(super) fn routes() -> Router<Arc<dyn StorageBackend>> {
    Router::new()
        .route("/agents/:agent_id/memory/erase", post(erase_agent))
        .route("/agents/:agent_id/memory/erasures", get(agent_receipts))
        .route("/projects/:project/memory/erase", post(erase_project))
        .route("/projects/:project/memory/erasures", get(project_receipts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_is_found_by_owner_by_facts_about_them_and_by_their_sessions() {
        let t = Target::Person { user_id: "u1".into(), email: Some("jay@x.io".into()) };
        let sel = selection(&t, false, &["a:s1".into()]);
        assert_eq!(sel.len(), 4);
        let w = |m: &str| sel.iter().find(|(t, _)| *t == m).unwrap().1.clone().unwrap();
        assert_eq!(w("WORKING"), "owner = \"u1\" OR session_id IN [\"a:s1\"]");
        assert_eq!(w("SEMANTIC"), "owner = \"u1\" OR subject = \"user:u1\" OR object = \"user:u1\"");
        // With mentions, their email in any text too.
        let sel = selection(&t, true, &[]);
        assert!(sel.iter().all(|(_, c)| c.as_ref().unwrap().contains("content CONTAINS \"jay@x.io\"")), "{sel:?}");
        assert_eq!(sel[0].1.as_deref(), Some("owner = \"u1\" OR content CONTAINS \"jay@x.io\" OR content CONTAINS \"JAY@X.IO\" OR content CONTAINS \"Jay@x.io\""));
    }

    #[test]
    fn a_subject_is_its_facts_and_with_mentions_any_text_in_every_case() {
        let t = Target::Subject("Dana".into());
        let sel = selection(&t, false, &[]);
        assert_eq!(sel, vec![("SEMANTIC", Some("subject = \"Dana\" OR object = \"Dana\"".to_string()))]);
        let sel = selection(&t, true, &[]);
        assert_eq!(sel.len(), 4);
        let ep = sel.iter().find(|(t, _)| *t == "EPISODIC").unwrap().1.clone().unwrap();
        assert_eq!(ep, "content CONTAINS \"Dana\" OR content CONTAINS \"dana\" OR content CONTAINS \"DANA\"");
        assert_eq!(forms("ORD-1042"), ["ORD-1042", "ord-1042", "Ord-1042"]);
    }

    #[test]
    fn statements_always_name_their_namespace() {
        let c = Some("owner = \"u1\"".to_string());
        assert_eq!(count_aql("EPISODIC", &c, "p--a@b"), "RECALL FROM EPISODIC WHERE owner = \"u1\" NAMESPACE \"p--a@b\" AGGREGATE COUNT(*) AS n");
        assert_eq!(forget_aql("WORKING", &None, "_ctx.u1"), "FORGET FROM WORKING NAMESPACE \"_ctx.u1\"");
        // Never FORGET FROM ALL: with no WHERE that drops the namespace.
        assert!(TYPES.iter().all(|t| *t != "ALL"));
    }

    #[test]
    fn who_may_erase_follows_the_role_order() {
        assert_eq!(erase_role(Some("superadmin"), "org", "", false), Some("superadmin"));
        assert_eq!(erase_role(Some("securityadmin"), "user", "", false), Some("securityadmin"));
        assert_eq!(erase_role(None, "org", "admin", false), Some("org-admin"));
        assert_eq!(erase_role(None, "org", "securityadmin", false), Some("org-securityadmin"));
        assert_eq!(erase_role(None, "org", "member", false), None);
        assert_eq!(erase_role(None, "org", "", true), None);
        assert_eq!(erase_role(None, "user", "", true), Some("owner"));
        assert_eq!(erase_role(None, "user", "", false), None);
    }
}
