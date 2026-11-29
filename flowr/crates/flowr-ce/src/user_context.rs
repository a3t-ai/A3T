//! What the user is working on, kept with every chat message.
//!
//! Each turn from a console (or editor) chat carries `ui_context`: the org and
//! project selected, the app, the item open (with its config text), the things
//! worked on recently, and the client. Before the agent sees it, [`settle`]:
//!
//! - **decides the org from the project**, which the browser can't be trusted
//!   to name: a project owned by an org is that org's; a personal project has
//!   none. The context is a hint, never authority — every tool call is still
//!   checked against the person's own rights;
//! - **merges the recent list** with the one remembered from their other
//!   sessions and devices (newest first, [`RECENT_MAX`]);
//! - **remembers** it in ADB WORKING memory, in the person's own namespace
//!   `_ctx.<user>` of the org's ADB, for [`TTL_SECS`] — without the editor text
//!   (unsaved drafts and config text go to the prompt only). The write does not
//!   hold up the turn.
//!
//! Written only when a chat message is sent (not as the person navigates).

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tracing::warn;

use crate::handlers::agent_memory::{aql_str, records};
use crate::handlers::call_adb::{adb_query, resolve_adb};
use crate::handlers::call_lancedb::{query_platform_table, sql_quote};

/// How long a context is remembered after the last message.
pub const TTL_SECS: u64 = 8 * 3600;
/// How many recently worked-on items are kept.
pub const RECENT_MAX: usize = 8;
/// The longest the turn waits to read the remembered context.
const READ_WAIT: Duration = Duration::from_millis(1500);
const KIND: &str = "user_context";

/// The person's context namespace: `_ctx.<user>`, kept to what a namespace may hold.
pub fn namespace(user: &str) -> String {
    let id: String = user.chars().map(|c| if c.is_alphanumeric() || "-_.@".contains(c) { c } else { '-' }).take(160).collect();
    format!("_ctx.{}", if id.is_empty() { "anonymous" } else { &id })
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|x| !x.is_empty())
}

/// An entry of a recent list, as `{kind, name, app?, at?}`; anything else is dropped.
fn recent_entry(v: &Value) -> Option<Value> {
    let (kind, name) = (s(v, "kind")?, s(v, "name")?);
    let mut e = json!({ "kind": kind.chars().take(40).collect::<String>(), "name": name.chars().take(200).collect::<String>() });
    if let Some(a) = s(v, "app") { e["app"] = json!(a.chars().take(60).collect::<String>()); }
    if let Some(t) = s(v, "at") { e["at"] = json!(t.chars().take(40).collect::<String>()); }
    Some(e)
}

/// `now` first, then `before`, one entry per kind and name, newest first.
pub fn merge_recent(now: &[Value], before: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut all: Vec<Value> = now.iter().chain(before.iter()).filter_map(recent_entry).collect();
    // Stable: entries without a time keep their place after the timed ones of the same list.
    all.sort_by(|a, b| s(b, "at").unwrap_or("").cmp(s(a, "at").unwrap_or("")));
    all.retain(|e| seen.insert(format!("{}|{}", s(e, "kind").unwrap_or(""), s(e, "name").unwrap_or(""))));
    all.truncate(RECENT_MAX);
    all
}

/// The org a project belongs to: `Some(Some(handle))` for an org's project,
/// `Some(None)` for a personal one, `None` when it isn't a known project.
async fn org_of(storage: &dyn flowr_storage::StorageBackend, project: &str) -> Option<Option<String>> {
    let row = query_platform_table(storage, "projects", Some(format!("namespace = {}", sql_quote(project))), 1).await.ok()?.into_iter().next()?;
    let col = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    Some((col("owner_kind") == "org").then(|| col("owner")).filter(|o| !o.is_empty()))
}

/// Settle the turn's `ui_context` (see the module docs) and remember it.
pub async fn settle(storage: std::sync::Arc<dyn flowr_storage::StorageBackend>, user: &str, ui: &mut Value) {
    let Some(obj) = ui.as_object_mut() else { return };
    // The org follows the project; with no project selected, the browser's choice
    // stands as a hint, said as such.
    if let Some(project) = obj.get("project").and_then(|v| v.as_str()).map(str::trim).filter(|p| !p.is_empty()).map(String::from) {
        match org_of(storage.as_ref(), &project).await {
            Some(Some(org)) => { obj.insert("org".into(), json!({ "handle": org })); }
            Some(None) => { obj.insert("org".into(), json!({ "personal": true })); }
            None => { obj.remove("org"); obj.insert("project_unknown".into(), json!(true)); }
        }
    } else if let Some(org) = obj.get_mut("org").and_then(|o| o.as_object_mut()) {
        org.insert("selected_only".into(), json!(true));
    }
    // Only an org settled from the project is kept; a choice the browser made
    // alone stays a hint for this turn's prompt.
    let org = obj.get("org").filter(|o| o.get("selected_only").is_none())
        .and_then(|o| o.get("handle")).and_then(|h| h.as_str()).unwrap_or_default().to_string();

    let resource = crate::agent_space::org_adb(&org);
    let ep = match resolve_adb(storage.as_ref(), &resource).await {
        Ok(ep) => ep,
        Err(e) => {
            warn!(error = %e, "user context: no ADB; this turn's context is not remembered");
            return;
        }
    };
    let ns = aql_str(&namespace(user));

    // Recent items from the person's other sessions and devices.
    let now: Vec<Value> = obj.get("recent").and_then(|r| r.as_array()).cloned().unwrap_or_default();
    let read = format!("RECALL FROM WORKING WHERE kind = {} NAMESPACE {ns} LIMIT 200", aql_str(KIND));
    let before: Vec<Value> = match tokio::time::timeout(READ_WAIT, adb_query(&ep, &read, None)).await {
        Ok(Ok(r)) => records(&r)
            .into_iter()
            .max_by(|a, b| a.pointer("/data/at").and_then(|v| v.as_str()).unwrap_or("").cmp(b.pointer("/data/at").and_then(|v| v.as_str()).unwrap_or("")))
            .and_then(|r| r.pointer("/data/recent").and_then(|v| v.as_str()).and_then(|t| serde_json::from_str::<Vec<Value>>(t).ok()))
            .unwrap_or_default(),
        Ok(Err(e)) => { warn!(error = %e, "user context: earlier context not read"); Vec::new() }
        Err(_) => { warn!("user context: earlier context not read in time"); Vec::new() }
    };
    let mut recent = merge_recent(&now, &before);

    // Remembered without any text: what is open, not what it says.
    let mut keep = Map::new();
    for k in ["app", "kind", "name", "section", "project", "client"] {
        if let Some(v) = obj.get(k).and_then(|v| v.as_str()) { keep.insert(k.into(), json!(v)); }
    }
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    // What's open now is the newest thing worked on: remembered first among the
    // recent ones (so another device sees it), but said on its own in this turn.
    let open = match (keep.get("kind").and_then(|v| v.as_str()), keep.get("name").and_then(|v| v.as_str())) {
        (Some(k), Some(n)) => Some(json!({ "kind": k, "name": n, "app": keep.get("app").cloned().unwrap_or(Value::Null), "at": at })),
        _ => None,
    };
    let remembered = merge_recent(&open.iter().cloned().chain(recent.iter().cloned()).collect::<Vec<_>>(), &[]);
    if let Some(o) = &open {
        recent.retain(|e| !(s(e, "kind") == s(o, "kind") && s(e, "name") == s(o, "name")));
    }
    obj.insert("recent".into(), Value::Array(recent));

    let fields = [
        format!("kind = {}", aql_str(KIND)),
        format!("user = {}", aql_str(user)),
        format!("org = {}", aql_str(&org)),
        format!("context = {}", aql_str(&Value::Object(keep).to_string())),
        format!("recent = {}", aql_str(&Value::Array(remembered).to_string())),
        format!("at = {}", aql_str(&at)),
    ];
    let write = format!("STORE INTO WORKING ({}) TTL {TTL_SECS}s NAMESPACE {ns}", fields.join(", "));
    tokio::spawn(async move {
        if let Err(e) = adb_query(&ep, &write, None).await {
            warn!(error = %e, "user context: not remembered");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_is_per_user() {
        assert_eq!(namespace("qa-admin@a3t.io"), "_ctx.qa-admin@a3t.io");
        assert_eq!(namespace("a b|c"), "_ctx.a-b-c");
        assert_eq!(namespace(""), "_ctx.anonymous");
    }

    #[test]
    fn recent_is_merged_newest_first_once_each() {
        let now = vec![json!({"kind":"trigger","name":"p/hook","app":"Triggers","at":"2026-11-27T10:05:00Z"})];
        let before = vec![
            json!({"kind":"trigger","name":"p/hook","at":"2026-11-27T09:00:00Z"}),
            json!({"kind":"canvas","name":"p/flow","at":"2026-11-27T10:00:00Z"}),
            json!({"kind":"oops"}),
        ];
        let m = merge_recent(&now, &before);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0]["name"], "p/hook");
        assert_eq!(m[0]["app"], "Triggers");
        assert_eq!(m[1]["kind"], "canvas");
    }

    #[test]
    fn recent_is_capped() {
        let now: Vec<Value> = (0..20).map(|i| json!({"kind":"agent","name":format!("p/a{i}"),"at":format!("2026-11-27T10:{i:02}:00Z")})).collect();
        let m = merge_recent(&now, &[]);
        assert_eq!(m.len(), RECENT_MAX);
        assert_eq!(m[0]["name"], "p/a19");
    }
}
