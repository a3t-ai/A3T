<script lang="ts">
  /// Tests — saved questions with what the answer must be, run against the agent
  /// as it is now (its current version) or on one of its memory branches, pass or
  /// fail per case, and two runs compared case by case. a3t/flow_a3t_agent_tests:
  /// the sets and results are platform rows; each case is a real turn of the agent
  /// (a3t/tmpl_a3t_agent, a fresh conversation), checked by call: a3t:expect.
  import { untrack } from 'svelte';
  import { agentTool, execFlow, type MemoryBranch } from '$lib/services/api';
  import { getSession } from '$lib/stores/auth';
  import { ago } from './agentData';
  import { groupRuns, diffRuns, newRunId } from './testRuns.js';

  type Kind = 'exact' | 'contains' | 'json_schema' | 'rubric';
  type Case = { question: string; kind: Kind; value?: string | string[]; schema?: unknown };
  type TestSet = { id: string; name: string; cases: Case[]; updated_by: string; updated_at: string };
  type Draft = { set_id?: string; name: string; cases: { question: string; kind: Kind; text: string }[] };

  let { agent, branches, version, canEdit }: {
    agent: { id: string; name: string };
    /// Its memory branches: a run can go on one of them.
    branches: MemoryBranch[] | null;
    /// Its current version, as shown (runs record the one they ran as).
    version: string | null;
    canEdit: boolean;
  } = $props();

  const KINDS: { id: Kind; label: string; hint: string }[] = [
    { id: 'contains', label: 'contains', hint: 'Text the answer must contain (case ignored). Several: one per line, all must be there.' },
    { id: 'exact', label: 'exact', hint: 'The whole answer, exactly (spaces around it ignored).' },
    { id: 'json_schema', label: 'JSON schema', hint: 'A JSON Schema the answer\'s JSON must match.' },
    { id: 'rubric', label: 'rubric (judged)', hint: 'What a passing answer does; the agent\'s model judges the answer against it.' },
  ];

  const who = () => ({ org_id: getSession()?.user?.org_id ?? 'org-default', user_id: getSession()?.user?.id ?? '' });
  async function tool<T>(name: string, args: Record<string, unknown>): Promise<{ ok: boolean; data?: T; error?: string }> {
    const r = await agentTool('agent_a3t_agents', `tool_a3t_agent_test_${name}`, { ...who(), id: agent.id, ...args });
    return r.ok ? { ok: true, data: r.data as T } : { ok: false, error: r.error };
  }

  let sets = $state<TestSet[] | null>(null);
  let results = $state<any[]>([]);
  let picked = $state('');
  let err = $state('');
  let msg = $state('');
  async function load(id: string) {
    sets = null; results = []; err = '';
    const [s, r] = await Promise.all([tool<{ sets: TestSet[] }>('sets', {}), tool<{ results: any[] }>('runs', {})]);
    if (agent.id !== id) return;
    if (!s.ok) { err = s.error ?? 'Its test sets could not be read.'; sets = []; return; }
    sets = s.data?.sets ?? [];
    results = r.ok ? r.data?.results ?? [] : [];
    if (!sets.some((x) => x.id === picked)) picked = sets[0]?.id ?? '';
  }
  $effect(() => { const id = agent.id; untrack(() => { picked = ''; draft = null; load(id); }); });

  const current = $derived(sets?.find((s) => s.id === picked) ?? null);
  const runs = $derived(groupRuns(results.filter((r) => r.set_id === picked)));

  // ── editing a set ──
  let draft = $state<Draft | null>(null);
  const caseText = (c: Case) => c.kind === 'json_schema' ? JSON.stringify(c.schema ?? {}, null, 2) : Array.isArray(c.value) ? c.value.join('\n') : String(c.value ?? '');
  function edit(s: TestSet | null) {
    msg = ''; err = '';
    draft = s ? { set_id: s.id, name: s.name, cases: s.cases.map((c) => ({ question: c.question, kind: c.kind, text: caseText(c) })) }
      : { name: '', cases: [{ question: '', kind: 'contains', text: '' }] };
  }
  /// A draft case as stored, or why it can't be.
  function toCase(c: Draft['cases'][number]): Case | string {
    if (!c.question.trim()) return 'Every case needs a question.';
    if (c.kind === 'json_schema') {
      try { const schema = JSON.parse(c.text); if (!schema || typeof schema !== 'object' || Array.isArray(schema)) return 'A JSON schema is an object.'; return { question: c.question.trim(), kind: c.kind, schema }; }
      catch { return `The schema of "${c.question.slice(0, 40)}" is not JSON.`; }
    }
    if (!c.text.trim()) return `"${c.question.slice(0, 40)}" needs what to check.`;
    if (c.kind === 'contains') {
      const parts = c.text.split('\n').map((x) => x.trim()).filter(Boolean);
      return { question: c.question.trim(), kind: c.kind, value: parts.length > 1 ? parts : parts[0] };
    }
    return { question: c.question.trim(), kind: c.kind, value: c.text };
  }
  let busy = $state('');
  async function save() {
    if (!draft) return;
    const cases = draft.cases.map(toCase);
    const bad = cases.find((c) => typeof c === 'string');
    if (!draft.name.trim()) { err = 'Name the test set.'; return; }
    if (bad) { err = bad as string; return; }
    busy = 'save'; err = '';
    const r = await tool<{ set: TestSet }>('save_set', { ...(draft.set_id ? { set_id: draft.set_id } : {}), name: draft.name.trim(), cases });
    busy = '';
    if (!r.ok) { err = r.error ?? 'Not saved.'; return; }
    picked = r.data?.set?.id ?? picked; draft = null; msg = 'Saved.';
    await load(agent.id);
  }
  async function remove() {
    if (!current) return;
    busy = 'delete'; err = '';
    const r = await tool('delete_set', { set_id: current.id });
    busy = '';
    if (!r.ok) { err = r.error ?? 'Not deleted.'; return; }
    draft = null; picked = ''; msg = 'Deleted; its past results stay.';
    await load(agent.id);
  }

  // ── running a set ──
  let target = $state('main');
  let progress = $state<{ run: string; done: number; total: number } | null>(null);
  async function run() {
    const set = current;
    if (!set) return;
    const run_id = newRunId();
    const branch = target === 'main' ? undefined : target;
    err = ''; msg = '';
    progress = { run: run_id, done: 0, total: set.cases.length };
    shown = run_id; against = '';
    for (let i = 0; i < set.cases.length; i++) {
      // One case per call: each is a whole turn of the agent, and a set can take minutes.
      const r = await execFlow('flow_a3t_agent_tests', 'a3t',
        { action: 'run_case', ...who(), id: agent.id, set_id: set.id, run_id, index: i, ...(branch ? { branch } : {}) },
        { silent: true, maxPolls: 240, pollInterval: 1000, memoryBranch: branch });
      if (r.ok && r.data?.result) results = [...results, r.data.result];
      else err = `Case ${i + 1}: ${r.error ?? 'it did not run'}`;
      progress = { run: run_id, done: i + 1, total: set.cases.length };
    }
    progress = null;
  }

  // ── a run, and two compared ──
  let shown = $state('');
  let against = $state('');
  const shownRun = $derived(runs.find((r) => r.run_id === shown) ?? runs[0] ?? null);
  const againstRun = $derived(runs.find((r) => r.run_id === against) ?? null);
  const diff = $derived(shownRun && againstRun ? diffRuns(againstRun, shownRun) : null);
  const runLabel = (r: { agent_version: string; branch: string; at: string }) =>
    `${r.agent_version ? `v${r.agent_version}` : 'no version'} · ${r.branch} · ${ago(r.at)}`;
  const CHANGE: Record<string, string> = { fixed: 'fixed', broke: 'broke', changed: 'answer changed', same: 'same', new: 'new case', gone: 'not in this run' };
</script>

<div class="card">
  <div class="card-head"><h3>Tests</h3><span>saved questions with what the answer must be, run against it now or on a branch</span><span class="grow"></span>
    {#if canEdit && !draft}<button class="btn2" onclick={() => edit(null)}>New test set</button>{/if}</div>

  {#if sets === null}<p class="dim">Reading its test sets…</p>
  {:else if !sets.length && !draft}<p class="dim">No test sets yet. A test set is a list of questions, each with a check: text it must contain, the exact answer, a JSON schema its answer must match, or a rubric its model judges by.</p>
  {:else if sets.length && !draft}
    <div class="chips">
      {#each sets as s (s.id)}<button class:on={s.id === picked} onclick={() => { picked = s.id; shown = ''; against = ''; }}>{s.name} <span class="count">{s.cases.length}</span></button>{/each}
    </div>
  {/if}

  {#if draft}
    <div class="form">
      <label>Name<input type="text" bind:value={draft.name} placeholder="Order questions" /></label>
      {#each draft.cases as c, i (i)}
        <div class="case">
          <div class="row between"><b class="mono">Case {i + 1}</b>
            {#if draft.cases.length > 1}<button class="link" onclick={() => draft && (draft.cases = draft.cases.filter((_, j) => j !== i))}>Remove</button>{/if}</div>
          <label>Question<textarea rows="2" bind:value={c.question} placeholder="Where is order ORD-1042?"></textarea></label>
          <label>Check
            <select bind:value={c.kind}>{#each KINDS as k (k.id)}<option value={k.id}>{k.label}</option>{/each}</select>
            <small>{KINDS.find((k) => k.id === c.kind)?.hint}</small>
          </label>
          <label>{c.kind === 'json_schema' ? 'Schema' : c.kind === 'rubric' ? 'Rubric' : 'Expected'}
            <textarea rows={c.kind === 'json_schema' ? 5 : 2} class:mono={c.kind === 'json_schema'} bind:value={c.text}
              placeholder={c.kind === 'json_schema' ? '{"type": "object", "required": ["status"]}' : c.kind === 'rubric' ? 'Names the order, says when it ships, is polite' : 'shipped'}></textarea></label>
        </div>
      {/each}
      <div class="acts">
        <button class="btn2" onclick={() => draft && (draft.cases = [...draft.cases, { question: '', kind: 'contains', text: '' }])}>Add a case</button>
        <span class="grow"></span>
        <button class="btn2 primary" disabled={!!busy} onclick={save}>{busy === 'save' ? 'Saving…' : 'Save'}</button>
        <button class="btn2 quiet" onclick={() => (draft = null)}>Cancel</button>
      </div>
    </div>
  {:else if current}
    <div class="row">
      <select class="pick-target" bind:value={target} aria-label="Run it against">
        <option value="main">as it is now{version ? ` (v${version})` : ''}</option>
        {#each branches ?? [] as b (b.name)}<option value={b.name}>on branch {b.name}</option>{/each}
      </select>
      <button class="btn2 primary" disabled={!canEdit || !!progress} onclick={run}>{progress ? `Running ${progress.done}/${progress.total}…` : `Run ${current.cases.length} case${current.cases.length === 1 ? '' : 's'}`}</button>
      {#if canEdit}<button class="btn2" disabled={!!progress} onclick={() => edit(current)}>Edit</button>
        <button class="btn2 quiet" disabled={!!busy || !!progress} onclick={remove}>{busy === 'delete' ? '…' : 'Delete'}</button>{/if}
    </div>
    <p class="dim">Each case is a real turn in a new conversation. {target === 'main' ? 'It remembers test turns like any other; run on a branch to keep them off its memory.' : 'What it remembers stays on the branch.'}</p>
  {/if}
  {#if err}<p class="err">{err}</p>{/if}
  {#if msg}<p class="ok">{msg}</p>{/if}

  {#if current && !draft && runs.length}
    <h4>Runs <span class="count">{runs.length}</span></h4>
    <table class="tbl">
      <thead><tr><th>Result</th><th>Version</th><th>Branch</th><th>Time</th><th>By</th><th>When</th></tr></thead>
      <tbody>{#each runs as r (r.run_id)}
        <tr class:on={shownRun?.run_id === r.run_id}>
          <td><button class="link" onclick={() => { shown = r.run_id; if (against === r.run_id) against = ''; }}><span class="dot" class:ok={r.passed === r.total} class:err={r.passed < r.total}></span> <b>{r.passed}/{r.total}</b> passed</button></td>
          <td class="mono">{r.agent_version ? `v${r.agent_version}` : '—'}</td><td class="mono">{r.branch}</td>
          <td class="mono">{(r.ms / 1000).toFixed(1)} s</td><td class="mono">{r.by}</td><td class="when">{ago(r.at)}</td>
        </tr>{/each}</tbody>
    </table>

    {#if shownRun}
      <div class="row">
        <b>{runLabel(shownRun)}</b><span class="grow"></span>
        {#if runs.length > 1}
          <select bind:value={against} aria-label="Compare with">
            <option value="">compare with…</option>
            {#each runs.filter((r) => r.run_id !== shownRun.run_id) as r (r.run_id)}<option value={r.run_id}>{runLabel(r)} — {r.passed}/{r.total}</option>{/each}
          </select>
        {/if}
      </div>
      {#if diff && againstRun}
        <table class="tbl">
          <thead><tr><th>Case</th><th>Change</th><th>Then ({againstRun.agent_version ? `v${againstRun.agent_version}` : '—'} · {againstRun.branch})</th><th>Now</th></tr></thead>
          <tbody>{#each diff as d (d.index)}
            <tr><td>{d.question}</td><td class="chg {d.change}">{CHANGE[d.change]}</td>
              <td>{#if d.then}<span class:bad={d.then.pass !== 'true'}>{d.then.pass === 'true' ? 'pass' : 'fail'}</span> <span class="ans">{d.then.answer}</span>{:else}—{/if}</td>
              <td>{#if d.now}<span class:bad={d.now.pass !== 'true'}>{d.now.pass === 'true' ? 'pass' : 'fail'}</span> <span class="ans">{d.now.answer}</span>{:else}—{/if}</td></tr>{/each}</tbody>
        </table>
      {:else}
        <table class="tbl">
          <thead><tr><th>Case</th><th>Check</th><th>Result</th><th>Answer</th></tr></thead>
          <tbody>{#each shownRun.cases as c (c.id)}
            <tr><td>{c.question}</td><td class="mono">{c.kind}</td>
              <td><b class:bad={c.pass !== 'true'} class:good={c.pass === 'true'}>{c.pass === 'true' ? 'pass' : 'fail'}</b><span class="why">{c.why}</span></td>
              <td><span class="ans">{c.answer || '—'}</span><span class="meta">{(Number(c.duration_ms) / 1000).toFixed(1)} s{c.tokens && c.tokens !== '0' ? ` · ${c.tokens} tokens` : ''}{c.output_check ? ` · output ${c.output_check}` : ''}</span></td></tr>{/each}</tbody>
        </table>
      {/if}
    {/if}
  {/if}
</div>

<style>
  .case { display: flex; flex-direction: column; gap: 8px; padding: 10px 12px; border: 1px solid var(--border); border-radius: 8px; background: var(--bg-subtle); }
  .pick-target { flex: 1 1 220px; width: auto; }
  tr.on td { background: var(--bg-subtle); }
  .when { white-space: nowrap; color: var(--text-4); width: 1%; }
  .bad { color: var(--err); }
  .good { color: var(--ok, #1a7158); }
  .why, .meta { display: block; font-size: 11.5px; color: var(--text-3); margin-top: 2px; }
  .ans { display: block; max-height: 7.5em; overflow: auto; white-space: pre-wrap; overflow-wrap: anywhere; font-size: 12px; }
  .chg { white-space: nowrap; font-weight: 500; }
  .chg.broke { color: var(--err); }
  .chg.fixed { color: var(--ok, #1a7158); }
  .chg.same, .chg.gone { color: var(--text-4); }
</style>
