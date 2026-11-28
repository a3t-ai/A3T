//! `adb_topic` triggers (ADB stage F, F5): run a trigger's targets once per message
//! published to an ADB topic.
//!
//! A supervisor looks at the triggers every few seconds and keeps one reader task
//! per enabled `adb_topic` trigger. A reader subscribes on first run (the
//! subscription id is saved in the trigger, so a restart resumes where it acked),
//! long-polls ADB's `next_events`, delivers each message to the targets, and acks the
//! batch once the targets were started — at-least-once: a crash between delivery and
//! ack delivers those messages again. Every FlowR instance with the trigger holds its
//! own subscription, so each instance sees every message, in the same order.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use flowr_ce_agents::triggers::types::{Trigger, TriggerConfig};
use flowr_storage::StorageBackend;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::handlers::call_adb::{adb_query, resolve_adb, AdbEndpoint};

/// How often the supervisor reconciles reader tasks with the triggers.
const RECONCILE: Duration = Duration::from_secs(3);
/// `next_events` long-poll (ADB caps it at 30 s).
const WAIT_SECONDS: u64 = 20;
const RETRY: Duration = Duration::from_secs(2);

/// Start the supervisor (once, at startup, after triggers are restored).
pub fn spawn(storage: Arc<dyn StorageBackend>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(WAIT_SECONDS + 15))
            .build()
            .unwrap_or_default();
        // trigger id → (reader task, the config it was started with)
        let mut readers: HashMap<String, (JoinHandle<()>, String)> = HashMap::new();
        loop {
            let wanted: HashMap<String, Trigger> = flowr_ce_agents::trigger_manager()
                .list()
                .await
                .into_iter()
                .filter(|t| t.enabled && matches!(t.config, TriggerConfig::AdbTopic { .. }))
                .map(|t| (t.id.clone(), t))
                .collect();
            // Stop readers whose trigger went away, was paused or changed.
            readers.retain(|id, (task, key)| {
                let keep = !task.is_finished() && wanted.get(id).map(reader_key).as_deref() == Some(key.as_str());
                if !keep {
                    task.abort();
                }
                keep
            });
            for (id, t) in wanted {
                if !readers.contains_key(&id) {
                    let key = reader_key(&t);
                    let task = tokio::spawn(read_topic(Arc::clone(&storage), client.clone(), id.clone()));
                    readers.insert(id, (task, key));
                }
            }
            tokio::time::sleep(RECONCILE).await;
        }
    })
}

/// What a reader depends on (resource, topic, filter, the topic's namespace);
/// not the subscription id, which the reader sets itself.
fn reader_key(t: &Trigger) -> String {
    match &t.config {
        TriggerConfig::AdbTopic { resource, topic, filter, .. } => json!([resource, topic, filter, topic_namespace(t)]).to_string(),
        _ => String::new(),
    }
}

/// The ADB namespace a trigger's topic lives in: its project's. A project's
/// trigger reads only that project's topics (`… NAMESPACE "<project>"`, the
/// topic ADB stores as `<project>/<topic>`), never another project's or the
/// org-wide ones. `None` (org-wide) only for the platform's own triggers and a
/// runtime pod's canvas trigger, whose topic (`canvas.<ns>.<name>`) already
/// names its project and is published by A3T itself.
fn topic_namespace(t: &Trigger) -> Option<String> {
    if flowr_policy::namespace::PLATFORM_NAMESPACES.contains(&t.namespace.as_str()) {
        return None;
    }
    if let (Some((ns, name)), TriggerConfig::AdbTopic { topic, .. }) = (crate::runtime_canvas(), &t.config) {
        if t.id == format!("runtime-{ns}-{name}") && *topic == crate::canvas_topic(&ns, &name) {
            return None;
        }
    }
    Some(if t.namespace.is_empty() { "default".to_string() } else { t.namespace.clone() })
}

/// ` NAMESPACE "<ns>"`, last in a topic statement (or nothing: org-wide).
fn in_namespace(ns: &Option<String>) -> String {
    ns.as_ref().map(|n| format!(" NAMESPACE {}", aql_str(n))).unwrap_or_default()
}

/// A double-quoted AQL string literal.
fn aql_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// An AQL literal for a filter value.
fn literal(v: &Value) -> String {
    match v {
        Value::String(s) => aql_str(s),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

fn subscribe_aql(topic: &str, filter: &Option<Value>, ns: &Option<String>) -> String {
    let mut q = format!("SUBSCRIBE TOPIC {}", aql_str(topic));
    let conds: Vec<String> = filter
        .as_ref()
        .and_then(|f| f.as_object())
        .map(|m| m.iter().map(|(k, v)| format!("{k} = {}", literal(v))).collect())
        .unwrap_or_default();
    if !conds.is_empty() {
        q.push_str(&format!(" WHERE {}", conds.join(" AND ")));
    }
    q.push_str(&in_namespace(ns));
    q
}

/// Call one of ADB's MCP tools (JSON over HTTP) and parse its JSON text result.
async fn mcp_tool(client: &reqwest::Client, ep: &AdbEndpoint, tool: &str, args: Value) -> Result<Value, String> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": tool, "arguments": args } });
    let url = format!("{}/mcp", ep.http);
    let resp: Value = flowr_mcp_core::with_adb_auth(client.post(&url), &url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("ADB {tool} request failed: {e}"))?
        .json()
        .await
        .map_err(|e| format!("ADB {tool} response: {e}"))?;
    let text = resp.pointer("/result/content/0/text").and_then(|t| t.as_str()).unwrap_or_default();
    if resp.pointer("/result/isError").and_then(|v| v.as_bool()) == Some(true) || resp.get("error").is_some() {
        return Err(if text.is_empty() { resp.to_string() } else { text.to_string() });
    }
    serde_json::from_str(text).map_err(|e| format!("ADB {tool}: {e}: {text}"))
}

/// ADB's `next_events` MCP tool: `{deliveries, next, tip}`.
async fn next_events(client: &reqwest::Client, ep: &AdbEndpoint, sub: &str, from: Option<u64>) -> Result<Value, String> {
    let mut args = json!({ "subscription": sub, "max": 50, "wait_seconds": WAIT_SECONDS });
    if let Some(f) = from {
        args["from"] = json!(f);
    }
    mcp_tool(client, ep, "next_events", args).await
}

/// Publish `fields` to `topic` on the ADB resource `resource` (MCP `publish`).
pub async fn publish(storage: &dyn StorageBackend, resource: &str, topic: &str, fields: Value) -> Result<Value, String> {
    let ep = resolve_adb(storage, resource).await?;
    mcp_tool(&reqwest::Client::new(), &ep, "publish", json!({ "topic": topic, "fields": fields })).await
}

/// A finished run as the reply a deployed canvas publishes to `_reply_topic`
/// (ADB MVP W2b): the caller's `request_id`, the run's status, its output (as
/// `output_json`) and error.
pub fn reply_fields(input: &Value, instance_id: &str, result: Result<&flowr_types::ExecutionState, &str>) -> Value {
    let mut r = json!({ "instance_id": instance_id });
    if let Some(id) = input.get("request_id") {
        r["request_id"] = id.clone();
    }
    if let Some(c) = std::env::var("A3T_CANVAS").ok().filter(|c| !c.is_empty()) {
        r["canvas"] = json!(c);
    }
    match result {
        Ok(state) => {
            r["status"] = serde_json::to_value(&state.status).unwrap_or(Value::Null);
            // As JSON text: ADB topic messages hold scalars (AQL literals).
            r["output_json"] = json!(state.output.as_ref().map(|o| o.to_string()).unwrap_or_else(|| "null".into()));
            if let Some(e) = &state.error {
                r["error"] = json!(e);
            }
        }
        Err(e) => {
            r["status"] = json!("failed");
            r["error"] = json!(e);
        }
    }
    r
}

/// One trigger's reader: subscribe if needed, then deliver and ack, forever.
async fn read_topic(storage: Arc<dyn StorageBackend>, client: reqwest::Client, trigger_id: String) {
    let agents = crate::TriggerAgentAdapter;
    let mut from: Option<u64> = None;
    loop {
        let Some(t) = flowr_ce_agents::trigger_manager().get(&trigger_id).await else { return };
        let ns = topic_namespace(&t);
        let TriggerConfig::AdbTopic { resource, topic, filter, subscription, .. } = t.config else { return };
        let ep = match resolve_adb(storage.as_ref(), &resource).await {
            Ok(e) => e,
            Err(e) => {
                warn!(trigger = %trigger_id, error = %e, "adb_topic: resource unavailable; retrying");
                tokio::time::sleep(RETRY * 5).await;
                continue;
            }
        };
        let sub = match subscription {
            Some(s) => s,
            None => match adb_query(&ep, &subscribe_aql(&topic, &filter, &ns), None).await {
                Ok(r) => {
                    let Some(id) = r.pointer("/data/subscription").and_then(|v| v.as_str()).map(String::from) else {
                        warn!(trigger = %trigger_id, result = %r, "adb_topic: SUBSCRIBE returned no id");
                        tokio::time::sleep(RETRY).await;
                        continue;
                    };
                    flowr_ce_agents::trigger_manager().set_topic_subscription(&trigger_id, Some(id.clone())).await;
                    crate::persist_triggers().await;
                    info!(trigger = %trigger_id, topic = %topic, subscription = %id, "adb_topic: subscribed");
                    from = None;
                    id
                }
                Err(e) => {
                    warn!(trigger = %trigger_id, error = %e, "adb_topic: subscribe failed; retrying");
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            },
        };
        let batch = match next_events(&client, &ep, &sub, from).await {
            Ok(b) => b,
            Err(e) => {
                // A lost subscription (ADB reset) or an expired cursor: subscribe again
                // from now; anything else: retry.
                if e.contains("unknown subscription") || e.contains("cursor_expired") {
                    warn!(trigger = %trigger_id, error = %e, "adb_topic: subscription lost; subscribing again from now");
                    flowr_ce_agents::trigger_manager().set_topic_subscription(&trigger_id, None).await;
                    crate::persist_triggers().await;
                } else {
                    warn!(trigger = %trigger_id, error = %e, "adb_topic: read failed; retrying");
                    tokio::time::sleep(RETRY).await;
                }
                continue;
            }
        };
        // A `reset` (ADB W9: away longer than ADB's log keeps) carries the messages
        // missed, each with its own offset; then the deliveries.
        let mut items: Vec<(u64, Value)> = Vec::new();
        for change in batch.pointer("/reset/changes").and_then(|c| c.as_array()).into_iter().flatten() {
            items.push((change.get("offset").and_then(|o| o.as_u64()).unwrap_or(0), change.clone()));
        }
        for d in batch.get("deliveries").and_then(|d| d.as_array()).into_iter().flatten() {
            let offset = d.get("offset").and_then(|o| o.as_u64()).unwrap_or(0);
            items.extend(d.get("changes").and_then(|c| c.as_array()).into_iter().flatten().map(|c| (offset, c.clone())));
        }
        // Ack through the reset even when it held nothing to run, so a restart
        // doesn't catch up from the table again.
        let mut last = batch.pointer("/reset/offset").and_then(|o| o.as_u64());
        if let Some(r) = last {
            warn!(trigger = %trigger_id, offset = r, "adb_topic: caught up from ADB's table (reset)");
        }
        for (offset, change) in items {
            last = Some(last.map_or(offset, |l| l.max(offset)));
            if change.get("op").and_then(|o| o.as_str()) != Some("publish") {
                continue;
            }
            let mut message = change.get("value").cloned().unwrap_or(Value::Null);
            // A request that wants its result back: the run publishes it to
            // `_reply_topic` on this same ADB.
            if let Some(m) = message.as_object_mut().filter(|m| m.contains_key("_reply_topic")) {
                m.insert("_adb_resource".into(), json!(resource));
                // A project's reply stays in its project: the topic as ADB stores
                // it there (`<project>/<topic>`), whatever the message asked for.
                if let (Some(n), Some(r)) = (&ns, m.get("_reply_topic").and_then(|v| v.as_str()).map(String::from)) {
                    m.insert("_reply_topic".into(), json!(format!("{n}/{r}")));
                }
            }
            // Trigger runs have no caller: targets run as the runtime service.
            let flows = crate::TriggerWorkflowAdapter { principal: None, blocked: Default::default() };
            let result = flowr_ce_agents::trigger_manager()
                .deliver_topic_message(&trigger_id, offset, message, &agents, &flows)
                .await;
            if result.is_none() {
                return; // paused or deleted meanwhile; the supervisor restarts us if needed
            }
        }
        if let Some(offset) = last {
            // ACK is the API's in AQL v0.13: ADB's MCP `ack` tool (the subscription's
            // namespace checked as an ACK … NAMESPACE was).
            if let Err(e) = mcp_tool(&client, &ep, "ack", json!({ "subscription": sub, "offset": offset, "namespace": ns })).await {
                // A subscription made before topics were per project (org-wide)
                // isn't this namespace's: subscribe again, in the namespace.
                if ns.is_some() && e.to_lowercase().contains("not found") {
                    warn!(trigger = %trigger_id, error = %e, "adb_topic: the subscription is not in the project's namespace; subscribing again");
                    flowr_ce_agents::trigger_manager().set_topic_subscription(&trigger_id, None).await;
                    crate::persist_triggers().await;
                    from = None;
                    continue;
                }
                warn!(trigger = %trigger_id, error = %e, "adb_topic: ack failed; those messages may be delivered again");
            }
        }
        from = batch.get("next").and_then(|n| n.as_u64()).or(from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscribe_statement_quotes_and_filters() {
        assert_eq!(subscribe_aql("orders", &None, &None), r#"SUBSCRIBE TOPIC "orders""#);
        assert_eq!(subscribe_aql("orders", &None, &Some("acme-crm".into())), r#"SUBSCRIBE TOPIC "orders" NAMESPACE "acme-crm""#);
        let f = Some(json!({ "status": "paid", "n": 2 }));
        let q = subscribe_aql(r#"a"b"#, &f, &Some("p".into()));
        assert!(q.ends_with(r#" NAMESPACE "p""#), "NAMESPACE goes last: {q}");
        assert!(q.starts_with(r#"SUBSCRIBE TOPIC "a\"b" WHERE "#), "{q}");
        assert!(q.contains(r#"status = "paid""#) && q.contains("n = 2"), "{q}");
    }

    fn trigger(ns: &str) -> Trigger {
        Trigger {
            environment: None, id: "t1".into(), name: "t".into(), namespace: ns.into(),
            config: TriggerConfig::AdbTopic { resource: "a3t/db_a3t_adb".into(), topic: "orders".into(), filter: None, message_template: None, subscription: None },
            targets: vec![], enabled: true, status: Default::default(), description: None, display_name: None,
        }
    }

    #[test]
    fn a_projects_trigger_reads_its_projects_topics_only() {
        assert_eq!(topic_namespace(&trigger("acme-crm")), Some("acme-crm".into()));
        assert_eq!(topic_namespace(&trigger("")), Some("default".into()));
        assert_eq!(topic_namespace(&trigger("system")), None, "platform triggers stay org-wide");
        // A trigger named like a runtime's canvas trigger, on a FlowR that is no runtime, is still a project's.
        let mut t = trigger("acme-crm");
        t.id = "runtime-acme-crm-shop".into();
        assert_eq!(topic_namespace(&t), Some("acme-crm".into()));
        assert_eq!(in_namespace(&None), "");
    }
}
