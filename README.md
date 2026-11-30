# A3T: build, govern and run AI agents that your apps call

**An agent that works in a notebook is a long way from one you can put in front of
customers. A3T is the platform between the two: every agent gets workflows to run
its steps, rules checked on every call, memory that lasts, and an API your apps
call with a key.**

[![Status: pre-release](https://img.shields.io/badge/status-pre--release-orange)](#status)
[![Image](https://img.shields.io/badge/image-ghcr.io%2Fa3t--ai%2Fa3t-blue)](#quick-start)
[![Licence: ELv2](https://img.shields.io/badge/licence-Elastic%202.0-blue)](LICENSE)
[![Docs](https://img.shields.io/badge/docs-docs.a3t.io-6f42c1)](https://docs.a3t.io)

> [!WARNING]
> **Pre-release (0.5).** The APIs, the flow catalogue and the stored data can still
> change between versions, and there is no migration from one version to the next yet.
> Use it to build and try agents, not to hold data you can't recreate.

## The problem: an agent is more than a model and a prompt

Putting an agent in production means building a platform around it. Every team
builds the same one:

| What an agent needs in production | What teams usually end up with |
|---|---|
| Steps that run in order, retry, wait for a person, run on a schedule or a webhook | Glue code, a cron job and a queue |
| Rules on what it may do, for whom, checked on every step | Instructions in the prompt, and hope |
| A record of what it did, what was refused and why | Chat transcripts, if anyone kept them |
| Memory that lasts across sessions, restarts and redeploys | A prompt that grows every turn, or a vector store bolted on |
| A stable endpoint and keys for the apps that call it | A script behind an ad hoc web server |
| Versions, review and rollback | Edits made live in production |

Each of these is weeks of work, and none of it is the agent.

## The solution: A3T

A3T provides each of these once, for every agent. You build an agent from a
template, A3T runs it, and your app calls it over HTTP. The agent's own work is the
only part you write.

A3T stands on three parts, and an agent needs all three to be safe in production:

| | What it gives an agent | Built on |
|---|---|---|
| **Workflow** | Its steps: the agent loop, tool calls, retries, approvals, schedules, webhooks, events | **FlowR**, an engine for the [CNCF Serverless Workflow](https://serverlessworkflow.io) DSL 1.0 |
| **Governance** | Who may do what, checked at one point on every call; a person's approval when a rule says so; a log of every decision | **Cedar** policies, written as rules in plain words |
| **Memory** | What it learned, per agent and per user, across sessions; facts linked as a graph; branches to try changes | **[ADB](https://github.com/a3t-ai/ADB)**, the agent memory database, queried with [AQL](https://github.com/a3t-ai/AQL) |

Every agent is then a product with two planes:
- **Data plane:** `POST /chat` with the agent's key. That's what your app calls.
- **Control plane:** the agent's tools, versions, keys, branches and controls. Your
  backend or your team uses them to change it, block it or roll it back.

![An agent's overview: the endpoint your app calls, its key, the control plane, and a test box](a3t/wwwdocs/src/assets/screens/agent-overview.png)

## Workflow: every agent is a flow you can read

An agent's steps are a workflow in the CNCF Serverless Workflow DSL: YAML you can
read, review and version like any other code. The built-in agent template
(`tmpl_a3t_agent`) is a flow too. It loads the agent, recalls its memory, calls the
model, runs the tools it asks for, checks each against policy and stores what it
learned. To change how your agents work, you change that flow or extend it at its
hook points. You don't fork a framework.

A flow of your own, here one that answers a late refund, but first waits for the
warehouse when the order is a week late:

```yaml
document:
  dsl: 1.0.3
  namespace: acme-support
  name: flow_acme_support_refund
  version: 1.0.0
do:
  - remember:
      set:
        order: ${ .order }
        days_late: ${ .days_late }
      export:
        as: ${ $context + . }
  - decide:
      switch:
        - late:
            when: ${ .days_late >= 7 }
            then: wait_for_warehouse
        - default:
            then: answer
  - wait_for_warehouse:          # the run lets go while it waits, and wakes on the event
      listen:
        to:
          one:
            with:
              type: acme.warehouse.checked
      timeout:
        after:
          hours: 24
  - answer:
      call: llm
      with:
        _resource: a3t/llm_a3t_default
        system_prompt: You write short, kind replies to Acme customers.
        prompt: ${ "Order " + $context.order + " is " + ($context.days_late | tostring) + " days late. Reply to the customer." }
```

- **Studio** edits a flow as a graph or as code, runs it and shows its versions.
- **Runs** have a timeline, a journal and resume points. A run that waits for an
  event or a person's yes picks up where it stopped.
- **Triggers** start flows and agents on a schedule (cron), a webhook or an event
  (`POST /events/{project}`, which also wakes runs waiting in `listen`).
- **Approvals:** a rule can make a call wait for a person's yes (see Governance).

| Studio: a flow as a graph | A run: where its time went |
|---|---|
| ![Studio with a flow's graph, its steps and the form for one step](a3t/wwwdocs/src/assets/screens/studio-flow.png) | ![A run's timeline: queue, run and each step on one axis](a3t/wwwdocs/src/assets/screens/execution-timeline.png) |

## Governance: one rule, checked on every call

Telling an agent in its prompt what it must not do isn't a control. In A3T every
call an agent or a person makes is checked at **one choke point** before it runs:
- tool calls;
- flow runs;
- model calls;
- memory reads and writes;
- access to a project.

Rules are written in plain words. A3T compiles them to [Cedar](https://www.cedarpolicy.com)
policies, and anything not permitted is denied.

| An organisation's rules | One rule, as you write it |
|---|---|
| ![An organisation's rules, one row each, with where they apply and whether they're on](a3t/wwwdocs/src/assets/screens/security-rules.png) | ![A rule: blocks Operators and Viewers, and agents acting for them, from deleting flows in one project](a3t/wwwdocs/src/assets/screens/security-rule-edit.png) |

- **What a rule does:** a rule **blocks** a call, **asks someone** (the call waits for
  a person's approval), **allows only when** a condition holds, or **only logs**. The
  last one lets you try a rule in shadow mode before it bites.
- **What it can name:** who (roles, groups, named people, agents acting for them),
  doing what (tools, flows, models), where (an org, a project, one agent), when
  (hours, a freeze, soon after a deploy, a rate, tokens spent, IP range, second
  factor, personal data in the call) and exceptions.
- **Check before you switch it on:** test a rule against a person or an agent, and
  replay it against the last 7 days of real decisions to see what would change.
- **Changes are governed too:** with a second approver on, a rule change waits for
  another admin. Every change is versioned.
- **Every decision is kept.** Each allow, deny and approval asked is written to the
  **decision log** in ADB, with who, what, which rule and why. It's kept for as long
  as the organisation says, or on legal hold.
- **Keys and identity:** an agent key reaches only its own agent's data plane.
  On the hosted service, organisations bring their own sign-in (SSO through
  Keycloak) with a role per project, and SuperAdmins and SecurityAdmins need a
  second factor.

![The decision log: every allow, deny and approval asked, the AQL it ran, and what was refused most](a3t/wwwdocs/src/assets/screens/decision-log.png)

## Memory: connect ADB for the best results

An agent without memory starts every conversation from nothing. A3T keeps each
agent's memory in **[ADB](https://github.com/a3t-ai/ADB)**, one database for
everything an agent remembers:

| Memory | What the agent keeps there |
|---|---|
| Working | The conversation it is in |
| Episodic | What happened, turn by turn, recalled in later sessions |
| Semantic | Facts it learned or was given, found by meaning, linked as a knowledge graph |
| Procedural | How to do things: procedures that can answer without calling the model |

- **One namespace per agent.** Its memory is isolated from every other agent's,
  and you can read or edit it in the console.
- **Branches.** Branch an agent's memory to try a change, then merge it or drop it.
  Fork an agent with or without its memory.
- **The decision log lives in ADB too,** so the record of what was allowed is as
  durable as the memory itself.

A3T runs without ADB, but its agents then forget every conversation and the decision
log isn't written. The quick start below starts both.

## Quick start

**1. Start A3T and ADB.** You need Docker with Compose, and a model key from
[OpenRouter](https://openrouter.ai/keys) or [Anthropic](https://console.anthropic.com).

```bash
curl -fsSL -O https://raw.githubusercontent.com/a3t-ai/A3T/main/compose.yaml
OPENROUTER_API_KEY=sk-or-... A3T_ADMIN_PASSWORD=choose-a-password docker compose up -d
```

Use `ANTHROPIC_API_KEY=sk-ant-...` instead of `OPENROUTER_API_KEY` for the Anthropic
API. On first start A3T does four things, in about 10 seconds:
- installs itself: its flows, templates and platform agents;
- makes the default model `a3t/llm_a3t_default` from your key (Claude Sonnet);
- makes its own signing keys;
- connects to ADB.

Without `A3T_ADMIN_PASSWORD`, it makes a password and writes it to the log once:
`docker compose logs a3t | grep "Sign in"`.

**2. Open the console** at **http://localhost:3002** and sign in as
`admin@localhost` (*Other ways to sign in*). Open **Agents › New agent**, pick the
template `tmpl_a3t_agent`, give it a name and instructions, and try it on its
**Overview**. ADB's own console is at http://localhost:3000/ui.

**3. Call it from your app.** The same with curl and the API:

```bash
A3T_URL=http://localhost:3002
A3T_TOKEN=$(curl -s $A3T_URL/auth/login -H 'Content-Type: application/json' \
  -d '{"email": "admin@localhost", "password": "choose-a-password"}' | jq -r .access_token)

# make an agent from the built-in template; it comes with its first key
curl -s $A3T_URL/agents/agent_a3t_agents/tools/tool_a3t_agent_create \
  -H "Authorization: Bearer $A3T_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name": "helpdesk", "project": "default",
       "from": {"kind": "template", "id": "tmpl_a3t_agent"},
       "values": {"system_prompt": "You answer Acme customers in two short sentences."}}' > agent.json
AGENT_ID=$(jq -r .output.agent.id agent.json)      # agent_default_helpdesk
AGENT_KEY=$(jq -r .output.key.key agent.json)      # a3tk_…, shown once

# talk to it, as your app would: the answer streams back as server-sent events
curl -N $A3T_URL/chat -H "Authorization: Bearer $AGENT_KEY" -H 'Content-Type: application/json' \
  -d "{\"session_id\": \"$AGENT_ID:ticket-4182\", \"message\": \"Where is my refund?\"}"
```

Send another message with the same `session_id` and it carries on the conversation.
Use a new `session_id` the next day and it still remembers what it learned, from ADB.

**4. Build agents from Claude Code (or any MCP client).** A3T's platform is a set of
MCP tools: flows, runs, agents, resources and triggers, 75 in all. Each call runs as
you and is checked against policy:

```bash
claude mcp add --transport http a3t http://localhost:3002/message \
  --header "Authorization: Bearer $A3T_TOKEN"
```

A sign-in token lasts an hour. Sign in again for a new one.

The image is for Linux x86_64. Docker Desktop on a Mac with Apple silicon runs it
under emulation.

## How it works

```mermaid
flowchart LR
  App["Your app<br/>POST /chat + agent key"] --> GW
  Dev["Developers<br/>MCP (Claude Code, VS Code)"] --> GW
  Console["A3T console<br/>Security, Studio, Agents"] --> GW
  subgraph A3T [A3T]
    GW["API<br/>data plane + control plane"] --> P{{"Policy check<br/>Cedar, every call"}}
    P --> F["FlowR<br/>workflow engine:<br/>agent loop, tools, triggers, approvals"]
  end
  F --> M["Models<br/>OpenRouter, Anthropic,<br/>any OpenAI-compatible API"]
  F --> T["Tools<br/>MCP servers, HTTP, flows"]
  F --> ADB[("ADB<br/>memory, knowledge,<br/>decision log")]
  P -. "every decision" .-> ADB
```

- **Every agent turn is a flow run.** The agent template is a flow, so a turn has a
  timeline, a journal and resume points like any other run.
- **The policy check is one choke point.** Tool calls, model calls, memory access
  and flow runs all go through it. There's no second path that skips it.
- **Platform agents run the platform.** Projects, templates, resources, governance
  and knowledge are each an agent with tools: the console, MCP clients and your
  backend all call the same tools.
- **Resources are named, not hard-coded.** Models, databases, MCP servers and secrets
  are resources in a project. Secrets are sealed at rest, and a project can use only
  its own.
- **Scales out.** The image above is everything in one process. The hosted service
  runs the same code as a cluster on Kubernetes: stateless FlowR pods, runtimes per
  project, and an ADB cluster.

## API and MCP

| Interface | Where | Use it for | Auth |
|---|---|---|---|
| Agent chat | `POST /chat` | Talk to an agent. The answer streams as SSE; `session_id` is `<agent id>:<conversation>` | The agent's key (`a3tk_…`) |
| Agent webhook | `POST /webhook/agent/{agent id}/chat` | The same, at the agent's own webhook address | The agent's key |
| Agent tools | `GET /agents/{agent}/tools`, `POST /agents/{agent}/tools/{tool}` | The control plane: create, change, block, share and inspect agents, projects, templates and resources | Sign-in token |
| Agent keys | `GET`, `POST /agents/{id}/keys`, `DELETE /agents/{id}/keys/{key}` | Make, list and revoke an agent's keys | Sign-in token |
| Versions and branches | `/agents/{id}/versions`, `/branches`, `/deployments`, `/fork` | Version an agent, branch its memory, pin an environment to a version, roll back | Sign-in token |
| Approvals | `GET /inputs`, `POST /inputs/{id}` | The calls waiting for a person, and their answers | Sign-in token |
| Webhooks and events | `POST /webhook/{path}`, `POST /events/{project}` | Start flows from other systems | Per trigger |
| MCP | `POST /message` (JSON-RPC), `GET /sse` | The whole platform as MCP tools | Sign-in token |
| Sign-in | `POST /auth/login`, `/auth/sso/*`, `/.well-known/oauth-protected-resource` | Tokens for people; organisations' own sign-in | — |
| Health and metrics | `GET /health`, `GET /metrics` (Prometheus) | Probes and monitoring | — |

Every endpoint, with examples, is in the **[HTTP API](https://docs.a3t.io/api/http/)**
and **[MCP tools](https://docs.a3t.io/api/mcp-tools/)** docs.

## Configure

The image is set up by environment variables:

| Setting | What it does |
|---|---|
| `OPENROUTER_API_KEY` / `ANTHROPIC_API_KEY` | The model key. Saved as the secret `a3t/sec_a3t_openrouter` or `a3t/sec_a3t_anthropic`, and the default model `a3t/llm_a3t_default` is made from it (OpenRouter first) |
| `A3T_ADB_URL`, `A3T_ADB_FLIGHT_URL` | The ADB for memory and the decision log (`a3t/db_a3t_adb`). Flight defaults to the same host on port 3001 |
| `A3T_ADMIN_EMAIL`, `A3T_ADMIN_PASSWORD` | The first SuperAdmin's sign-in, set on first start (default `admin@localhost` and a generated password) |
| `FLOWR_JWT_SECRET`, `FLOWR_SECRETS_KEY` | The token signing secret and the key that seals stored secrets. Made on first start and kept in `/data` unless you give them |
| `MCP_RESOURCE_URI` | The address clients reach A3T at, when it isn't `http://localhost:3002` |

- **Adding things later:** a key or an ADB added later is picked up at the next
  start.
- **Other models:** agents that don't name a model use `a3t/llm_a3t_default`. To use
  another model, change that resource or add your own in **Resources**. Any
  OpenAI-compatible API works.
- **Data:** everything else A3T keeps is in the `/data` volume.

## Build from source

FlowR builds next to sibling checkouts of [ADB](https://github.com/a3t-ai/ADB) and
[AQL](https://github.com/a3t-ai/AQL). You need stable Rust, `protoc` and Node 20 or later:

```
Dev/
  A3T/   this repository
  ADB/
  AQL/
```

```bash
cd flowr && cargo build --release -p flowr-server --features ee   # target/release/flowr
cd a3t/ui && npm ci && npm run build                              # the console, in build/

# run it like the image does
A3T_INSTALL_DIR=a3t/backend/flows A3T_CONSOLE_DIR=a3t/ui/build \
CLAWDFLOW_DATA_DIR=./data/flowr A3T_DB_PATH=./data/a3t/a3t-platform.lance \
FLOWR_SECURITY_POLICY_HOOK=cedar A3T_ADB_URL=http://localhost:3000 \
  flowr/target/release/flowr --config flowr/crates/flowr-server/config/flowr.yaml --mode http --port 3002
```

`./deploy.sh build a3t && ./deploy.sh image a3t <tag>` builds the image. With no
arguments, `./deploy.sh` prints its other targets (the cluster images).

| Path | What it is |
|---|---|
| `shared/` | Workflow DSL parser (`swf-parser`), runtime (`swf-runtime`), expressions (`flowr-expr`), types, storage traits, MCP core, policy contract, metrics |
| `flowr/` | The FlowR workspace: `flowr-ce` (engine, handlers, MCP tools), `flowr-ce-storage`, `flowr-ce-agents`, `flowr-server` (the HTTP server and binary), `flowr-canvas` (Kubernetes controller) and `a3t-security` (Cedar policy, OIDC; built with `--features ee`) |
| `a3t/ui/` | The A3T console and Studio (SvelteKit) |
| `a3t/backend/flows/` | A3T's own flows: installers, platform agents and the agent templates |
| `a3t/policies/` | Cedar schema, baseline policy and the policy catalogue |
| `a3t/wwwdocs/` | Developer docs ([docs.a3t.io](https://docs.a3t.io)) |
| `deploy/` | The image's entrypoint and Kubernetes manifests |
| `tests/` | Workflow test flows and runner, policy fixtures, the choke-point check |

## Status

A3T is a pre-release. It runs the hosted service at [a3t.io](https://a3t.io), but its
APIs, flow catalogue and stored data can still change between versions, with no
migration from one to the next yet. Issues and feedback are welcome on
[GitHub](https://github.com/a3t-ai/A3T/issues).

## Licence

A3T is licensed under the [Elastic License 2.0](LICENSE) (ELv2), and no licence key is
needed for any feature. You may use, copy, modify and distribute it, including in
production and in your own products. You may not:
- provide A3T to others as a hosted or managed service;
- circumvent licence-key functionality;
- remove licensing notices.

See [NOTICE](NOTICE) for third-party code.
