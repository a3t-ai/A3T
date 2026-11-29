"""Claude Code → OpenAI-compatible model for A3T.

FlowR's agent runtime (`call: a3t:agent`) runs the tool loop itself: it lists the
agent's MCP tools as the logged-in user, sends them as OpenAI `tools`, expects
`tool_calls` back, calls each tool as that user (with the agent's policies), and
sends the results in the next request. This wrapper is only the model in that loop:

  - The request's `tools` are shown to Claude as an in-process MCP server ("a3t").
    When Claude calls one, the call is NOT run here: it is returned to FlowR as an
    OpenAI `tool_call` (finish_reason "tool_calls"). FlowR runs it as the user.
    So no user token ever reaches this process, and A3T's policies always apply.
  - Claude Code's own tools are off (no shell, files, web, sub-agents), and only
    the servers given here exist (--strict-mcp-config): no claude.ai connectors,
    no .mcp.json, no settings files.
  - A3T_SCOPE (default on) adds a fixed instruction after the agent's own: stay
    within that agent's purpose, with the tools it is given. The scope is the
    agent's, not the platform's: an agent built on A3T (a support agent, say) is
    not the A3T assistant, and answering as one was a reported bug (UAT J1).
  - Usage: tokens in (with prompt-cache reads and writes) and out, and the cost
    Claude Code reports (total_cost_usd: the API list price of the call, also on
    a subscription), in `usage` — in the last stream frame too (UAT B3).
  - Streaming: text is sent as Claude writes it (partial messages), not after the
    whole answer is done (UAT J5).

Auth: Claude Code reads CLAUDE_CODE_OAUTH_TOKEN (or ANTHROPIC_API_KEY) from the environment.
"""

import asyncio
import json
import os
import time
import uuid

from fastapi import FastAPI, HTTPException
from fastapi.responses import StreamingResponse

from claude_agent_sdk import (
    AssistantMessage,
    StreamEvent,
    ClaudeAgentOptions,
    ClaudeSDKClient,
    PermissionResultDeny,
    ResultMessage,
    SdkMcpTool,
    TextBlock,
    ToolUseBlock,
    create_sdk_mcp_server,
)

app = FastAPI(title="Claude Code as an A3T model", version="0.2.0")

CWD = os.environ.get("CLAUDE_CWD", "/workspace")
DEFAULT_MODEL = os.environ.get("CLAUDE_MODEL", "sonnet")
SCOPE_ON = os.environ.get("A3T_SCOPE", "on").lower() not in ("0", "off", "false", "no")
SERVER = "a3t"                      # Claude sees the tools as mcp__a3t__<name>
PREFIX = f"mcp__{SERVER}__"
MAX_RESULT_CHARS = int(os.environ.get("A3T_TOOL_RESULT_CHARS", "20000"))

SCOPE = os.environ.get("A3T_SCOPE_PROMPT") or (
    "You run on A3T as the agent described above.\n"
    "- Stay within that agent's purpose and instructions. For anything outside them, say in one "
    "sentence that you can't help with that here.\n"
    "- Use only the tools you are given, and only when the request needs one. Never call a tool "
    "you were not given. Never claim a tool is missing or unauthorised unless a tool result says so; "
    "never mention connectors, local files, shells or Claude Code."
)


# ── OpenAI → a prompt Claude can continue ────────────────────────────────────

def _flatten(content) -> str:
    """OpenAI content: a string or a list of parts."""
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(p.get("text", "") for p in content if isinstance(p, dict) and p.get("type") in (None, "text"))
    return "" if content is None else str(content)


def _call_parts(tc: dict) -> tuple[str, str, object]:
    """A tool call in OpenAI form ({id, function: {name, arguments}}) or FlowR's ({id, name, input})."""
    fn = tc.get("function") or {}
    name = fn.get("name") or tc.get("name") or "tool"
    args = fn.get("arguments", tc.get("input", {}))
    if isinstance(args, str):
        try:
            args = json.loads(args) if args.strip() else {}
        except ValueError:
            pass
    return tc.get("id") or "", name, args


def render(messages: list[dict]) -> tuple[str | None, str]:
    """System text, and the conversation as one transcript with tool calls and results.

    Every request starts a fresh Claude session, so earlier tool calls and their
    results are carried as text; Claude continues from the end of it.
    """
    system_parts, lines, names = [], [], {}
    for m in messages:
        role = m.get("role")
        text = _flatten(m.get("content")).strip()
        if role == "system":
            if text:
                system_parts.append(text)
        elif role == "user":
            if text:
                lines.append(f"User: {text}")
        elif role == "assistant":
            if text:
                lines.append(f"Assistant: {text}")
            for tc in m.get("tool_calls") or []:
                cid, name, args = _call_parts(tc)
                names[cid] = name
                lines.append(f"Assistant called tool {name} with {json.dumps(args, ensure_ascii=False)}")
        elif role == "tool":
            name = names.get(m.get("tool_call_id") or "", m.get("name") or "the tool")
            if len(text) > MAX_RESULT_CHARS:
                text = text[:MAX_RESULT_CHARS] + f"… [{len(text) - MAX_RESULT_CHARS} more characters cut]"
            lines.append(f"Result of {name}: {text or '(empty)'}")
    system = "\n\n".join(system_parts).strip() or None
    return system, "\n\n".join(lines).strip()


def system_prompt(agent_system: str | None) -> str | None:
    """The agent's own instructions, then the A3T scope (which it cannot switch off)."""
    parts = [p for p in (agent_system, SCOPE if SCOPE_ON else None) if p]
    return "\n\n".join(parts) or None


def tool_specs(tools: list[dict] | None) -> list[dict]:
    """OpenAI tools → [{name, description, schema}] (a schema always has properties)."""
    out = []
    for t in tools or []:
        fn = t.get("function") if t.get("type") == "function" else t
        if not isinstance(fn, dict) or not fn.get("name"):
            continue
        schema = fn.get("parameters") or fn.get("input_schema") or {}
        schema = {**schema, "type": "object", "properties": schema.get("properties") or {}}
        out.append({"name": fn["name"], "description": fn.get("description") or "", "schema": schema})
    return out


def tool_calls_out(calls: list[dict]) -> list[dict]:
    """Claude's tool uses → OpenAI tool_calls."""
    return [{
        "id": c["id"] or "call_" + uuid.uuid4().hex[:20],
        "type": "function",
        "function": {"name": c["name"], "arguments": json.dumps(c["input"], ensure_ascii=False)},
    } for c in calls]


def claude_model(requested: str | None) -> str | None:
    """Pass a model only when it is a Claude model or alias; A3T may send another name."""
    if requested:
        r = requested.lower()
        if r.startswith("claude") or r in ("sonnet", "opus", "haiku"):
            return requested
    return DEFAULT_MODEL or None


# ── One model turn ───────────────────────────────────────────────────────────

async def _never_runs(_args):  # the call goes back to FlowR instead (see _deny)
    return {"content": [{"type": "text", "text": "This tool runs in A3T, not here."}], "is_error": True}


def usage_of(result) -> dict:
    """OpenAI usage from Claude Code's result: prompt tokens count the cache too."""
    u = getattr(result, "usage", None) if result else None
    u = u if isinstance(u, dict) else {}
    n = lambda k: int(u.get(k, 0) or 0)  # noqa: E731
    prompt = n("input_tokens") + n("cache_creation_input_tokens") + n("cache_read_input_tokens")
    out = {"prompt_tokens": prompt, "completion_tokens": n("output_tokens"), "total_tokens": prompt + n("output_tokens")}
    if n("cache_read_input_tokens"):
        out["prompt_tokens_details"] = {"cached_tokens": n("cache_read_input_tokens")}
    cost = getattr(result, "total_cost_usd", None) if result else None
    if isinstance(cost, (int, float)):
        out["cost_usd"] = round(float(cost), 6)
    return out


def _text_delta(event) -> str:
    """The text of a partial-message stream event, if it is a text delta."""
    ev = getattr(event, "event", None) or {}
    if ev.get("type") == "content_block_delta":
        d = ev.get("delta") or {}
        if d.get("type") == "text_delta":
            return d.get("text") or ""
    return ""


async def turn(system: str | None, prompt: str, model: str | None, tools: list[dict], on_text=None):
    """Claude's next step: (text, tool calls, usage). Tool calls are captured, never run.

    on_text, when given, gets the answer's text as Claude writes it.
    """
    calls: list[dict] = []

    async def _deny(name, _input, _ctx):
        # Every tool request ends the turn here; FlowR runs the call as the user.
        return PermissionResultDeny(message="Handed to A3T.", interrupt=True)

    servers = {}
    if tools:
        servers[SERVER] = create_sdk_mcp_server(
            name=SERVER, version="1.0.0",
            tools=[SdkMcpTool(name=t["name"], description=t["description"], input_schema=t["schema"], handler=_never_runs) for t in tools],
        )
    options = ClaudeAgentOptions(
        cwd=CWD,
        tools=[],                       # none of Claude Code's own tools
        mcp_servers=servers,
        strict_mcp_config=True,         # only these servers: no claude.ai connectors, no .mcp.json
        setting_sources=[],             # no settings or CLAUDE.md from disk
        permission_mode="default",
        can_use_tool=_deny,
        system_prompt=system_prompt(system),
        model=claude_model(model),
        include_partial_messages=on_text is not None,
    )

    text, result, error = "", None, None
    streamed = False                    # this message's text went out as deltas
    async with ClaudeSDKClient(options=options) as client:
        await client.query(prompt)
        async for message in client.receive_response():
            if isinstance(message, StreamEvent):
                t = _text_delta(message)
                if t and on_text:
                    streamed = True
                    await on_text(t)
            elif isinstance(message, AssistantMessage):
                error = error or getattr(message, "error", None)
                for block in message.content:
                    if isinstance(block, TextBlock):
                        text += block.text
                        if on_text and not streamed and block.text:
                            await on_text(block.text)
                    elif isinstance(block, ToolUseBlock):
                        name = block.name[len(PREFIX):] if block.name.startswith(PREFIX) else block.name
                        calls.append({"id": block.id, "name": name, "input": block.input or {}})
                streamed = False
            elif isinstance(message, ResultMessage):
                result = message

    usage = usage_of(result)
    if calls:
        # Handing the call to A3T interrupts Claude, which may mark the turn an error: it is not one.
        return text.strip(), calls, usage
    if error or (result is not None and getattr(result, "is_error", False)):
        # Claude failed (not logged in, rate limited…): an error, never an answer.
        raise RuntimeError(f"{error or 'error'}: {(getattr(result, 'result', None) or text or '').strip()}")
    final = (getattr(result, "result", None) or text or "").strip()
    return final, [], usage


# ── HTTP ─────────────────────────────────────────────────────────────────────

@app.get("/health")
def health():
    return {"ok": True, "scope": "agent" if SCOPE_ON else "open", "local_tools": False}


@app.get("/v1/models")
def models():
    return {"object": "list", "data": [{"id": DEFAULT_MODEL, "object": "model", "owned_by": "anthropic"}]}


def completion(cid: str, created: int, model: str, text: str, calls: list[dict], usage: dict) -> dict:
    msg = {"role": "assistant", "content": text or None}
    if calls:
        msg["tool_calls"] = tool_calls_out(calls)
    return {
        "id": cid, "object": "chat.completion", "created": created, "model": model,
        "choices": [{"index": 0, "message": msg, "finish_reason": "tool_calls" if calls else "stop"}],
        "usage": usage,
    }


@app.post("/v1/chat/completions")
async def chat_completions(body: dict):
    messages = body.get("messages") or []
    model = body.get("model") or DEFAULT_MODEL
    system, prompt = render(messages)
    if not prompt:
        raise HTTPException(status_code=400, detail="no user, assistant or tool message to send")
    tools = tool_specs(body.get("tools"))

    cid, created = "chatcmpl-" + uuid.uuid4().hex[:24], int(time.time())
    if not body.get("stream"):
        try:
            text, calls, usage = await turn(system, prompt, model, tools)
        except Exception as exc:  # noqa: BLE001 — the caller sees what failed
            raise HTTPException(status_code=502, detail=f"claude error: {exc}") from exc
        return completion(cid, created, model, text, calls, usage)

    # Streamed: text frames as Claude writes, then the tool calls (if any), the
    # finish reason and the usage. A failure before anything was sent is a 502;
    # after that, an error frame ends the stream.
    def frame(choices, **extra) -> str:
        return "data: " + json.dumps({"id": cid, "object": "chat.completion.chunk", "created": created, "model": model,
                                      "choices": choices, **extra}) + "\n\n"

    queue: asyncio.Queue = asyncio.Queue()

    async def on_text(t: str):
        await queue.put(("text", t))

    async def run():
        try:
            await queue.put(("done", await turn(system, prompt, model, tools, on_text)))
        except Exception as exc:  # noqa: BLE001
            await queue.put(("error", exc))

    task = asyncio.create_task(run())
    first = await queue.get()
    if first[0] == "error":
        await task
        raise HTTPException(status_code=502, detail=f"claude error: {first[1]}")

    async def gen():
        item, role_sent = first, False
        try:
            while True:
                kind, val = item
                if kind == "text":
                    delta = {"content": val}
                    if not role_sent:
                        delta["role"], role_sent = "assistant", True
                    yield frame([{"index": 0, "delta": delta, "finish_reason": None}])
                elif kind == "error":
                    yield frame([], error={"message": f"claude error: {val}"})
                    break
                else:
                    text, calls, usage = val
                    delta = {} if role_sent else {"role": "assistant", "content": text or ""}
                    if calls:
                        delta["tool_calls"] = [{"index": i, **c} for i, c in enumerate(tool_calls_out(calls))]
                    if delta:
                        yield frame([{"index": 0, "delta": delta, "finish_reason": None}])
                    yield frame([{"index": 0, "delta": {}, "finish_reason": "tool_calls" if calls else "stop"}])
                    yield frame([], usage=usage)
                    break
                item = await queue.get()
            yield "data: [DONE]\n\n"
        finally:
            if not task.done():
                task.cancel()

    return StreamingResponse(gen(), media_type="text/event-stream")
