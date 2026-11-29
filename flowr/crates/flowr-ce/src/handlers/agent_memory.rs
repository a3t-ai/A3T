//! `call:a3t:agent` memory on ADB (ADB stage F, `F_FLOWR_WIRING.md` F1–F4).
//!
//! With `memory_resource` set, each turn:
//! - **recalls** WORKING and EPISODIC of this session (newest 20 each; they are put on
//!   the context for extensions — the session history already carries them), the
//!   SEMANTIC facts in the agent's namespace most relevant to the message (ADB's
//!   `RECALL … LIKE $q`, MVP W4; `memory_config.semantic.{limit, min_confidence}`,
//!   default 5 and none; the newest facts on an ADB without it), and — when
//!   PROCEDURAL reads are on — the procedure whose pattern best matches the message
//!   (ADB's `LIKE $p` on PROCEDURAL, its overlap score in `metadata.confidence`);
//! - pulls in **related** knowledge (ADB P1.5, `P1_GRAPH.md` D3): other facts about the
//!   entities of the recalled facts, and the records linked to the recalled ones, by
//!   link weight (`memory_config.semantic.{related, related_min_weight}`, default 5
//!   and 0.5; `related: 0` turns it off); a fact's confidence also weighs its rank;
//! - adds the facts, the related ones (and a weaker procedure match) to the system
//!   prompt, bounded;
//! - recalls **earlier conversations**: the session owner's own turns from their
//!   other sessions in this space — the ones about the same item first, then the
//!   ones most like the message (`RECALL FROM EPISODIC LIKE $m`) — at most
//!   `memory_config.episodic.earlier` (default 8, 0 = none), never another owner's;
//! - **stores** the user turn in WORKING (TTL = the session's) and BOTH sides of
//!   the turn in EPISODIC (with the owner, and the app and item the user was on),
//!   so every conversation is kept in ADB, not only in the session row;
//! - with `memory_config.semantic.reflect`, **reflects** (F-L3): after the turn, in
//!   the background, the agent's LLM picks out the lasting facts the exchange stated
//!   and they go to SEMANTIC as facts (`source = "reflection"`), so long-term memory
//!   grows without the `remember` tool; a newer fact for the same subject and
//!   predicate replaces the older (ADB keeps it as history). Facts about the user
//!   have the subject `user:<owner>` and carry `owner`: an agent's namespace is
//!   shared by its users, and recall leaves out other owners' facts.
//!
//! Memory is best effort: an ADB error is logged and the turn goes on without it.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use super::call_adb::{adb_query, resolve_adb, AdbEndpoint};

/// Per-tier settings (`memory_config.<tier>.{read, write, limit, min_confidence}`);
/// unset = the tier default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TierMode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<bool>,
    /// How many records a read brings back (AQL `LIMIT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// SEMANTIC: the least similarity a fact needs (AQL `CONFIDENCE`, 0–1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_confidence: Option<f64>,
    /// SEMANTIC: how many related facts / linked records to add (default 5, 0 = none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related: Option<u64>,
    /// SEMANTIC: the least link weight (fact confidence) a related one needs (default 0.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_min_weight: Option<f64>,
    /// SEMANTIC: turn each exchange's lasting facts into SEMANTIC facts (F-L3, default off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reflect: Option<bool>,
    /// EPISODIC: how many turns of the owner's other sessions to recall (default 8, 0 = none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<u64>,
}

/// `memory_config` (F3 defaults: WORKING and EPISODIC read/write, SEMANTIC read only —
/// facts are written deliberately with `remember` — PROCEDURAL off).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryTierConfig {
    #[serde(default)]
    pub working: TierMode,
    #[serde(default)]
    pub episodic: TierMode,
    #[serde(default)]
    pub semantic: TierMode,
    #[serde(default)]
    pub procedural: TierMode,
}

impl MemoryTierConfig {
    fn working_read(&self) -> bool { self.working.read.unwrap_or(true) }
    fn working_write(&self) -> bool { self.working.write.unwrap_or(true) }
    fn episodic_read(&self) -> bool { self.episodic.read.unwrap_or(true) }
    fn episodic_write(&self) -> bool { self.episodic.write.unwrap_or(true) }
    fn semantic_read(&self) -> bool { self.semantic.read.unwrap_or(true) }
    pub fn procedural_read(&self) -> bool { self.procedural.read.unwrap_or(false) }
    pub fn reflect(&self) -> bool { self.semantic.reflect.unwrap_or(false) }
}

/// A procedure at or above this pattern overlap answers without the LLM (F4).
pub const PROCEDURE_ANSWERS: f64 = 0.5;
/// A weaker match is offered to the LLM as a suggested approach.
pub const PROCEDURE_SUGGESTS: f64 = 0.2;
/// The "What you remember" section's budget (F2).
const PROMPT_BUDGET: usize = 3_000;
const FACTS: usize = 5;
/// Turns of earlier conversations recalled by default, and each one's length in the prompt.
const EARLIER: u64 = 8;
const EARLIER_CHARS: usize = 400;
const RELATED: u64 = 5;
const RELATED_MIN_WEIGHT: f64 = 0.5;
/// The most facts one reflection stores.
const REFLECT_MAX: usize = 10;
/// How many earlier messages a reflection sees besides the exchange (for context).
pub const REFLECT_CONTEXT: usize = 4;

/// What one turn recalled.
#[derive(Debug, Default)]
pub struct Recalled {
    pub working: Vec<Value>,
    pub episodic: Vec<Value>,
    pub facts: Vec<Value>,
    /// Knowledge linked to the facts, strongest first, with its weight.
    pub related: Vec<(f64, Value)>,
    /// The best-matching procedure and its pattern overlap.
    pub procedure: Option<(f64, Value)>,
    /// The owner's turns from their other sessions: same item first, then most alike.
    pub earlier: Vec<Value>,
}

/// An agent's memory for one session.
#[derive(Clone)]
pub struct AgentMemory {
    ep: AdbEndpoint,
    /// What follows `NAMESPACE` in each statement: the space, and its branch if any.
    namespace_clause: String,
    session_id: String,
    /// Who the session belongs to (the principal): reflected facts and stored
    /// turns carry it, and only their own turns are recalled across sessions.
    owner: String,
    /// Where the user was (the console app, and the item open there), from the
    /// turn's `ui_context`: stored with each turn, and same-item turns recall first.
    app: Option<String>,
    item: Option<String>,
    /// The org (settled from the project, user_context.rs) and project the user was in.
    org: Option<String>,
    project: Option<String>,
    /// AC-20: the newest memory point of an answer this turn (DB-7): what it read.
    point: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
}

/// A double-quoted AQL string literal.
pub(crate) fn aql_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The records of a query result (`{type: records, records: [...]}`).
pub(crate) fn records(result: &Value) -> Vec<Value> {
    let data = result.get("data").unwrap_or(result);
    data.get("records").and_then(|r| r.as_array()).cloned().unwrap_or_default()
}

/// An answer's memory point (ADB DB-7), wherever the wire put its metadata.
fn point_of(result: &Value) -> Option<Value> {
    result.pointer("/metadata/point").or_else(|| result.pointer("/data/metadata/point")).filter(|p| !p.is_null()).cloned()
}

fn created_at(r: &Value) -> String {
    r.pointer("/metadata/created_at").and_then(|v| v.as_str()).unwrap_or_default().to_string()
}

/// `2026-11-22T15:45:08.155Z` → `2026-11-22 15:45`: the minute a turn was said.
fn when_of(created_at: &str) -> String {
    created_at.chars().take(16).collect::<String>().replacen('T', " ", 1)
}

/// Lowercase word set.
fn words(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect()
}

/// Token overlap (Jaccard), as ADB's procedural `PATTERN` match scores it.
pub fn overlap(a: &str, b: &str) -> f64 {
    let (a, b) = (words(a), words(b));
    let union = a.union(&b).count();
    if union == 0 { 0.0 } else { a.intersection(&b).count() as f64 / union as f64 }
}

/// A record's text for the prompt: its `content`, else its fields as JSON.
fn text(r: &Value) -> String {
    let data = r.get("data").cloned().unwrap_or(Value::Null);
    match data.get("content").and_then(|c| c.as_str()) {
        Some(c) => c.to_string(),
        None => {
            let mut d = data;
            if let Some(m) = d.as_object_mut() {
                m.remove("key");
            }
            d.to_string()
        }
    }
}

/// A fact's (subject, object) when `r` is one: the object only when it names a
/// thing (an entity key), not when it is a value (`object_type = "value"`).
fn fact_ends(r: &Value) -> Option<(String, Option<String>)> {
    let d = r.get("data")?;
    d.get("predicate")?;
    let subject = d.get("subject")?.as_str()?.to_string();
    let entity = d.get("object_type").and_then(|t| t.as_str()) != Some(OBJECT_VALUE);
    Some((subject, d.get("object").and_then(|o| o.as_str()).filter(|_| entity).map(String::from)))
}

/// `object_type` of a fact whose object is a thing (an entity key, `org:acme`).
pub const OBJECT_ENTITY: &str = "entity";
/// `object_type` of a fact whose object is a value: a number, a date, free text.
pub const OBJECT_VALUE: &str = "value";

/// A link's weight: a fact's confidence, a followed record's path weight, else 1.
fn weight(r: &Value) -> f64 {
    let d = r.get("data");
    d.and_then(|d| d.get("_path_weight"))
        .or_else(|| fact_ends(r).and(d.and_then(|d| d.get("confidence"))))
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0)
}

/// Rank recalled facts by relevance weighed by confidence: `similarity × (½ + ½ w)`.
fn rerank(facts: &mut [Value]) {
    let score = |r: &Value| r.pointer("/metadata/confidence").and_then(|v| v.as_f64()).unwrap_or(0.5) * (0.5 + 0.5 * weight(r));
    facts.sort_by(|a, b| score(b).total_cmp(&score(a)));
}

fn key(r: &Value) -> Option<String> {
    r.pointer("/data/key").or_else(|| r.get("id")).and_then(|v| v.as_str()).map(String::from)
}

fn aql_list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| aql_str(s)).collect::<Vec<_>>().join(", "))
}

/// A procedure's steps as one line.
pub fn steps(procedure: &Value) -> String {
    match procedure.pointer("/data/steps") {
        Some(Value::Array(s)) => s.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("; "),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

impl AgentMemory {
    /// The memory of `session_id` on ADB resource `resource`.
    pub async fn connect(
        storage: &dyn flowr_storage::StorageBackend,
        resource: &str,
        namespace: &str,
        branch: Option<&str>,
        session_id: &str,
        owner: &str,
    ) -> Result<Self, String> {
        // A bare name (A3T's Memory tab saves one) is looked up in `default`, then in
        // `a3t`, as agent MCP servers are.
        let ep = match resource.contains('/') {
            true => resolve_adb(storage, resource).await?,
            false => match resolve_adb(storage, resource).await {
                Ok(e) => e,
                Err(_) => resolve_adb(storage, &format!("a3t/{resource}")).await?,
            },
        };
        // AC-6: on a branch every statement names the branch's namespace, `x@y` (AQL
        // v0.13: a branch is a namespace).
        let namespace_clause = match branch {
            Some(b) => aql_str(&format!("{namespace}@{b}")),
            None => aql_str(namespace),
        };
        Ok(Self { ep, namespace_clause, session_id: session_id.to_string(), owner: owner.to_string(), app: None, item: None, org: None, project: None, point: Default::default() })
    }

    /// Where the user is, from the turn's `ui_context` (`app`; `kind` and `name`).
    pub fn at(mut self, ui: Option<&Value>) -> Self {
        let s = |k: &str| ui.and_then(|u| u.get(k)).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()).map(String::from);
        self.app = s("app").or_else(|| s("section"));
        self.item = match (s("kind"), s("name")) {
            (Some(k), Some(n)) => Some(format!("{k} {n}")),
            (None, Some(n)) => Some(n),
            _ => None,
        };
        self.org = ui.and_then(|u| u.get("org")).and_then(|o| o.get("handle")).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()).map(String::from);
        self.project = s("project");
        self
    }

    /// The owner's turns from their other sessions (see `Recalled::earlier`).
    async fn earlier(&self, message: &str, limit: usize) -> Vec<Value> {
        let ns = self.namespace_clause.clone();
        let mut found: Vec<Value> = Vec::new();
        if let Some(item) = &self.item {
            // Newest first in ADB, so a busy item's latest turns are the ones read.
            let mut same = self.query(&format!("RECALL FROM EPISODIC WHERE owner = {} AND item = {} ORDER BY created_at DESC LIMIT 40 NAMESPACE {ns}", aql_str(&self.owner), aql_str(item))).await;
            same.sort_by_key(|r| std::cmp::Reverse(created_at(r)));
            found.extend(same);
        }
        if !message.trim().is_empty() {
            let aql = format!("RECALL FROM EPISODIC LIKE $m NAMESPACE {ns} LIMIT 40");
            match adb_query(&self.ep, &aql, Some(&serde_json::json!({ "m": message }))).await {
                Ok(r) => found.extend(records(&r)),
                Err(e) => warn!(error = %e, "agent memory: earlier conversations not recalled"),
            }
        }
        let mut seen = HashSet::new();
        // Picked by item, then likeness; shown newest first, each with its time,
        // so "the last thing I said" has one answer.
        let mut picked: Vec<Value> = found
            .into_iter()
            .filter(|r| self.earlier_turn(r))
            .filter(|r| key(r).is_some_and(|k| seen.insert(k)))
            .take(limit)
            .collect();
        picked.sort_by_key(|r| std::cmp::Reverse(created_at(r)));
        picked
    }

    /// Whether `r` is one of this owner's turns from another session: a turn with
    /// no owner (stored before turns carried one) is left out, as the space is
    /// shared by the agent's users.
    fn earlier_turn(&self, r: &Value) -> bool {
        r.pointer("/data/owner").and_then(|o| o.as_str()) == Some(self.owner.as_str())
            && r.pointer("/data/session_id").and_then(|s| s.as_str()) != Some(self.session_id.as_str())
            && r.pointer("/data/content").and_then(|c| c.as_str()).is_some_and(|c| !c.trim().is_empty())
    }

    /// AC-20: the memory point of what this turn read (`None`: an ADB without DB-7, or no read).
    pub fn memory_point(&self) -> Option<Value> {
        self.point.lock().unwrap().clone()
    }

    async fn query(&self, aql: &str) -> Vec<Value> {
        match adb_query(&self.ep, aql, None).await {
            Ok(r) => {
                if let Some(p) = point_of(&r) {
                    *self.point.lock().unwrap() = Some(p);
                }
                records(&r)
            }
            Err(e) => {
                warn!(error = %e, aql = %aql, "agent memory: recall failed; continuing without it");
                Vec::new()
            }
        }
    }

    /// The facts most relevant to `message` (`RECALL … LIKE $q`), or `None` when
    /// this ADB can't rank (older, or no durable engine): the caller falls back.
    async fn relevant_facts(&self, message: &str, tier: &TierMode) -> Option<Vec<Value>> {
        let mut aql = format!("RECALL FROM SEMANTIC LIKE $q NAMESPACE {}", self.namespace_clause.clone());
        if let Some(c) = tier.min_confidence {
            aql.push_str(&format!(" CONFIDENCE {c:?}"));
        }
        aql.push_str(&format!(" LIMIT {}", tier.limit.unwrap_or(FACTS as u64)));
        match adb_query(&self.ep, &aql, Some(&serde_json::json!({ "q": message }))).await {
            Ok(r) => Some(records(&r)),
            Err(e) => {
                warn!(error = %e, "agent memory: relevance recall unavailable; using the newest facts");
                None
            }
        }
    }

    /// Knowledge linked to `facts` (D3): other facts about the entities they mention,
    /// and the records their (non-fact) records link to or from — at least
    /// `min_weight`, strongest first, at most `limit`, none already in `facts`.
    async fn related(&self, facts: &[Value], limit: usize, min_weight: f64) -> Vec<(f64, Value)> {
        let ns = self.namespace_clause.clone();
        let mut entities: Vec<String> = Vec::new();
        let mut records: Vec<String> = Vec::new();
        for f in facts {
            match fact_ends(f) {
                Some((s, o)) => entities.extend(std::iter::once(s).chain(o)),
                None => records.extend(key(f)),
            }
        }
        entities.sort();
        entities.dedup();
        let mut found: Vec<Value> = Vec::new();
        if !entities.is_empty() {
            let list = aql_list(&entities);
            for end in ["subject", "object"] {
                found.extend(self.query(&format!("RECALL FROM SEMANTIC WHERE {end} IN {list} NAMESPACE {ns} LIMIT 50")).await);
            }
        }
        if !records.is_empty() {
            found.extend(
                self.query(&format!(
                    "RECALL FROM SEMANTIC WHERE key IN {} NAMESPACE {ns} FOLLOW LINKS WEIGHT {min_weight:?}",
                    aql_list(&records)
                ))
                .await,
            );
        }
        let mut seen: HashSet<String> = facts.iter().filter_map(key).collect();
        let mut out: Vec<(f64, Value)> = found
            .into_iter()
            // Entity stubs (key and name only) say nothing on their own.
            .filter(|r| fact_ends(r).is_some() || r.pointer("/data/content").is_some())
            .filter(|r| self.visible(r))
            .filter(|r| key(r).is_some_and(|k| seen.insert(k)))
            .map(|r| (weight(&r), r))
            .filter(|(w, _)| *w >= min_weight)
            .collect();
        out.sort_by(|a, b| b.0.total_cmp(&a.0));
        out.truncate(limit);
        out
    }

    pub async fn recall(&self, tiers: &MemoryTierConfig, message: &str) -> Recalled {
        let (sid, ns) = (aql_str(&self.session_id), self.namespace_clause.clone());
        let mut out = Recalled::default();
        if tiers.working_read() {
            let n = tiers.working.limit.unwrap_or(20);
            out.working = self.query(&format!("RECALL FROM WORKING WHERE session_id = {sid} NAMESPACE {ns} LIMIT {n}")).await;
        }
        if tiers.episodic_read() {
            let n = tiers.episodic.limit.unwrap_or(20);
            out.episodic = self.query(&format!("RECALL FROM EPISODIC WHERE session_id = {sid} NAMESPACE {ns} LIMIT {n}")).await;
        }
        if tiers.semantic_read() {
            let limit = tiers.semantic.limit.unwrap_or(FACTS as u64) as usize;
            let relevant = match message.trim().is_empty() {
                true => None,
                false => self.relevant_facts(message, &tiers.semantic).await,
            };
            out.facts = match relevant {
                Some(facts) => facts,
                // No message, or an ADB that can't rank: the newest facts.
                None => {
                    let mut facts = self.query(&format!("RECALL FROM SEMANTIC NAMESPACE {ns} LIMIT 200")).await;
                    facts.sort_by_key(|r| std::cmp::Reverse(created_at(r)));
                    facts.truncate(limit);
                    facts
                }
            };
            // Reflected facts are their owner's (F-L3).
            out.facts.retain(|r| self.visible(r));
            rerank(&mut out.facts);
            let related = tiers.semantic.related.unwrap_or(RELATED) as usize;
            if related > 0 && !out.facts.is_empty() {
                let min = tiers.semantic.related_min_weight.unwrap_or(RELATED_MIN_WEIGHT);
                out.related = self.related(&out.facts, related, min).await;
            }
        }
        if tiers.episodic_read() {
            let n = tiers.episodic.earlier.unwrap_or(EARLIER) as usize;
            if n > 0 {
                out.earlier = self.earlier(message, n).await;
            }
        }
        if tiers.procedural_read() && !message.trim().is_empty() {
            // ADB matches (F-L2): the best procedure at or above the suggestion
            // threshold, scored in `metadata.confidence` — in this agent's own
            // space only (RT-13, CA-R6), and never a tool-catalogue record
            // (`kind = "tool"`), which would read as a canned answer.
            let aql = format!("RECALL FROM PROCEDURAL LIKE $m CONFIDENCE {PROCEDURE_SUGGESTS:?} LIMIT 5 NAMESPACE {ns}");
            out.procedure = match adb_query(&self.ep, &aql, Some(&serde_json::json!({ "m": message }))).await {
                Ok(r) => records(&r).into_iter()
                    .find(|p| p.pointer("/data/kind").and_then(|k| k.as_str()) != Some("tool"))
                    .map(|p| {
                    let score = p.pointer("/metadata/confidence").and_then(|v| v.as_f64());
                    // An ADB from before the score: the same overlap, computed here.
                    let pattern = p.pointer("/data/pattern").and_then(|v| v.as_str()).unwrap_or_default();
                    (score.unwrap_or_else(|| overlap(message, pattern)), p)
                }),
                Err(e) => {
                    warn!(error = %e, "agent memory: procedure match failed; continuing without it");
                    None
                }
            };
        }
        out
    }

    /// Whether `r` may reach this session's prompt: not another owner's (F-L3).
    fn visible(&self, r: &Value) -> bool {
        r.pointer("/data/owner").and_then(|o| o.as_str()).is_none_or(|o| o == self.owner)
    }

    /// The entity key of the session's user in reflected facts.
    fn user_key(&self) -> String {
        user_entity(&self.owner)
    }

    /// Store the facts a reflection found (F-L3): `user` as a subject or object is
    /// the session's user. Returns how many were stored.
    pub async fn store_reflection(&self, facts: &[Reflected]) -> usize {
        let ns = self.namespace_clause.clone();
        let user = self.user_key();
        let end = |k: &str| if k == "user" { user.clone() } else { k.to_string() };
        let mut stored = 0;
        for f in facts.iter().take(REFLECT_MAX) {
            let Some(mut fields) = fact_fields(f, &end) else { continue };
            fields.push(format!("source = \"reflection\", owner = {}, session_id = {}", aql_str(&self.owner), aql_str(&self.session_id)));
            // AQL v0.13 has no facts: a reflected fact is a record keyed by its subject
            // and predicate (one current value each, as facts were), updated in place
            // when it is known already.
            let key = format!("fact:{}|{}", end(&f.subject), f.predicate);
            let update = format!("UPDATE INTO SEMANTIC WHERE key = {} ({}) NAMESPACE {ns}", aql_str(&key), fields.join(", "));
            let updated = match adb_query(&self.ep, &update, None).await {
                Ok(r) => r.pointer("/data/count").and_then(|c| c.as_u64()).unwrap_or(0) > 0,
                Err(e) => {
                    warn!(error = %e, "agent memory: a reflected fact was not stored");
                    continue;
                }
            };
            if updated {
                stored += 1;
                continue;
            }
            let store = format!("STORE INTO SEMANTIC (key = {}, {}) NAMESPACE {ns}", aql_str(&key), fields.join(", "));
            match adb_query(&self.ep, &store, None).await {
                Ok(_) => stored += 1,
                Err(e) => warn!(error = %e, "agent memory: a reflected fact was not stored"),
            }
        }
        stored
    }

    /// Store the turn: the user message in WORKING (for the session, with its
    /// TTL), and both sides in EPISODIC, kept, with the owner and where they were.
    pub async fn store_turn(&self, tiers: &MemoryTierConfig, ttl_secs: u64, user: &str, reply: &str, tool_calls: u32, iterations: u32) {
        let (sid, ns) = (aql_str(&self.session_id), self.namespace_clause.clone());
        let mut whose = format!("owner = {}", aql_str(&self.owner));
        if let Some(a) = &self.app {
            whose.push_str(&format!(", app = {}", aql_str(a)));
        }
        if let Some(i) = &self.item {
            whose.push_str(&format!(", item = {}", aql_str(i)));
        }
        if let Some(o) = &self.org {
            whose.push_str(&format!(", org = {}", aql_str(o)));
        }
        if let Some(p) = &self.project {
            whose.push_str(&format!(", project = {}", aql_str(p)));
        }
        let mut writes = Vec::new();
        if tiers.working_write() && !user.is_empty() {
            // With its owner, as in EPISODIC: an erasure by person finds it.
            writes.push(format!(
                "STORE INTO WORKING (session_id = {sid}, role = \"user\", content = {}, owner = {}) TTL {ttl_secs}s NAMESPACE {ns}",
                aql_str(user), aql_str(&self.owner)
            ));
        }
        if tiers.episodic_write() && !user.is_empty() {
            writes.push(format!(
                "STORE INTO EPISODIC (session_id = {sid}, role = \"user\", content = {}, {whose}) NAMESPACE {ns}",
                aql_str(user)
            ));
        }
        if tiers.episodic_write() && !reply.is_empty() {
            writes.push(format!(
                "STORE INTO EPISODIC (session_id = {sid}, role = \"assistant\", content = {}, tool_calls_made = {tool_calls}, iterations = {iterations}, {whose}) NAMESPACE {ns}",
                aql_str(reply)
            ));
        }
        for aql in writes {
            if let Err(e) = adb_query(&self.ep, &aql, None).await {
                warn!(error = %e, "agent memory: store failed; the turn is not remembered");
            }
        }
    }
}

/// The entity key of a user in reflected facts: `user:<id>`.
pub fn user_entity(owner: &str) -> String {
    let id: String = owner.chars().map(|c| if c.is_alphanumeric() || "-_.@".contains(c) { c } else { '-' }).collect();
    format!("user:{}", if id.is_empty() { "anonymous" } else { &id })
}

/// A reflected fact's fields as a triple: `subject`, `predicate` and `object`
/// always, with `object_type` saying whether the object is a thing (`entity`, an
/// entity key; `user` becomes the session's user through `end`) or a value (the
/// model's `value`: a number, a date, free text). `None` without an object.
fn fact_fields(f: &Reflected, end: &dyn Fn(&str) -> String) -> Option<Vec<String>> {
    let (object, kind) = match (&f.object, &f.value) {
        (Some(o), _) => (end(o), OBJECT_ENTITY),
        (None, Some(v)) => (v.clone(), OBJECT_VALUE),
        (None, None) => return None,
    };
    let mut fields = vec![
        format!("subject = {}", aql_str(&end(&f.subject))),
        format!("predicate = {}", aql_str(&f.predicate)),
        format!("object = {}", aql_str(&object)),
        format!("object_type = {}", aql_str(kind)),
    ];
    if let Some(c) = &f.content {
        fields.push(format!("content = {}", aql_str(c)));
    }
    fields.push(format!("confidence = {:?}", f.confidence.clamp(0.0, 1.0)));
    Some(fields)
}

/// A fact a reflection found (F-L3).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Reflected {
    pub subject: String,
    pub predicate: String,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default, deserialize_with = "text_value")]
    pub value: Option<String>,
    /// The fact in a sentence (what the prompt shows when it is recalled).
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default = "default_confidence")]
    pub confidence: f64,
}

fn default_confidence() -> f64 {
    0.8
}

/// A value as text: models answer `"value": 36` as often as `"value": "36"`.
fn text_value<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s),
        Some(v) => Some(v.to_string()),
    })
}

/// The reflection's system prompt (F-L3).
pub const REFLECT_PROMPT: &str = "You maintain an assistant's long-term memory. From the conversation, \
pick out lasting facts the USER stated or confirmed in the last exchange: about themselves, their work, \
preferences, plans, decisions and the things they deal with. Leave out small talk, questions, guesses, \
the assistant's own suggestions, and anything only true for this moment. \
Answer with JSON only: {\"facts\": [{\"subject\": \"user\", \"predicate\": \"lives_in\", \"object\": \"city:lisbon\", \
\"content\": \"The user lives in Lisbon\", \"confidence\": 0.9}]}. Use \"user\" for the user; other subjects \
and objects are keys like \"org:acme\" or \"person:dana\" (lowercase, reuse a known key when it names the same thing); \
predicates are snake_case verbs; use \"value\" instead of \"object\" for a number, date or free text. \
No lasting facts: {\"facts\": []}.";

/// The reflection's user message: the exchange, a little context before it, and
/// the entity keys memory already knows.
pub fn reflection_input(context: &[(String, String)], user: &str, reply: &str, known: &[String]) -> String {
    let mut s = String::new();
    if !context.is_empty() {
        s.push_str("Earlier:\n");
        for (role, text) in context {
            s.push_str(&format!("{role}: {}\n", text.chars().take(1_000).collect::<String>()));
        }
    }
    s.push_str(&format!("\nLast exchange:\nuser: {user}\nassistant: {}\n", reply.chars().take(2_000).collect::<String>()));
    if !known.is_empty() {
        s.push_str(&format!("\nKnown keys: {}\n", known.join(", ")));
    }
    s
}

/// The facts in a reflection's answer: the first JSON object in it (models wrap it
/// in prose or code fences), entries without subject or predicate dropped.
pub fn parse_reflection(answer: &str) -> Vec<Reflected> {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        facts: Vec<Value>,
    }
    let (Some(start), Some(end)) = (answer.find('{'), answer.rfind('}')) else { return Vec::new() };
    let Some(json) = answer.get(start..=end) else { return Vec::new() };
    let Ok(a) = serde_json::from_str::<Answer>(json) else { return Vec::new() };
    a.facts
        .into_iter()
        .filter_map(|f| serde_json::from_value::<Reflected>(f).ok())
        .filter(|f| !f.subject.trim().is_empty() && !f.predicate.trim().is_empty() && (f.object.is_some() || f.value.is_some()))
        .collect()
}

impl Recalled {
    /// The entity keys of the recalled facts, for a reflection to reuse.
    pub fn known_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .facts
            .iter()
            .chain(self.related.iter().map(|(_, r)| r))
            .filter_map(fact_ends)
            .flat_map(|(s, o)| std::iter::once(s).chain(o))
            .collect();
        keys.sort();
        keys.dedup();
        keys.truncate(30);
        keys
    }

    /// The flow a procedure that matches the message well enough runs
    /// (`flow: <namespace>/<name>` in its record), if it names one: the agent runs
    /// it instead of answering from the procedure's steps or the LLM.
    pub fn procedure_flow(&self) -> Option<(String, String)> {
        let (score, p) = self.procedure.as_ref()?;
        if *score < PROCEDURE_ANSWERS {
            return None;
        }
        let (ns, name) = p.pointer("/data/flow")?.as_str()?.trim().split_once('/')?;
        (!ns.is_empty() && !name.is_empty()).then(|| (ns.to_string(), name.to_string()))
    }

    /// The answer of a procedure that matches the message well enough (F4).
    pub fn procedure_answer(&self) -> Option<String> {
        let (score, p) = self.procedure.as_ref()?;
        (*score >= PROCEDURE_ANSWERS).then(|| steps(p)).filter(|s| !s.is_empty())
    }

    /// The "What you remember" section for the system prompt (F2), or `None`.
    pub fn prompt_section(&self) -> Option<String> {
        let mut lines = Vec::new();
        for f in &self.facts {
            lines.push(format!("- {}", text(f)));
        }
        for (w, r) in &self.related {
            lines.push(format!("- (related, link weight {w:.2}) {}", text(r)));
        }
        if let Some((score, p)) = &self.procedure {
            if *score >= PROCEDURE_SUGGESTS && *score < PROCEDURE_ANSWERS {
                let pattern = p.pointer("/data/pattern").and_then(|v| v.as_str()).unwrap_or_default();
                lines.push(format!("- A procedure that may apply (for \"{pattern}\"): {}", steps(p)));
            }
        }
        let mut section = String::new();
        if !lines.is_empty() {
            section.push_str("\n\n## What you remember\nFrom your long-term memory (most relevant first); use it if relevant:\n");
            for l in lines {
                if section.len() + l.len() + 1 > PROMPT_BUDGET {
                    break;
                }
                section.push_str(&l);
                section.push('\n');
            }
        }
        if let Some(e) = self.earlier_section() {
            section.push_str(&e);
        }
        (!section.is_empty()).then_some(section)
    }

    /// "Your earlier conversations": this user's turns from their other sessions.
    fn earlier_section(&self) -> Option<String> {
        if self.earlier.is_empty() {
            return None;
        }
        let mut s = String::from(
            "\n\n## Your earlier conversations with this user\n\
             From their other sessions, newest first (times in UTC); use them if relevant, \
             and say so when you rely on one:\n",
        );
        let start = s.len();
        for r in &self.earlier {
            let d = r.get("data").cloned().unwrap_or(Value::Null);
            let get = |k: &str| d.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let mut said: String = get("content").chars().take(EARLIER_CHARS).collect();
            if get("content").chars().count() > EARLIER_CHARS {
                said.push('…');
            }
            let place = [get("project"), get("app"), get("item")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");
            let when = when_of(&created_at(r));
            let who = if get("role") == "assistant" { "you" } else { "they" };
            let line = format!("- [{when}{}] {who}: {}\n", if place.is_empty() { String::new() } else { format!(", {place}") }, said.replace('\n', " "));
            if s.len() - start + line.len() > PROMPT_BUDGET {
                break;
            }
            s.push_str(&line);
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quoting_escapes_quotes_and_backslashes() {
        assert_eq!(aql_str(r#"say "hi" C:\x"#), r#""say \"hi\" C:\\x""#);
    }

    #[test]
    fn overlap_is_jaccard_on_words() {
        assert!((overlap("please reset my password now", "reset my password") - 0.6).abs() < 1e-9);
        assert_eq!(overlap("", ""), 0.0);
    }

    #[test]
    fn reflections_parse_from_wrapped_json() {
        let a = "Sure:\n```json\n{\"facts\": [{\"subject\": \"user\", \"predicate\": \"lives_in\", \"object\": \"city:lisbon\"}, \
                 {\"subject\": \"user\", \"predicate\": \"age\", \"value\": 36, \"confidence\": 0.6}, {\"subject\": \"user\"}]}\n```";
        let f = parse_reflection(a);
        assert_eq!(f.len(), 2, "{f:?}");
        assert_eq!((f[0].object.as_deref(), f[0].confidence), (Some("city:lisbon"), 0.8));
        assert_eq!((f[1].value.as_deref(), f[1].confidence), (Some("36"), 0.6));
        assert!(parse_reflection("nothing to remember").is_empty());
        assert!(parse_reflection("{\"facts\": []}").is_empty());
    }

    #[test]
    fn reflected_facts_are_stored_as_triples() {
        let f = parse_reflection("{\"facts\": [{\"subject\": \"user\", \"predicate\": \"works_at\", \"object\": \"user\"}, \
                 {\"subject\": \"user\", \"predicate\": \"has_order_number\", \"value\": \"ORD-1042\", \"content\": \"The order is ORD-1042\"}]}");
        let end = |k: &str| if k == "user" { "user:u1".to_string() } else { k.to_string() };
        let entity = fact_fields(&f[0], &end).unwrap();
        assert!(entity.contains(&"object = \"user:u1\"".to_string()) && entity.contains(&"object_type = \"entity\"".to_string()), "{entity:?}");
        let value = fact_fields(&f[1], &end).unwrap();
        assert_eq!(&value[..4], ["subject = \"user:u1\"", "predicate = \"has_order_number\"", "object = \"ORD-1042\"", "object_type = \"value\""]);
        assert!(value.contains(&"content = \"The order is ORD-1042\"".to_string()));
        // A value is not an entity: related knowledge isn't looked up for it.
        let rec = json!({ "data": { "subject": "user:u1", "predicate": "has_order_number", "object": "ORD-1042", "object_type": "value" } });
        assert_eq!(fact_ends(&rec), Some(("user:u1".into(), None)));
        let rec = json!({ "data": { "subject": "user:u1", "predicate": "works_at", "object": "org:acme", "object_type": "entity" } });
        assert_eq!(fact_ends(&rec), Some(("user:u1".into(), Some("org:acme".into()))));
    }

    #[test]
    fn defaults_follow_f3() {
        let t: MemoryTierConfig = serde_json::from_value(json!({ "semantic": { "write": true } })).unwrap();
        assert!(t.working_read() && t.working_write() && t.episodic_read() && t.episodic_write());
        assert!(t.semantic_read() && !t.procedural_read());
    }

    #[test]
    fn facts_rank_by_relevance_and_confidence() {
        let f = |c: f64, conf: f64, k: &str| json!({ "id": k, "data": { "key": k, "subject": "a", "predicate": "p", "confidence": conf }, "metadata": { "confidence": c } });
        let plain = json!({ "id": "n", "data": { "key": "n", "content": "note" }, "metadata": { "confidence": 0.6 } });
        let mut facts = vec![f(0.7, 0.2, "weak"), plain, f(0.65, 1.0, "strong")];
        rerank(&mut facts);
        let order: Vec<&str> = facts.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(order, ["strong", "n", "weak"]);
        assert_eq!(fact_ends(&facts[0]), Some(("a".into(), None)));
        assert!(fact_ends(&facts[1]).is_none());
    }

    #[test]
    fn related_lines_follow_the_facts() {
        let r = Recalled {
            facts: vec![json!({ "data": { "content": "Ada works at Acme" } })],
            related: vec![(0.8, json!({ "data": { "content": "Acme is based in London" } }))],
            ..Default::default()
        };
        let s = r.prompt_section().unwrap();
        let (a, b) = (s.find("Ada works at Acme").unwrap(), s.find("(related, link weight 0.80) Acme is based in London").unwrap());
        assert!(a < b, "{s}");
    }

    #[test]
    fn earlier_conversations_are_the_owners_from_other_sessions() {
        let m = AgentMemory {
            ep: AdbEndpoint { http: String::new(), flight: String::new() },
            namespace_clause: aql_str("ns"),
            session_id: "a:s1".into(),
            owner: "u1".into(),
            app: None,
            item: None,
            org: None,
            project: None,
            point: Default::default(),
        };
        let turn = |owner: Option<&str>, sid: &str| {
            let mut d = json!({ "session_id": sid, "role": "user", "content": "hello" });
            if let Some(o) = owner { d["owner"] = json!(o); }
            json!({ "data": d })
        };
        assert!(m.earlier_turn(&turn(Some("u1"), "a:s0")));
        assert!(!m.earlier_turn(&turn(Some("u1"), "a:s1")), "this session's turns are its history already");
        assert!(!m.earlier_turn(&turn(Some("u2"), "a:s0")), "never another user's");
        assert!(!m.earlier_turn(&turn(None, "a:s0")), "a turn with no owner could be anyone's");
    }

    #[test]
    fn where_the_user_is_comes_from_ui_context() {
        let m = AgentMemory {
            ep: AdbEndpoint { http: String::new(), flight: String::new() }, namespace_clause: aql_str("ns"), session_id: "s".into(), owner: "u".into(),
            app: None, item: None, org: None, project: None, point: Default::default(),
        }
        .at(Some(&json!({ "app": "Studio", "kind": "flow", "name": "acme-p1/hello", "org": { "handle": "acme" }, "project": "acme-p1" })));
        assert_eq!((m.app.as_deref(), m.item.as_deref()), (Some("Studio"), Some("flow acme-p1/hello")));
        assert_eq!((m.org.as_deref(), m.project.as_deref()), (Some("acme"), Some("acme-p1")));
    }

    #[test]
    fn earlier_turns_follow_what_is_remembered() {
        let r = Recalled {
            facts: vec![json!({ "data": { "content": "Ada works at Acme" } })],
            earlier: vec![
                json!({ "data": { "role": "user", "content": "Why does st1-fault fail?", "app": "Studio", "item": "flow a3t-test/st1-fault" }, "metadata": { "created_at": "2026-11-18T10:00:00Z" } }),
                json!({ "data": { "role": "assistant", "content": "Its second step raises on purpose." }, "metadata": { "created_at": "2026-11-18T10:00:01Z" } }),
            ],
            ..Default::default()
        };
        let s = r.prompt_section().unwrap();
        let (a, b) = (s.find("Ada works at Acme").unwrap(), s.find("## Your earlier conversations").unwrap());
        assert!(a < b, "{s}");
        assert!(s.contains("[2026-11-18 10:00, Studio · flow a3t-test/st1-fault] they: Why does st1-fault fail?"), "{s}");
        assert_eq!(when_of("2026-11-22T15:45:08.155099Z"), "2026-11-22 15:45");
        assert_eq!(when_of(""), "");
        assert!(s.contains("you: Its second step raises on purpose."), "{s}");
        let only = Recalled { earlier: r.earlier.clone(), ..Default::default() };
        assert!(only.prompt_section().unwrap().starts_with("\n\n## Your earlier conversations"));
    }

    #[test]
    fn a_matching_procedure_names_the_flow_it_runs() {
        let p = json!({ "data": { "pattern": "where is my order", "flow": "ann-demo/flow_ann_demo_order_status" } });
        let hit = Recalled { procedure: Some((0.8, p.clone())), ..Default::default() };
        assert_eq!(hit.procedure_flow(), Some(("ann-demo".into(), "flow_ann_demo_order_status".into())));
        let weak = Recalled { procedure: Some((0.3, p)), ..Default::default() };
        assert_eq!(weak.procedure_flow(), None, "a weak match runs nothing");
        let plain = Recalled { procedure: Some((0.9, json!({ "data": { "pattern": "x", "steps": ["a"] } }))), ..Default::default() };
        assert_eq!(plain.procedure_flow(), None, "a procedure without a flow answers with its steps");
    }

    #[test]
    fn prompt_section_lists_facts_and_a_weak_procedure_only() {
        let fact = json!({ "data": { "content": "Sriram prefers dark mode" } });
        let p = json!({ "data": { "pattern": "reset password", "steps": ["Open settings", "Reset"] } });
        let weak = Recalled { facts: vec![fact.clone()], procedure: Some((0.3, p.clone())), ..Default::default() };
        let s = weak.prompt_section().unwrap();
        assert!(s.contains("Sriram prefers dark mode") && s.contains("Open settings; Reset"), "{s}");
        assert!(weak.procedure_answer().is_none());
        let strong = Recalled { procedure: Some((0.6, p)), ..Default::default() };
        assert_eq!(strong.procedure_answer().as_deref(), Some("Open settings; Reset"));
        assert!(strong.prompt_section().is_none(), "a strong match answers instead");
        assert!(Recalled::default().prompt_section().is_none());
    }
}
