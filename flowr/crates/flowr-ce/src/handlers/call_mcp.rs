//! call:mcp handler — calls MCP server tools
//!
//! In CNCF syntax: `call: mcp` with `with:` containing tool, arguments, server.
//! The MCP server URL can come from a named resource via `_resource`.

use async_trait::async_trait;
use serde_json::{json, Value};
use tracing::info;

use swf_parser::{NamedTask, Task};
use swf_runtime::context::ExecutionContext;
use swf_runtime::error::{RuntimeError, Result};
use swf_runtime::traits::{TaskHandler, TaskResult};

pub struct McpHandler {
    client: reqwest::Client,
}

impl McpHandler {
    pub fn new() -> Self {
        Self { client: swf_runtime::handlers::call_http::shared_client() }
    }
}

#[async_trait]
impl TaskHandler for McpHandler {
    fn task_type(&self) -> &str {
        "call:mcp"
    }

    /// Gate on the *MCP tool* this step invokes (`with.tool`), not the bare
    /// `call:mcp` task type — so a policy can allow `search_docs` but forbid
    /// `delete_flow`, and the destructive-tool guardrail sees the real tool name.
    /// `task_type: "call:mcp"` is kept as an attribute for mechanism-level rules
    /// (e.g. forbidding raw `call:mcp` outside sanctioned flows).
    fn policy_resource(&self, task: &NamedTask) -> flowr_policy::Resource {
        let tool = match &task.task {
            Task::Call(c) => c
                .with
                .as_ref()
                .and_then(|w| w.get("tool"))
                .and_then(|v| v.as_str())
                .unwrap_or("call:mcp")
                .to_string(),
            _ => "call:mcp".to_string(),
        };
        flowr_policy::Resource::tool(tool).with_attr("task_type", "call:mcp")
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

        let method = with.get("method").and_then(|v| v.as_str()).unwrap_or("tools/call");
        let tool_name = with.get("tool").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let arguments = with.get("arguments").cloned().unwrap_or(json!({}));

        if method == "tools/call" && tool_name.is_empty() {
            return Err(RuntimeError::task_failed(&task.name, "call:mcp requires 'tool' in with"));
        }

        // Resolve MCP server URL: from with.server, or from _resource config, or default
        let server_url = if let Some(server) = with.get("server").and_then(|v| v.as_str()) {
            server.to_string()
        } else if let Some(resource_name) = with.get("_resource").and_then(|v| v.as_str()) {
            // A named server that is gone is an error that names it — never a
            // silent fall back to this FlowR's own tools.
            match resolve_mcp_url_from_resource(ctx, resource_name).await {
                Some(Some(url)) => url,
                Some(None) => return Err(RuntimeError::ResourceNotFound(format!(
                    "the tool server resource '{resource_name}' has no url (set url, endpoint or server in its settings)"))),
                None => return Err(RuntimeError::ResourceNotFound(format!(
                    "the tool server resource '{resource_name}' does not exist (it was deleted or renamed); pick another in the agent's or flow's settings"))),
            }
        } else {
            format!("http://localhost:{}/message", 3099)
        };

        // Ensure URL ends with /message for JSON-RPC (A3T's own servers); a
        // Streamable HTTP server keeps its one endpoint.
        let server_url = if flowr_mcp_core::streamable::is_streamable(&server_url) { server_url } else { flowr_mcp_core::mcp_message_url(&server_url) };

        info!(task = %task.name, method = %method, tool = %tool_name, server = %server_url, "calling MCP");

        // FlowR's own MCP surface: its tool list is this process's catalogue. Over
        // HTTP the call carried no token and got 401, which read as "no tools".
        if method == "tools/list" && flowr_mcp_core::is_self_mcp_url(&server_url) {
            let tools: Vec<Value> = flowr_mcp_core::get_tools().into_iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.input_schema }))
                .collect();
            return Ok(TaskResult::new(json!(tools)));
        }

        let mcp_request = if method == "tools/list" {
            json!({
                "jsonrpc": "2.0",
                "method": "tools/list",
                "id": 1,
                "params": {}
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "id": 1,
                "params": {
                    "name": tool_name,
                    "arguments": arguments,
                }
            })
        };

        // RT-1: a remote tool server is a call out of A3T. FlowR's own tools
        // and a tool server registered on the platform (a3t/…, system/…) are not.
        let platform_server = with.get("_resource").and_then(|v| v.as_str())
            .and_then(|r| r.split_once('/')).is_some_and(|(ns, _)| flowr_policy::egress::PLATFORM.contains(&ns));
        if !flowr_mcp_core::is_self_mcp_url(&server_url) && !platform_server {
            let agent = crate::egress_rules::agent_of(ctx);
            if let Err(why) = crate::egress_rules::guard(&ctx.principal, &ctx.namespace, agent.as_deref(), "call:mcp", &server_url).await {
                return Err(RuntimeError::task_failed(&task.name, why));
            }
        }

        // ID-4: a flow step acting as an agent names it, and its person, signed.
        let token = if flowr_mcp_core::is_self_mcp_url(&server_url) { None } else {
            crate::agent_token::of_principal(&ctx.principal)
                .and_then(|(agent, person)| crate::agent_token::mint(&agent, person.as_deref(), Some(&ctx.namespace), &server_url).ok())
        };
        let (status, resp_body): (reqwest::StatusCode, Value) = if flowr_mcp_core::streamable::is_streamable(&server_url) {
            let params = mcp_request.get("params").cloned().unwrap_or(json!({}));
            let body = flowr_mcp_core::streamable::request(&self.client, &server_url, method, params,
                &|r| match &token { Some(t) => r.header(crate::agent_token::HEADER, t), None => r }).await
                .map_err(RuntimeError::Communication)?;
            (reqwest::StatusCode::OK, body)
        } else {
            let mut req = flowr_mcp_core::with_adb_auth(self.client.post(&server_url), &server_url)
                .header("Content-Type", "application/json");
            if let Some(t) = &token { req = req.header(crate::agent_token::HEADER, t); }
            let resp = req
                .json(&mcp_request)
                .send()
                .await
                .map_err(|e| RuntimeError::Communication(format!("MCP call failed: {}", e)))?;
            // A refusal or a JSON-RPC error is an error, not an empty answer.
            let status = resp.status();
            let body = resp.json().await
                .map_err(|e| RuntimeError::Communication(format!("MCP server {server_url} answered {status} with no JSON: {e}")))?;
            (status, body)
        };
        if !status.is_success() {
            let why = resp_body.get("error").map(|e| e.as_str().map(String::from).unwrap_or_else(|| e.to_string())).unwrap_or_default();
            return Err(RuntimeError::Communication(format!("MCP server {server_url} answered {status}{}", if why.is_empty() { String::new() } else { format!(": {why}") })));
        }
        if let Some(e) = resp_body.get("error") {
            let msg = e.get("message").and_then(|m| m.as_str()).map(String::from).unwrap_or_else(|| e.to_string());
            return Err(RuntimeError::Communication(format!("MCP server {server_url}: {msg}")));
        }

        // Extract result from MCP response
        let result = if method == "tools/list" {
            // tools/list returns {tools: [{name, description, inputSchema}]}
            // Convert to our format: [{name, description, input_schema}]
            resp_body.get("result")
                .and_then(|r| r.get("tools"))
                .and_then(|t| t.as_array())
                .map(|tools| {
                    let converted: Vec<Value> = tools.iter().map(|t| {
                        json!({
                            "name": t.get("name"),
                            "description": t.get("description"),
                            "input_schema": t.get("inputSchema").or_else(|| t.get("input_schema"))
                        })
                    }).collect();
                    json!(converted)
                })
                .unwrap_or(json!([]))
        } else {
            resp_body.get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("text"))
                .cloned()
                .unwrap_or(resp_body.clone())
        };

        Ok(TaskResult::new(result))
    }
}

/// Resolve MCP server URL from a named resource in storage
/// The URL of an MCP resource: `None` when there is no such resource, `Some(None)`
/// when it has no URL. (No storage to look in: treated as found, without a URL.)
async fn resolve_mcp_url_from_resource(ctx: &ExecutionContext, resource_name: &str) -> Option<Option<String>> {
    let Some(storage) = ctx.storage.as_ref().and_then(|s| s.downcast_ref::<std::sync::Arc<dyn flowr_storage::StorageBackend>>()) else {
        return Some(None);
    };

    let (ns, name) = if resource_name.contains('/') {
        let parts: Vec<&str> = resource_name.splitn(2, '/').collect();
        (parts[0], parts[1])
    } else {
        ("default", resource_name)
    };

    let resource = storage.resources().get(ns, name).await.ok()?.in_environment();
    // Try url field, then endpoint, then server
    let url = resource.config.get("url").and_then(|v| v.as_str())
        .or_else(|| resource.config.get("endpoint").and_then(|v| v.as_str()))
        .or_else(|| resource.config.get("server").and_then(|v| v.as_str()))
        .map(|s| s.to_string());
    // A Streamable HTTP server (a public MCP server) is called at its URL as given.
    if let Some(u) = &url {
        if flowr_mcp_core::streamable::wants(&resource.config) { flowr_mcp_core::streamable::mark(u); }
    }
    Some(url)
}
