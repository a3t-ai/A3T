#!/usr/bin/env node
/**
 * The agents control plane (a3t/flow_a3t_agent_control), end to end on a real FlowR and ADB.
 *
 * Starts its own ADB and FlowR EE (throwaway JWT secret), loads the platform base,
 * the error handler and the control flows, creates the platform tables, then checks:
 *   - create from a template and from an agent (inherit, clone); bad input refused;
 *   - get: record, relation, endpoints, visibility;
 *   - lineage: ancestors (agent, then template) and descendants;
 *   - forks as the console makes them and as FlowR does (POST /agents/{id}/fork):
 *     compare, merge (procedures into the source's registered memory space,
 *     through ADB), the refusals (config changed, not a fork), evolve;
 *   - a memory branch: made, compared, merged into main, and promoted;
 *   - share, shares, shared_with (namespace and public), unshare.
 *
 *   node a3t/backend/tests/agent-control.mjs --adb <adb bin> --flowr <flowr EE bin>
 */
import { spawn, spawnSync } from 'node:child_process';
import { createHmac, randomBytes } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createServer as netServer } from 'node:net';
import { createServer as httpServer } from 'node:http';

const args = Object.fromEntries(process.argv.slice(2).reduce((a, v, i, all) => (v.startsWith('--') ? [...a, [v.slice(2), all[i + 1]]] : a), []));
if (!args.adb || !args.flowr) {
  console.error('usage: core-agent.mjs --adb <adb bin> --flowr <flowr EE bin>');
  process.exit(2);
}
const FLOWS = join(dirname(fileURLToPath(import.meta.url)), '..', 'flows');
const sleep = ms => new Promise(r => setTimeout(r, ms));
const freePort = () => new Promise(res => { const s = netServer().listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => res(p)); }); });
let failures = 0;
const check = (label, ok, detail = '') => { console.log(`${ok ? '✓' : '✗'} ${label}${ok || !detail ? '' : `  — ${String(detail).slice(0, 600)}`}`); if (!ok) failures++; };
// What the engine doesn't do yet: shown, not counted (.ai/CORE_AGENT_ENGINE_REQUESTS.md).
let gaps = 0;
const known = (label, ok, request, detail = '') => { console.log(`${ok ? '✓' : '!'} ${label}${ok ? '' : `  — known engine gap, ${request}${detail ? `: ${String(detail).slice(0, 300)}` : ''}`}`); if (!ok) gaps++; };

const tmp = mkdtempSync(join(tmpdir(), 'core-agent-'));
const children = new Set();
function start(bin, argv, env) {
  const c = spawn(bin, argv, { env: { ...process.env, RUST_LOG: 'warn', ...env }, stdio: ['ignore', 'ignore', 'pipe'] });
  let log = '';
  c.stderr.on('data', d => { log = (log + d).slice(-20000); });
  c.log = () => log;
  c.on('exit', () => children.delete(c));
  children.add(c);
  return c;
}
async function healthy(url, who, c) {
  for (let i = 0; i < 400; i++) {
    try { if ((await fetch(`${url}/health`)).ok) return; } catch {}
    await sleep(100);
  }
  throw new Error(`${who} not healthy: ${c.log()}`);
}

// ── stub LLM: OpenAI-compatible; remembers every system prompt it was sent ──
const prompts = [];
let llmMode = 'ok';
const llm = httpServer((req, res) => {
  let body = '';
  req.on('data', d => { body += d; });
  req.on('end', () => {
    const b = JSON.parse(body || '{}');
    const system = (b.messages ?? []).find(m => m.role === 'system')?.content ?? '';
    prompts.push(system);
    if (llmMode === 'fail') { res.writeHead(400, { 'content-type': 'application/json' }); res.end(JSON.stringify({ error: { message: 'stub: model refused the request' } })); return; }
    const user = [...(b.messages ?? [])].reverse().find(m => m.role === 'user')?.content ?? '';
    const content = `stub answer to: ${user}`;
    if (b.stream) {
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.write(`data: ${JSON.stringify({ choices: [{ delta: { content } }] })}\n\n`);
      res.end('data: [DONE]\n\n');
    } else {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ choices: [{ message: { role: 'assistant', content } }] }));
    }
  });
});

let flowr;
try {
  const [adbPort, flightPort, flowrPort, llmPort] = [await freePort(), await freePort(), await freePort(), await freePort()];
  const adbUrl = `http://127.0.0.1:${adbPort}`, flightUrl = `http://127.0.0.1:${flightPort}`;
  const adb = start(args.adb, ['--data-dir', join(tmp, 'adb'), 'serve-http', '--host', '127.0.0.1', '--port', String(adbPort), '--flight-port', String(flightPort)], {});
  await healthy(adbUrl, 'ADB', adb);
  await new Promise(r => llm.listen(llmPort, '127.0.0.1', r));

  const url = `http://127.0.0.1:${flowrPort}`;
  const secret = randomBytes(32).toString('hex');
  flowr = start(args.flowr, ['--mode', 'http', '--port', String(flowrPort)], {
    HOSTNAME: 'flowr-console', CLAWDFLOW_DATA_DIR: join(tmp, 'flowr'),
    FLOWR_JWT_SECRET: secret, MCP_RESOURCE_URI: url,
    RUST_LOG: process.env.RUST_LOG ?? 'warn',
  });
  await healthy(url, 'FlowR', flowr);
  const b64u = b => Buffer.from(b).toString('base64url');
  const now = Math.floor(Date.now() / 1000);
  const jwt = c => { const h = b64u(JSON.stringify({ alg: 'HS256', typ: 'JWT' })), p = b64u(JSON.stringify(c)); return `${h}.${p}.${createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')}`; };
  const BEARER = jwt({ sub: 'core-test', org: 'org-default', role: 'superadmin', email: 'core-test@localhost', name: 'core-test', aud: url, iss: url, sid: 'core-test-session', iat: now, exp: now + 7200 });
  console.log(`  ADB ${adbUrl}, FlowR ${url}, stub LLM :${llmPort}`);

  let rpc = 1;
  const tool = async (name, a) => {
    const r = await (await fetch(`${url}/message`, { method: 'POST', headers: { 'content-type': 'application/json', authorization: `Bearer ${BEARER}` }, body: JSON.stringify({ jsonrpc: '2.0', id: rpc++, method: 'tools/call', params: { name, arguments: a } }) })).json();
    const text = r.result?.content?.[0]?.text ?? '';
    return { isError: !!(r.error || r.result?.isError), text: text || JSON.stringify(r.error ?? r) };
  };
  const must = async (name, a) => { const r = await tool(name, a); if (r.isError) throw new Error(`${name}: ${r.text}`); return r.text; };
  const output = text => {
    const i = text.indexOf('Output:\n');
    if (i < 0) return undefined;
    let o = JSON.parse(text.slice(i + 8));
    if (typeof o === 'string') { try { o = JSON.parse(o); } catch {} }
    return o;
  };
  const run = async (namespace, name, input) => { const r = await tool('execute_flow', { namespace, name, input }); return { ...r, out: output(r.text) }; };
  const aql = async (query, variables) => {
    const r = await (await fetch(`${adbUrl}/query`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ query, variables }) })).json();
    if (!r.success) throw new Error(`${query}: ${r.error}`);
    return (r.data?.data ?? r.data)?.records ?? [];
  };
  const rows = async (table, filter) => {
    const r = await run('a3t', 'core-test-rows', { table, filter });
    if (r.isError) throw new Error(`rows ${table}: ${r.text}`);
    return Array.isArray(r.out) ? r.out : (r.out?.rows ?? r.out?.data ?? []);
  };

  await must('create_resource', { namespace: 'a3t', name: 'adb', type_ref: 'adb', config: { url: adbUrl, flight_url: flightUrl } });
  // The org's ADB, as an install names it (agent memory: agent_space::ORG_ADB).
  await must('create_resource', { namespace: 'a3t', name: 'db_a3t_adb', type_ref: 'adb', config: { url: adbUrl, flight_url: flightUrl } });
  await must('create_resource', { namespace: 'a3t', name: 'db_a3t_platform', type_ref: 'platform-db', config: { backend: 'adb', url: adbUrl, flight_url: flightUrl } });
  // The platform flows pin system/flow_system_base@1.0.0 while the file is 1.0.1 now:
  // the 1.0.0 the flows name is loaded first (an install has it in its history).
  const base = readFileSync(join(FLOWS, 'system/flow_system_base.yaml'), 'utf8');
  check('load system/flow_system_base@1.0.0', !(await tool('create_flow', { yaml: base.replace(/^  version: .*$/m, '  version: 1.0.0') })).isError);
  for (const f of ['system/flow_system_base.yaml', 'system/flow_system_error_handler.yaml', 'system/flow_system_agent_control_install.yaml', 'a3t/flow_a3t_agent_control.yaml']) {
    const r = await tool('create_flow', { yaml: readFileSync(join(FLOWS, f), 'utf8') });
    check(`load ${f}`, !r.isError, r.text);
  }
  const install = readFileSync(join(FLOWS, 'system/flow_system_schema_install.yaml'), 'utf8');
  const tableStep = name => install.slice(install.indexOf(`- ${name}:`)).split(/\n- /)[0];
  await must('create_flow', { yaml: `document: { dsl: '1.0.3', namespace: a3t, name: ctl-test-tables, version: '1.0.0' }
do:
${tableStep('create-errors')}
${tableStep('create-template-registry')}
${tableStep('create-agent-configs')}
${tableStep('create-agent-events')}
` });
  check('platform tables', !(await run('a3t', 'ctl-test-tables', {})).isError);
  for (const n of [1, 2]) {
    const ri = await run('system', 'flow_system_agent_control_install', {});
    check(`flow_system_agent_control_install run ${n}`, ['agent_relations', 'agent_shares'].every(t => (ri.out?.tables ?? []).includes(t)), ri.text?.slice(0, 400));
  }
  await must('create_flow', { yaml: `document: { dsl: '1.0.3', namespace: a3t, name: core-test-rows, version: '1.0.0' }
do:
  - q:
      call: lancedb
      with: { operation: query, table: '\${ .table }', filter: '\${ .filter }', limit: 100, _resource: a3t/db_a3t_platform }
` });
  await must('create_flow', { yaml: `document: { dsl: '1.0.3', namespace: a3t, name: ctl-test-seed, version: '1.0.0' }
do:
  - tpl:
      call: lancedb
      with:
        operation: insert
        table: template_registry
        records:
          - { id: tpl-support, org_id: org-default, name: support-agent, version: '2.1.0', source: system, spec_yaml: 'system/tmpl_system_agent_engine', digest: '', signed_by: '', tags: '', vertical: '', published: 'true', created_by: test, created_at: '2026-11-12', updated_at: '2026-11-12' }
        _resource: a3t/db_a3t_platform
` });
  check('seed template', !(await run('a3t', 'ctl-test-seed', {})).isError);
  const ctl = input => run('a3t', 'flow_a3t_agent_control', { org_id: 'org-default', user_id: 'tester', ...input });

  // ── create ── (an agent's id is its name, agent_<project>_<name>: a3t/NAMING.md)
  const PARENT = 'agent_acme_support_main', CHILD = 'agent_acme_support_eu';
  let r = await ctl({ action: 'create', name: 'support-main', project: 'acme', from: { kind: 'template', id: 'tpl-support' }, values: { system_prompt: 'You help Acme customers.', llm_resource: 'a3t/x', ep_path: `/agent/${PARENT}/chat` }, resource_bindings: { llm: 'a3t/x' } });
  check('create from template', r.out?.ok === true && r.out?.agent?.id === PARENT && r.out?.relation?.kind === 'template', r.text);
  check('  endpoints: control + data', r.out?.endpoints?.control === `/agents/${PARENT}` && r.out?.endpoints?.data?.session_id === `${PARENT}:<session>`, JSON.stringify(r.out?.endpoints));
  r = await ctl({ action: 'create', name: 'support-eu', from: { kind: 'agent', id: PARENT }, mode: 'inherit', values: { temperature: 0.2 } });
  check('create inherit from agent', r.out?.ok === true && r.out?.agent?.id === CHILD && r.out?.relation?.kind === 'inherit', r.text);
  r = await ctl({ action: 'get', id: CHILD });
  check('get: values inherited and overridden', r.out?.agent?.variables?.system_prompt === 'You help Acme customers.' && r.out?.agent?.variables?.temperature === 0.2 && r.out?.agent?.namespace === 'acme', JSON.stringify(r.out?.agent));
  check('get: relation and private by default', r.out?.relation?.parent?.id === PARENT && r.out?.visibility === 'private', JSON.stringify([r.out?.relation, r.out?.visibility]));
  r = await ctl({ action: 'create', name: 'x', from: { kind: 'agent', id: 'agt-nope' } });
  check('create: unknown source refused', r.isError && /agt-nope/.test(r.text), r.text);

  // ── relate replaces ──
  await ctl({ action: 'create', name: 'root', project: 'acme', from: { kind: 'template', id: 'tpl-support' } });
  await ctl({ action: 'create', name: 'moved', project: 'acme', from: { kind: 'template', id: 'tpl-support' } });
  r = await ctl({ action: 'relate', id: 'agent_acme_moved', parent: { kind: 'agent', id: 'agent_acme_root' }, relation: 'inherit' });
  r = await ctl({ action: 'lineage', id: 'agent_acme_moved' });
  check('relate replaces the relation', JSON.stringify((r.out?.ancestors ?? []).map(a => a.id)) === JSON.stringify(['agent_acme_root', 'tpl-support']), JSON.stringify(r.out));
  r = await ctl({ action: 'lineage', id: 'agent_acme_root' });
  check('  one row per agent', (r.out?.descendants ?? []).filter(d => d.id === 'agent_acme_moved').length === 1, JSON.stringify(r.out));

  // ── lineage ──
  r = await ctl({ action: 'create', name: 'support-eu-de', from: { kind: 'agent', id: CHILD }, mode: 'clone' });
  r = await ctl({ action: 'lineage', id: 'agent_acme_support_eu_de' });
  check('lineage: ancestors up to the template', JSON.stringify((r.out?.ancestors ?? []).map(a => a.id)) === JSON.stringify([CHILD, PARENT, 'tpl-support']), JSON.stringify(r.out));
  r = await ctl({ action: 'lineage', id: PARENT });
  check('lineage: descendants', (r.out?.descendants ?? []).map(d => d.id).includes(CHILD), JSON.stringify(r.out));

  // ── fork, then compare / merge / evolve ──
  // A fork as the console makes it (Lineage → Fork: tool_a3t_agent_create, mode fork):
  // the source's values plus its own endpoint and where it came from, and its memory
  // in the space the flow registers for it.
  const forkValues = id => ({ ep_path: `/agent/${id}/chat`, canvasRef: null, clonedFrom: null, forkedFrom: PARENT, inheritedFrom: null, fromName: PARENT });
  const FORK = 'agent_acme_support_fork', CHANGED = 'agent_acme_support_changed';
  r = await ctl({ action: 'create', name: 'support-fork', project: 'acme', from: { kind: 'agent', id: PARENT }, mode: 'fork', values: forkValues(FORK) });
  check('create: a fork from an agent', r.out?.ok === true && r.out?.relation?.kind === 'fork', r.text);
  r = await ctl({ action: 'create', name: 'support-changed', project: 'acme', from: { kind: 'agent', id: PARENT }, mode: 'fork', values: { ...forkValues(CHANGED), system_prompt: 'Different.' } });
  check('create: a second fork, with other instructions', r.out?.ok === true, r.text);
  const spaces = await rows('agent_memory', `agent_id = '${FORK}' OR agent_id = '${PARENT}'`);
  check('  each has its memory space registered (its id)', spaces.length === 2 && spaces.every(s => s.namespace === s.agent_id), JSON.stringify(spaces));
  await aql(`STORE INTO PROCEDURAL (key = "proc-refund", name = "refund", pattern = "refund order", steps = "get_order then refund") NAMESPACE "${FORK}"`);
  await aql(`STORE INTO PROCEDURAL (key = "proc-track", name = "track", pattern = "where is my order", steps = "get_order") NAMESPACE "${FORK}"`);
  await aql(`STORE INTO PROCEDURAL (key = "proc-refund", name = "refund", pattern = "refund", steps = "old") NAMESPACE "${PARENT}"`);
  r = await ctl({ action: 'compare', id: FORK });
  check('compare: its own endpoint and origin are no change → mergeable', r.out?.mergeable === true && r.out?.next === 'merge' && r.out?.memory?.from === FORK && r.out?.memory?.into === PARENT, JSON.stringify(r.out));
  r = await ctl({ action: 'compare', id: CHANGED });
  check('compare: instructions changed → evolve', r.out?.mergeable === false && JSON.stringify(r.out?.changed) === JSON.stringify(['values.system_prompt']), JSON.stringify(r.out));
  r = await ctl({ action: 'compare', id: CHILD });
  check('compare: an inherit is not a fork', r.isError && /only a fork/i.test(r.text), r.text);
  r = await ctl({ action: 'merge', id: FORK });
  check('merge: procedures into the source', r.out?.ok === true && r.out?.procedures === 2 && r.out?.into === PARENT, r.text);
  const merged = await aql(`RECALL FROM PROCEDURAL NAMESPACE "${PARENT}" LIMIT 10`);
  check('  source has the new and the updated procedure', merged.length === 2 && merged.some(m => m.data?.key === 'proc-refund' && JSON.stringify(m.data?.steps) === JSON.stringify(['get_order then refund'])), JSON.stringify(merged.map(m => m.data)));
  const ev = await rows('agent_events', `agent_config_id = '${PARENT}' AND event_type = 'merged'`);
  check('  the source’s history says so', ev.length === 1 && JSON.parse(ev[0].payload).procedures === 2, JSON.stringify(ev));
  r = await ctl({ action: 'merge', id: FORK });
  check('merge again: the same procedures update in place', r.out?.ok === true && r.out?.procedures === 2 && (await aql(`RECALL FROM PROCEDURAL NAMESPACE "${PARENT}" LIMIT 10`)).length === 2, r.text);
  r = await ctl({ action: 'merge', id: CHANGED });
  check('merge: refused when more than procedures changed', r.isError && /evolve/i.test(r.text), r.text);
  r = await ctl({ action: 'evolve', id: CHANGED });
  check('evolve: a fork that changed more', r.out?.ok === true && r.out?.from === PARENT, r.text);
  r = await ctl({ action: 'get', id: CHANGED });
  check('  relation evolved, ancestor kept', r.out?.relation?.kind === 'evolved' && r.out?.relation?.parent?.id === PARENT, JSON.stringify(r.out?.relation));
  check('  its history says so', (await rows('agent_events', `agent_config_id = '${CHANGED}' AND event_type = 'evolved'`)).length === 1);
  r = await ctl({ action: 'evolve', id: CHANGED });
  check('evolve: not twice', r.isError && /already evolved/i.test(r.text), r.text);
  r = await ctl({ action: 'evolve', id: CHILD });
  check('evolve: an inherit is not a fork', r.isError && /only a fork/i.test(r.text), r.text);
  r = await ctl({ action: 'merge', id: CHANGED });
  check('merge: an evolved agent is not a fork any more', r.isError && /only a fork/i.test(r.text), r.text);

  // A fork made by FlowR (POST /agents/{id}/fork copies the memory into
  // <project>--<new id>), related by the flow: merge uses that space.
  const rest = async (method, path, body) => { const x = await fetch(`${url}${path}`, { method, headers: { 'content-type': 'application/json', authorization: `Bearer ${BEARER}` }, body: body ? JSON.stringify(body) : undefined }); const t = await x.text(); let j = t; try { j = JSON.parse(t); } catch {} return { status: x.status, body: j }; };
  let x = await rest('POST', `/agents/${PARENT}/fork`, { new_agent: { id: 'agent_acme_support_copy', name: 'agent_acme_support_copy' } });
  check('REST fork: a copy with its memory', x.status === 201 && x.body?.agent?.id === 'agent_acme_support_copy', JSON.stringify(x.body).slice(0, 400));
  const COPY = 'agent_acme_support_copy';
  r = await ctl({ action: 'relate', id: COPY, parent: { kind: 'agent', id: PARENT }, relation: 'fork' });
  await aql(`STORE INTO PROCEDURAL (key = "proc-cancel", name = "cancel", pattern = "cancel my order", steps = "cancel_order") NAMESPACE "acme--${COPY}"`);
  r = await ctl({ action: 'compare', id: COPY });
  check('  compare: reads its registered space', r.out?.mergeable === true && r.out?.memory?.from === `acme--${COPY}`, JSON.stringify(r.out));
  r = await ctl({ action: 'merge', id: COPY });
  check('  merge: its procedures (the copied ones and the new one) into the source', r.out?.ok === true && r.out?.procedures === 3, r.text);
  check('  source has the new procedure', (await aql(`RECALL FROM PROCEDURAL NAMESPACE "${PARENT}" LIMIT 10`)).some(m => m.data?.key === 'proc-cancel'));

  // ── a memory branch: made, written, compared, merged into main (Versions & deploy) ──
  // The console's calls, in its order (AgentReleases.svelte): branch, conflicts, merge
  // with main's offset from the comparison; then a second branch promoted to a new agent.
  x = await rest('POST', `/agents/${PARENT}/branches`, { name: 'try1' });
  check('branch: made', x.status === 201, JSON.stringify(x.body).slice(0, 400));
  await aql(`STORE INTO PROCEDURAL (key = "proc-escalate", name = "escalate", pattern = "speak to a person", steps = "handoff") NAMESPACE "${PARENT}@try1"`);
  check('  main does not see the branch’s write', !(await aql(`RECALL FROM PROCEDURAL NAMESPACE "${PARENT}" LIMIT 20`)).some(m => m.data?.key === 'proc-escalate'));
  x = await rest('GET', `/agents/${PARENT}/branches/try1/conflicts`);
  const clean = x.body?.clean ?? [];
  check('  conflicts: the new procedure merges cleanly', x.status === 200 && clean.some(c => JSON.stringify(c).includes('proc-escalate')) && (x.body?.conflicts ?? []).length === 0, JSON.stringify(x.body).slice(0, 600));
  x = await rest('POST', `/agents/${PARENT}/branches/try1/merge`, { main_offset: x.body?.main?.offset ?? 0, resolutions: [] });
  check('merge a branch: into main', x.status === 200 && (x.body?.added ?? 0) + (x.body?.changed ?? 0) >= 1, JSON.stringify(x.body).slice(0, 600));
  check('  main has the procedure', (await aql(`RECALL FROM PROCEDURAL NAMESPACE "${PARENT}" LIMIT 20`)).some(m => m.data?.key === 'proc-escalate'));
  x = await rest('POST', `/agents/${PARENT}/branches/try1/merge`, { main_offset: 0, resolutions: [] });
  check('  merging it again changes nothing', x.status === 200 && x.body?.added === 0 && x.body?.changed === 0, `${x.status} ${JSON.stringify(x.body).slice(0, 300)}`);
  x = await rest('POST', `/agents/${PARENT}/branches`, { name: 'try2' });
  await aql(`STORE INTO PROCEDURAL (key = "proc-vip", name = "vip", pattern = "vip customer", steps = "priority") NAMESPACE "${PARENT}@try2"`);
  x = await rest('POST', `/agents/${PARENT}/branches/try2/promote`, { new_agent: { id: 'agent_acme_support_vip', name: 'agent_acme_support_vip' } });
  check('promote a branch: a new agent with the branch’s memory', x.status === 201 && x.body?.agent?.id === 'agent_acme_support_vip', JSON.stringify(x.body).slice(0, 400));
  check('  its memory has the branch’s procedure', (await aql('RECALL FROM PROCEDURAL NAMESPACE "acme--agent_acme_support_vip" LIMIT 20')).some(m => m.data?.key === 'proc-vip'));
  check('  the source’s main does not', !(await aql(`RECALL FROM PROCEDURAL NAMESPACE "${PARENT}" LIMIT 20`)).some(m => m.data?.key === 'proc-vip'));

  // ── sharing ──
  r = await ctl({ action: 'share', id: PARENT, target: 'globex', rights: { call: true, fork: true } });
  check('share with a namespace', r.out?.ok === true, r.text);
  r = await ctl({ action: 'share', id: PARENT, target: 'globex', rights: { call: true, inherit: true } });
  r = await ctl({ action: 'shares', id: PARENT });
  check('  sharing again replaces the rights', (r.out?.shares ?? []).length === 1 && r.out.shares[0].can_inherit === 'true' && r.out.shares[0].can_fork === 'false', JSON.stringify(r.out));
  await ctl({ action: 'share', id: CHILD, target: '*' });
  r = await ctl({ action: 'get', id: CHILD });
  check('public visibility', r.out?.visibility === 'public', JSON.stringify(r.out?.visibility));
  r = await ctl({ action: 'shared_with', namespace: 'globex' });
  check('shared_with: the namespace’s and public ones', JSON.stringify((r.out?.shares ?? []).map(s => s.agent_id).sort()) === JSON.stringify([CHILD, PARENT]), JSON.stringify(r.out));
  await ctl({ action: 'unshare', id: PARENT, target: 'globex' });
  r = await ctl({ action: 'shares', id: PARENT });
  check('unshare', (r.out?.shares ?? []).length === 0, JSON.stringify(r.out));
  r = await ctl({ action: 'nope' });
  check('unknown action refused', r.isError && /unknown action/i.test(r.text), r.text);
} catch (e) {
  failures++;
  console.error(`✗ ${e.message}`);
  if (process.env.LOGS && flowr) console.error(flowr.log());
} finally {
  llm.close();
  for (const c of children) c.kill('SIGKILL');
  if (process.env.KEEP) console.log(`  kept ${tmp}`); else rmSync(tmp, { recursive: true, force: true });
}
console.log(failures ? `\n${failures} failed` : '\nall passed');
process.exit(failures ? 1 : 0);
