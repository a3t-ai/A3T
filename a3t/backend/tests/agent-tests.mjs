#!/usr/bin/env node
/**
 * Agent test sets (a3t/flow_a3t_agent_tests), end to end on a real FlowR and ADB.
 *
 * Starts its own ADB and FlowR EE (throwaway JWT secret) and a stub model, loads the
 * core agent, a3t/tmpl_a3t_agent and the test-set flow, seeds one agent, then checks:
 *   - save_set (and its refusals), sets, delete_set;
 *   - run_case: each kind (contains, exact, json_schema, rubric judged by the agent's
 *     model) is a real turn of the agent, checked and stored with the version and branch;
 *   - runs: the results, grouped by run id by the console.
 *
 *   node a3t/backend/tests/agent-tests.mjs --adb <adb bin> --flowr <flowr EE bin>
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
  console.error('usage: agent-tests.mjs --adb <adb bin> --flowr <flowr EE bin>');
  process.exit(2);
}
const FLOWS = join(dirname(fileURLToPath(import.meta.url)), '..', 'flows');
const sleep = ms => new Promise(r => setTimeout(r, ms));
const freePort = () => new Promise(res => { const s = netServer().listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => res(p)); }); });
let failures = 0;
const check = (label, ok, detail = '') => { console.log(`${ok ? '✓' : '✗'} ${label}${ok || !detail ? '' : `  — ${String(detail).slice(0, 600)}`}`); if (!ok) failures++; };

const tmp = mkdtempSync(join(tmpdir(), 'agent-tests-'));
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

// ── stub model: answers the question back; JSON when asked; a judge's verdict ──
const prompts = [];
const llm = httpServer((req, res) => {
  let body = '';
  req.on('data', d => { body += d; });
  req.on('end', () => {
    const b = JSON.parse(body || '{}');
    const system = (b.messages ?? []).find(m => m.role === 'system')?.content ?? '';
    const user = [...(b.messages ?? [])].reverse().find(m => m.role === 'user')?.content ?? '';
    prompts.push({ system, user });
    let content = `stub answer to: ${user}`;
    if (system.startsWith('You grade one answer')) {
      const answer = user.split("The agent's answer:\n")[1] ?? '';
      content = answer.includes('ORD-1042') ? '{"pass": true, "why": "names the order"}' : '{"pass": false, "why": "does not name the order"}';
    } else if (/json/i.test(user)) content = 'Here it is: {"status": "open", "id": 7}';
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
    FLOWR_JWT_SECRET: secret, MCP_RESOURCE_URI: url, RUST_LOG: process.env.RUST_LOG ?? 'warn',
  });
  await healthy(url, 'FlowR', flowr);
  const b64u = b => Buffer.from(b).toString('base64url');
  const now = Math.floor(Date.now() / 1000);
  const jwt = c => { const h = b64u(JSON.stringify({ alg: 'HS256', typ: 'JWT' })), p = b64u(JSON.stringify(c)); return `${h}.${p}.${createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')}`; };
  const BEARER = jwt({ sub: 'tests-test', org: 'org-default', role: 'superadmin', email: 'tests-test@localhost', name: 'tests-test', aud: url, iss: url, sid: 'tests-session', iat: now, exp: now + 7200 });
  let rpc = 1;
  const tool = async (name, a) => {
    const r = await (await fetch(`${url}/message`, { method: 'POST', headers: { 'content-type': 'application/json', authorization: `Bearer ${BEARER}` }, body: JSON.stringify({ jsonrpc: '2.0', id: rpc++, method: 'tools/call', params: { name, arguments: a } }) })).json();
    const text = r.result?.content?.[0]?.text ?? '';
    return { isError: !!(r.error || r.result?.isError), text: text || JSON.stringify(r.error ?? r) };
  };
  const must = async (name, a) => { const r = await tool(name, a); if (r.isError) throw new Error(`${name}: ${r.text}`); return r.text; };
  const output = text => { const i = text.indexOf('Output:\n'); if (i < 0) return undefined; let o = JSON.parse(text.slice(i + 8)); if (typeof o === 'string') { try { o = JSON.parse(o); } catch {} } return o; };
  const run = async (namespace, name, input) => { const r = await tool('execute_flow', { namespace, name, input }); return { ...r, out: output(r.text) }; };

  await must('create_resource', { namespace: 'a3t', name: 'stub-llm', type_ref: 'llm', config: { provider: 'openai', api_url: `http://127.0.0.1:${llmPort}`, api_key: 'stub', model: 'stub' } });
  await must('create_resource', { namespace: 'a3t', name: 'db_a3t_adb', type_ref: 'adb', config: { url: adbUrl, flight_url: flightUrl } });
  await must('create_resource', { namespace: 'a3t', name: 'db_a3t_platform', type_ref: 'platform-db', config: { backend: 'adb', url: adbUrl, flight_url: flightUrl } });
  // Flows name the versions they extend (flow_system_base@1.0.0, the engine @2.2.0):
  // on a cluster those are in each flow's history. Here, that version first, then today's.
  const history = { 'system/flow_system_base.yaml': '1.0.0', 'system/tmpl_system_agent_engine.yaml': '2.2.0' };
  for (const f of ['system/flow_system_base.yaml', 'system/flow_system_error_handler.yaml', 'system/flow_system_agent_turn.yaml', 'system/tmpl_system_agent_engine.yaml', 'a3t/tmpl_a3t_agent.yaml', 'a3t/flow_a3t_agent_tests.yaml']) {
    const yaml = readFileSync(join(FLOWS, f), 'utf8');
    if (history[f]) await must('create_flow', { yaml: yaml.replace(/^(  version: )'?[\d.]+'?$/m, `$1'${history[f]}'`) });
    const doc = yaml.match(/^  namespace: (\S+)\n  name: (\S+)/m);
    const r = await tool(history[f] ? 'update_flow' : 'create_flow', history[f] ? { namespace: doc[1], name: doc[2], yaml, version: yaml.match(/^  version: '?([\d.]+)'?$/m)[1] } : { yaml });
    check(`load ${f}`, !r.isError, r.text);
  }
  const install = readFileSync(join(FLOWS, 'system/flow_system_schema_install.yaml'), 'utf8');
  const tableStep = name => install.slice(install.indexOf(`- ${name}:`)).split(/\n- /)[0];
  await must('create_flow', { yaml: `document: { dsl: '1.0.3', namespace: a3t, name: tests-test-tables, version: '1.0.0' }
do:
${tableStep('create-errors')}
${tableStep('create-agent-turns')}
${tableStep('create-agent-configs')}
${tableStep('create-agent-tests')}
${tableStep('create-agent-test-results')}
` });
  check('platform tables', !(await run('a3t', 'tests-test-tables', {})).isError);
  await must('create_flow', { yaml: `document: { dsl: '1.0.3', namespace: a3t, name: tests-test-put, version: '1.0.0' }
do:
  - put:
      call: lancedb
      with: { operation: insert, table: agent_configs, records: '\${ [.row] }', _resource: a3t/db_a3t_platform }
` });
  let r = await run('a3t', 'tests-test-put', { row: { id: 'agent_acme_support', org_id: 'org-default', name: 'support', namespace: 'acme', template_id: 'tmpl_system_agent_engine', template_version: '2.2.0', status: 'active', mode: 'session', created_by: 'tests-test', created_at: '2026-11-29T00:00:00Z', updated_at: '2026-11-29T00:00:00Z',
    resource_bindings: JSON.stringify({ llm: 'a3t/stub-llm' }), variables: JSON.stringify({ system_prompt: 'You answer Acme order questions.', temperature: 0, mcp_servers: [] }) } });
  check('the agent', !r.isError, r.text);

  const T = input => run('a3t', 'flow_a3t_agent_tests', { id: 'agent_acme_support', ...input });
  // ── save_set ──
  r = await T({ action: 'save_set', name: 'bad', cases: [{ question: 'x', kind: 'regex', value: 'y' }] });
  check('save_set: an unknown check is refused', r.isError && /Not a test set|test set/.test(r.text), r.text);
  r = await T({ action: 'save_set', name: 'bad', cases: [{ question: 'x', kind: 'json_schema', schema: 'nope' }] });
  check('save_set: a schema that is not an object is refused', r.isError, r.text);
  r = await T({ action: 'save_set', id: "x' OR '1'='1", name: 'n', cases: [{ question: 'q', kind: 'exact', value: 'v' }] });
  check('a quote in an id is refused', r.isError && /made of letters/.test(r.text), r.text);
  const cases = [
    { question: 'Where is my parcel?', kind: 'contains', value: ['stub ANSWER', 'parcel'] },
    { question: 'Say nope', kind: 'exact', value: 'nope' },
    { question: 'Status as json please', kind: 'json_schema', schema: { type: 'object', required: ['status'], properties: { status: { enum: ['open', 'closed'] } } } },
    { question: 'Where is ORD-1042?', kind: 'rubric', value: 'Names the order ORD-1042' },
  ];
  r = await T({ action: 'save_set', name: 'Orders', cases });
  const setId = r.out?.set?.id;
  check('save_set: stored', !r.isError && r.out?.ok && /^ts-/.test(setId ?? '') && r.out.set.cases.length === 4, r.text);
  r = await T({ action: 'save_set', set_id: setId, name: 'Orders v2', cases });
  check('save_set again: replaced, same id', !r.isError && r.out?.set?.id === setId, r.text);
  r = await T({ action: 'sets' });
  check('sets: one, cases parsed', r.out?.sets?.length === 1 && r.out.sets[0].name === 'Orders v2' && r.out.sets[0].cases[2].schema?.required?.[0] === 'status', r.text);

  // ── run_case ──
  const results = [];
  for (let i = 0; i < cases.length; i++) {
    r = await T({ action: 'run_case', set_id: setId, run_id: 'r1', index: i });
    check(`run_case ${i} (${cases[i].kind}): ran`, !r.isError && r.out?.ok, r.text);
    results.push(r.out?.result ?? {});
  }
  check('contains: passes', results[0].pass === 'true', JSON.stringify(results[0]));
  check('exact: fails, says what it got', results[1].pass === 'false' && /expected exactly/.test(results[1].why), JSON.stringify(results[1]));
  check('json_schema: the JSON in the prose matches', results[2].pass === 'true', JSON.stringify(results[2]));
  check('rubric: judged by its model', results[3].pass === 'true' && results[3].why === 'names the order', JSON.stringify(results[3]));
  check('the judge saw the rubric and the answer', prompts.some(p => p.system.startsWith('You grade') && p.user.includes('Names the order ORD-1042') && p.user.includes('stub answer to: Where is ORD-1042?')));
  check('each case is its own conversation of the agent', prompts.filter(p => p.system.startsWith('You answer Acme')).length === 4);
  check('results carry run, version, branch, time', results.every(x => x.run_id === 'r1' && x.branch === 'main' && x.template_version === 'tmpl_system_agent_engine@2.2.0' && Number(x.duration_ms) >= 0));
  r = await T({ action: 'run_case', set_id: setId, run_id: 'r2', index: 3, branch: 'try-1' });
  check('a run on a branch says so', r.out?.result?.branch === 'try-1', r.text);
  r = await T({ action: 'run_case', set_id: setId, run_id: 'r2', index: 9 });
  check('run_case: no such case is a 404', r.isError && /with a case 9/.test(r.text), r.text);

  // ── runs, delete ──
  r = await T({ action: 'runs' });
  check('runs: every result, newest first', r.out?.results?.length === 5 && r.out.results[0].run_id === 'r2', r.text);
  r = await T({ action: 'delete_set', set_id: setId });
  check('delete_set', r.out?.deleted === true, r.text);
  r = await T({ action: 'runs', set_id: setId });
  check('its results stay after the set is deleted', r.out?.results?.length === 5, r.text);
  check('sets: none left', (await T({ action: 'sets' })).out?.sets?.length === 0);
  if (process.env.DEBUG) {
    await must('create_flow', { yaml: `document: { dsl: '1.0.3', namespace: a3t, name: tests-test-errors, version: '1.0.0' }
do:
  - q:
      call: lancedb
      with: { operation: query, table: a3t_errors, limit: 100, _resource: a3t/db_a3t_platform }
` });
    for (const e of (await run('a3t', 'tests-test-errors', {})).out ?? []) console.log('  a3t_errors:', e.flow, e.step, e.class, (e.detail ?? '').slice(0, 600));
  }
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
