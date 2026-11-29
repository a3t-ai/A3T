# Names in A3T: IDs and display names

Every item has two names:

- **ID**: what code, APIs, the CLI and other items use. It never changes on its
  own, says what the item is and which project owns it, and is unique.
- **Display name**: what people read. Free text, may change any time, and is shown
  first in the console with the ID in small type under it. An item without one
  shows a readable form of its ID (`tmpl_a3t_agent` → "A3t agent").

## IDs: `<kind>_<namespace>_<function>`

`<namespace>` is the project's namespace with `-` written as `_`
(`ann-demo` → `ann_demo`); `<function>` is lowercase letters, digits and `_`.

| Kind | Prefix | Example ID | Display name kept in |
|---|---|---|---|
| Flow | `flow_` | `flow_a3t_agent_control` | `document.title` in the YAML |
| Template | `tmpl_` | `tmpl_a3t_agent` | `document.title` in the YAML |
| Agent | `agent_` | `agent_ann_demo_helpdesk` | `display_name` (waits on ADB-R1) |
| Tool | `tool_` | `tool_a3t_profile_rename` | its description |
| Trigger | `trg_` | `trg_ann_demo_ticket` | `display_name` |
| LLM | `llm_` | `llm_a3t_claude_cli_max` | `display_name` |
| Database (LanceDB, ADB) | `db_` | `db_a3t_platform` | `display_name` |
| MCP server | `mcp_` | `mcp_a3t_agent_flows` | `display_name` |
| Secret | `sec_` | `sec_a3t_openrouter` | `display_name` |
| Canvas | `cnv_` | `cnv_a3t_prod_ha` | `display_name` |
| Runtime pool | `rt_` | `rt_a3t_default` | `display_name` |
| Policy (Cedar) | `pol_` | `pol_qa_operator_support_no_flow_deletes` | `display_name` |
| Project | — the namespace itself, `<owner>-<name>` | `ann-demo` | `display_name` |
| Org | `org-<handle>` | `org-acme` | `display_name` |

- An agent's, trigger's and resource's ID **is** its name: no second, random id
  (`agt-1a2b3c4d`, trigger UUIDs) next to it.
- Kubernetes objects made from an ID (a runtime's or canvas's sandbox) use the ID
  with `_` written as `-`: Kubernetes names allow no `_`.
- Generated records (runs, sessions, keys, events) keep generated ids; they are not
  items people name.

## Changing an ID

`registry rename` moves an item to its new ID and rewrites every reference to it
in flows, resources and triggers, server side (a secret's value never leaves the
server). Agent records are rewritten by the flow that calls it. No aliases are
kept (no backward compatibility): callers move in the same step.

## vc-dev renames (28 Nov 2026)

| Old | New |
|---|---|
| `a3t/a3t-platform-db` | `a3t/db_a3t_platform` |
| `a3t/a3t-runtime-db` | `a3t/db_a3t_runtime` |
| `a3t/a3t-kg-db` | `a3t/db_a3t_kg` |
| `a3t/flowr-system-db` | `a3t/db_a3t_flowr_system` |
| `a3t/adb` | `a3t/db_a3t_adb` |
| `a3t/claude-cli-max` | `a3t/llm_a3t_claude_cli_max` |
| `a3t/Austra` | `a3t/llm_a3t_austra` |
| `a3t/Deepseek` | `a3t/llm_a3t_deepseek` |
| `a3t/GLM 5.3` | `a3t/llm_a3t_glm_5_3` |
| `a3t/glm-llm` | `a3t/llm_a3t_glm` |
| `a3t/qwen3-235b-openrouter` | `a3t/llm_a3t_qwen3_235b` |
| `a3t/openrouter-key` | `a3t/sec_a3t_openrouter` |
| `a3t/agent-flows` | `a3t/mcp_a3t_agent_flows` |
| `a3t/agent-memory-mcp` | `a3t/mcp_a3t_agent_memory` |
| `a3t/sn-mcp-server-default` | `a3t/mcp_a3t_sn_default` |
| `a3t/rt-default` | `a3t/rt_a3t_default` |
| `a3t/<canvas>` (e.g. `prod-ha`) | `a3t/cnv_a3t_<canvas>` (e.g. `cnv_a3t_prod_ha`) |
| `a3t-test/qwen` | `a3t-test/llm_a3t_test_qwen` |
| `a3t-test/open-router-a3t-test` | `a3t-test/sec_a3t_test_openrouter` |
| `qa-operator-support/no-flow-deletes`, `sriram-uxaudit/ux-audit-agent-canvas`, `sriram-uxaudit/ux-triage-canvas` | not moved: personal projects only their owners may change |
| agents `agt-…` | `agent_<namespace>_<function>` |
| triggers (UUID id) | id = `trg_<namespace>_<function>` |
