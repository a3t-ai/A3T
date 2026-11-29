// Agent test sets: stored results grouped into runs, and two runs compared per case.
//   node a3t/ui/tests/agent-test-runs.test.mjs
import assert from 'node:assert/strict';
import { groupRuns, diffRuns, newRunId } from '../src/lib/components/agent/testRuns.js';

const row = (run_id, i, pass, answer, at, extra = {}) => ({
  id: `tr-${run_id}-${i}`, run_id, set_id: 'ts-1', case_index: String(i), question: `q${i}`, kind: 'contains',
  expected: 'x', answer, pass: String(pass), why: '', output_check: '', duration_ms: '1000', tokens: '10', cost_usd: '',
  agent_version: '3', template_version: 't@1', branch: 'main', by: 'ann', at, ...extra,
});

const results = [
  row('r1', 1, false, 'B', '2026-11-29T10:00:01Z'), row('r1', 0, true, 'A', '2026-11-29T10:00:00Z'),
  row('r1', 2, true, 'C', '2026-11-29T10:00:02Z'),
  row('r2', 0, false, 'A2', '2026-11-29T11:00:00Z', { agent_version: '4', branch: 'try-1' }),
  row('r2', 1, true, 'B2', '2026-11-29T11:00:01Z', { agent_version: '4', branch: 'try-1' }),
  row('r2', 3, true, 'D', '2026-11-29T11:00:02Z', { agent_version: '4', branch: 'try-1' }),
  { run_id: '' },
];

const runs = groupRuns(results);
assert.equal(runs.length, 2, 'two runs; a row without a run id is skipped');
assert.equal(runs[0].run_id, 'r2', 'newest first');
assert.deepEqual([runs[0].agent_version, runs[0].branch, runs[0].passed, runs[0].total], ['4', 'try-1', 2, 3]);
assert.deepEqual(runs[1].cases.map((c) => c.case_index), ['0', '1', '2'], 'cases in order');
assert.equal(runs[1].ms, 3000);

const d = diffRuns(runs[1], runs[0]);
assert.deepEqual(d.map((x) => [x.index, x.change]), [['0', 'broke'], ['1', 'fixed'], ['2', 'gone'], ['3', 'new']]);
const same = diffRuns(runs[1], { ...runs[1], cases: runs[1].cases.map((c) => (c.case_index === '2' ? { ...c, answer: 'C, said otherwise' } : c)) });
assert.deepEqual(same.map((x) => x.change), ['same', 'same', 'changed']);

assert.match(newRunId(0), /^r0[0-9a-z]{2}$/);
assert.ok(newRunId(2) > newRunId(1), 'later ids sort later');
console.log('agent-test-runs: ok');
