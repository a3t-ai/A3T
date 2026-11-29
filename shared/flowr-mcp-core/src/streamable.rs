//! MCP over Streamable HTTP (the transport public MCP servers speak, MCP
//! 2025-03-26 and later): one endpoint for every request, an `initialize`
//! handshake that may hand back a session (`Mcp-Session-Id`), and answers that
//! come as plain JSON or as a short `text/event-stream`.
//!
//! A3T's own servers (FlowR's `/message`, ADB's `/mcp/sse`) take a single JSON
//! POST and stay on that path. An MCP *resource* says which it is with
//! `transport: streamable-http`; whoever resolves the resource marks its URL
//! ([`mark`]), and the callers ask [`is_streamable`] before they post.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

/// Adds the caller's own headers to a request (the agent's identity token).
pub type Decorate<'a> = dyn Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder + Send + Sync + 'a;

/// The protocol version A3T asks for.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

fn marked() -> &'static Mutex<HashSet<String>> {
    static M: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn sessions() -> &'static Mutex<HashMap<String, Option<String>>> {
    static S: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// Whether a resource's config asks for Streamable HTTP.
pub fn wants(config: &Value) -> bool {
    config.get("transport").and_then(|v| v.as_str()).is_some_and(|t| t.eq_ignore_ascii_case("streamable-http") || t.eq_ignore_ascii_case("http"))
}

/// Remember that `url` speaks Streamable HTTP (called where a resource is resolved).
pub fn mark(url: &str) {
    marked().lock().unwrap().insert(url.to_string());
}

pub fn is_streamable(url: &str) -> bool {
    marked().lock().unwrap().contains(url)
}

/// The JSON-RPC message in a response body: the body itself, or the `data:`
/// line of an event stream that answers request `id` (else the last one).
pub fn parse_body(body: &str, id: Option<&Value>) -> Option<Value> {
    let t = body.trim();
    if t.starts_with('{') || t.starts_with('[') {
        return serde_json::from_str(t).ok();
    }
    let mut last = None;
    let mut data = String::new();
    let flush = |data: &mut String, last: &mut Option<Value>| -> Option<Value> {
        if data.is_empty() { return None; }
        let v: Option<Value> = serde_json::from_str(data.trim()).ok();
        data.clear();
        let v = v?;
        if id.is_some_and(|i| v.get("id") == Some(i)) { return Some(v); }
        if v.get("result").is_some() || v.get("error").is_some() { *last = Some(v); }
        None
    };
    for line in t.lines() {
        if let Some(d) = line.strip_prefix("data:") {
            if !data.is_empty() { data.push('\n'); }
            data.push_str(d.trim_start());
        } else if line.trim().is_empty() {
            if let Some(hit) = flush(&mut data, &mut last) { return Some(hit); }
        }
    }
    if let Some(hit) = flush(&mut data, &mut last) { return Some(hit); }
    last
}

async fn post(client: &reqwest::Client, url: &str, session: Option<&str>, body: &Value, decorate: &Decorate<'_>)
    -> Result<(reqwest::StatusCode, Option<String>, String), String> {
    let mut req = client.post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL_VERSION);
    if let Some(s) = session { req = req.header("Mcp-Session-Id", s); }
    let resp = decorate(req).json(body).send().await.map_err(|e| format!("MCP server {url} unreachable: {e}"))?;
    let status = resp.status();
    let sid = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(String::from);
    let text = resp.text().await.map_err(|e| format!("MCP server {url}: {e}"))?;
    Ok((status, sid, text))
}

/// Open a session with `url`: `initialize`, then `notifications/initialized`.
async fn open(client: &reqwest::Client, url: &str, decorate: &Decorate<'_>) -> Result<Option<String>, String> {
    let init = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
        "clientInfo": { "name": "a3t-flowr", "version": env!("CARGO_PKG_VERSION") } } });
    let (status, sid, text) = post(client, url, None, &init, decorate).await?;
    if !status.is_success() {
        return Err(format!("MCP server {url} refused initialize ({status}): {}", text.chars().take(200).collect::<String>()));
    }
    if let Some(e) = parse_body(&text, Some(&json!(0))).and_then(|v| v.get("error").cloned()) {
        return Err(format!("MCP server {url} refused initialize: {e}"));
    }
    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let _ = post(client, url, sid.as_deref(), &note, decorate).await;
    sessions().lock().unwrap().insert(url.to_string(), sid.clone());
    Ok(sid)
}

/// One JSON-RPC request to a Streamable HTTP server; answers the whole response
/// message (`{result}` or `{error}`). Opens (or reopens, once, when the server has
/// dropped it) the session as needed. `decorate` adds the caller's own headers
/// (the agent's identity token).
pub async fn request(client: &reqwest::Client, url: &str, method: &str, params: Value, decorate: &Decorate<'_>) -> Result<Value, String> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    for attempt in 0..2 {
        // A session from an earlier call (None inside: the server keeps none), else a new one.
        let known = sessions().lock().unwrap().get(url).cloned();
        let session = match known {
            Some(s) if attempt == 0 => s,
            _ => open(client, url, decorate).await?,
        };
        let (status, _, text) = post(client, url, session.as_deref(), &body, decorate).await?;
        // A session the server no longer knows: open a new one, once.
        if status == reqwest::StatusCode::NOT_FOUND && attempt == 0 {
            sessions().lock().unwrap().remove(url);
            continue;
        }
        if !status.is_success() {
            return Err(format!("MCP server {url} answered {status}: {}", text.chars().take(200).collect::<String>()));
        }
        return parse_body(&text, Some(&json!(1))).ok_or_else(|| format!("MCP server {url} answered nothing readable"));
    }
    Err(format!("MCP server {url}: the session could not be reopened"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_json_and_event_stream_answers() {
        assert_eq!(parse_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#, Some(&json!(1))).unwrap()["result"]["tools"], json!([]));
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(parse_body(sse, Some(&json!(1))).unwrap()["result"]["ok"], json!(true));
        assert!(wants(&json!({"transport": "streamable-http"})) && !wants(&json!({"url": "x"})));
    }
}
