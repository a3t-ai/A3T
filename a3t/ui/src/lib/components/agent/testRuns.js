// Agent test runs, from the stored results (a3t_agent_test_results): one run is
// the rows with one run_id. Plain JS so the node tests (a3t/ui/tests) can load it.

/**
 * @typedef {{ id: string, run_id: string, set_id: string, case_index: string, question: string, kind: string,
 *   expected: string, answer: string, pass: string, why: string, output_check: string, duration_ms: string,
 *   tokens: string, cost_usd: string, agent_version: string, template_version: string, branch: string, by: string, at: string }} Result
 * @typedef {{ run_id: string, set_id: string, at: string, by: string, branch: string, agent_version: string,
 *   template_version: string, passed: number, total: number, ms: number, cases: Result[] }} Run
 */

/** Results grouped into runs, newest first; each run's cases in case order.
 * @param {Result[]} results @returns {Run[]} */
export function groupRuns(results) {
  /** @type {Map<string, Result[]>} */
  const by = new Map();
  for (const r of results ?? []) {
    if (!r?.run_id) continue;
    if (!by.has(r.run_id)) by.set(r.run_id, []);
    by.get(r.run_id).push(r);
  }
  const runs = [...by.entries()].map(([run_id, rows]) => {
    const cases = [...rows].sort((a, b) => Number(a.case_index) - Number(b.case_index));
    const first = [...rows].sort((a, b) => String(a.at).localeCompare(String(b.at)))[0];
    return {
      run_id, set_id: first.set_id, at: first.at, by: first.by, branch: first.branch || 'main',
      agent_version: first.agent_version, template_version: first.template_version,
      passed: cases.filter((c) => c.pass === 'true').length, total: cases.length,
      ms: cases.reduce((a, c) => a + (Number(c.duration_ms) || 0), 0), cases,
    };
  });
  return runs.sort((a, b) => String(b.at).localeCompare(String(a.at)) || b.run_id.localeCompare(a.run_id));
}

/** Per case, how run `now` differs from run `then`: fixed (fail→pass), broke
 * (pass→fail), changed (same verdict, other answer), same, or new / gone.
 * @param {Run} then @param {Run} now
 * @returns {{ index: string, question: string, change: 'fixed'|'broke'|'changed'|'same'|'new'|'gone', then?: Result, now?: Result }[]} */
export function diffRuns(then, now) {
  const a = new Map(then.cases.map((c) => [c.case_index, c]));
  const b = new Map(now.cases.map((c) => [c.case_index, c]));
  const keys = [...new Set([...a.keys(), ...b.keys()])].sort((x, y) => Number(x) - Number(y));
  return keys.map((k) => {
    const t = a.get(k), n = b.get(k);
    const question = (n ?? t)?.question ?? '';
    if (!t) return { index: k, question, change: 'new', now: n };
    if (!n) return { index: k, question, change: 'gone', then: t };
    const change = t.pass !== n.pass ? (n.pass === 'true' ? 'fixed' : 'broke')
      : (t.answer ?? '').trim() !== (n.answer ?? '').trim() ? 'changed' : 'same';
    return { index: k, question, change, then: t, now: n };
  });
}

/** A run id: sortable by time, unique enough per agent. */
export function newRunId(now = Date.now()) {
  return `r${now.toString(36)}${Math.floor(Math.random() * 1296).toString(36).padStart(2, '0')}`;
}
