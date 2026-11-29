<script lang="ts">
  /// Secure › Security profile — what this agent can reach, what it is bound to,
  /// and its own rules: limits that travel with it when it is copied or sold.
  /// Rules are built as sentences (starters) or written as a policy file
  /// (experts, Advanced); FlowR checks either before it is saved. No Cedar needed.
  import { untrack } from 'svelte';
  import * as YAML from 'yaml';
  import { agentSpaceApi, securityPolicies, orgPolicy, type AgentSecurity } from '$lib/services/api';
  import type { AgentRec } from './agentData';

  // The agent's rules are security: its org's admins and security admins change
  // them (FlowR says so in `policy.can_edit`), not its project's writers.
  let { agent }: { agent: AgentRec; canEdit?: boolean } = $props();
  // Its rules themselves are edited in the rules editor (AgentRules, Security › Rules).

  type Rule = { cannot?: string[]; needs_approval?: string[]; timeout?: string; on?: { tools?: string[]; models?: { not_in?: string[]; in?: string[] } }; reason: string; who?: unknown };
  let prof = $state<AgentSecurity | null>(null);
  let err = $state('');
  /// GOV-4: its policy no longer compiles, so it is stopped until fixed.
  let brokenErr = $state('');
  let busy = $state('');
  const canEdit = $derived(!!prof?.policy.can_edit);

  async function load() {
    err = '';
    const [p, h] = await Promise.all([agentSpaceApi.security(agent.id), securityPolicies.health()]);
    brokenErr = h.ok ? (h.data?.broken ?? []).find((b) => b.kind === 'agent' && b.owner === agent.id)?.errors.join('; ') ?? '' : '';
    if (!p.ok) { err = p.error ?? 'Could not read its profile.'; return; }
    prof = p.data!;
  }
  $effect(() => { agent.id; untrack(() => { void load(); void loadRegistry(); }); });

  // ── Its owner's registry (the org or personal space whose project it is in):
  // the policies it may run under (files with no applies_to), the owner's own
  // roles, and the hosts the owner's enforced egress files allow ──
  let regPolicies = $state<string[]>([]);
  let regRoles = $state<string[]>([]);
  let regHosts = $state<string[]>([]);
  let owner = $state('');
  async function loadRegistry() {
    const a = await orgPolicy.files(`agent:${agent.id}`);
    owner = String((a.data as any)?.owner ?? '');
    regPolicies = []; regRoles = []; regHosts = [];
    if (!owner) return;
    const f = await orgPolicy.files(owner);
    if (!f.ok) return;
    for (const x of f.data?.files ?? []) {
      const y = parseY(x.content);
      if (x.kind === 'policy' && !y.applies_to && y.name) regPolicies.push(`${owner}/${y.name}`);
      else if (x.kind === 'role' && y.name) regRoles.push(`${owner}/${y.name}`);
      else if (x.path.startsWith('egress/') && x.enforced !== false) regHosts.push(...((y.hosts ?? []) as any[]).map(String));
    }
    regHosts = [...new Set(regHosts)];
  }
  const parseY = (t: string): any => { try { return YAML.parse(t) ?? {}; } catch { return {}; } };

  // Only what the engine enforces: app visibility (apps.*) is a console matter, not an agent's limit.
  const rules = $derived<Rule[]>(((prof?.policy as any)?.file?.rules ?? []) as Rule[]);
  const expertCedar = $derived<string | undefined>((prof?.policy as any)?.file?.cedar);

  // ── The file: its rules stay exactly as written (Security › Rules edits them);
  // only the setting changed here is replaced ──
  function fileOf(_rs: Rule[], ceiling: string[] | null = ceilingNow, uses: string[] = usesNow, egress: string[] | null = egressNow, budget: Budget | null = budgetNow, redact: boolean = piiNow): string {
    const base = parseY(prof?.policy.source ?? '');
    const doc: any = Object.keys(base).length ? { ...base } : { kind: 'a3t/policy', name: 'profile', description: `What ${agent.name} may not do, wherever it runs.` };
    const put = (k: string, v: any) => { if (v === null || v === undefined || (Array.isArray(v) && !v.length && k === 'uses')) delete doc[k]; else doc[k] = v; };
    put('role_ceiling', ceiling);
    put('uses', uses);
    put('egress', egress);
    put('budget', budget && Object.keys(budget).length ? budget : null);
    put('pii', redact ? 'redact' : null);
    return YAML.stringify(doc, { lineWidth: 100 });
  }

  async function save(yaml: string, what: string) {
    busy = what; err = '';
    const r = yaml.trim() ? await agentSpaceApi.savePolicy(agent.id, yaml) : await agentSpaceApi.dropPolicy(agent.id);
    busy = '';
    if (!r.ok) { err = r.error ?? 'Not saved.'; return false; }
    // GOV-3: the org wants a second approver; nothing changed yet.
    if ((r.data as any)?.pending) { err = (r.data as any).message ?? 'Held for a second approver.'; return true; }
    await load();
    return true;
  }

  // ── Role ceiling (UI-3): the most authority it carries, whoever runs it ──
  const ceilingNow = $derived<string[] | null>(((prof?.policy as any)?.file?.role_ceiling ?? null) as string[] | null);
  /// The baseline roles and the owner's own: mark the ones it never carries.
  const ROLES = $derived(['Admin', 'Operator', 'Viewer', ...regRoles]);
  const excludedNow = $derived(ceilingNow ? ROLES.filter((r) => !ceilingNow!.includes(r)) : []);
  let editCeiling = $state(false);
  let excl = $state<Record<string, boolean>>({});
  function startCeiling() { excl = Object.fromEntries(ROLES.map((r) => [r, excludedNow.includes(r)])); editCeiling = true; }
  async function saveCeiling(clear = false) {
    const kept = ROLES.filter((r) => !excl[r]);
    // Nothing excluded: no ceiling at all.
    const next = clear || kept.length === ROLES.length ? null : kept;
    const empty = !rules.length && !expertCedar && !next && !usesNow.length && !egressNow && !budgetNow && !piiNow;
    if (await save(empty ? '' : fileOf(rules, next), 'ceiling')) editCeiling = false;
  }

  // ── Org policies it runs under (GOV-6): a policy with no applies_to binds
  // only where it is named, here or in a flow's metadata.a3t.policyRef ──
  const usesNow = $derived<string[]>(((prof?.policy as any)?.file?.uses ?? []) as string[]);
  let editUses = $state(false);
  let pickUse = $state('');
  async function setUses(next: string[]) {
    const empty = !rules.length && !expertCedar && !ceilingNow && !next.length && !egressNow && !budgetNow && !piiNow;
    if (await save(empty ? '' : fileOf(rules, ceilingNow, next), 'uses')) pickUse = '';
  }

  // ── Where it may call out to (RT-1): within its org's egress files ──
  const egressNow = $derived<string[] | null>(((prof?.policy as any)?.file?.egress ?? null) as string[] | null);
  let newHost = $state('');
  let editEgress = $state(false);
  let egOnly = $state(false);
  let egHosts = $state<string[]>([]);
  let egPick = $state<Record<string, boolean>>({});
  function startEgress() {
    egOnly = !!egressNow; egHosts = [...new Set([...(egressNow ?? []), ...regHosts])];
    egPick = Object.fromEntries(egHosts.map((h) => [h, !!egressNow?.includes(h)])); newHost = ''; editEgress = true;
  }
  function addHost() { const h = newHost.trim(); if (!h) return; if (!egHosts.includes(h)) egHosts = [...egHosts, h]; egPick = { ...egPick, [h]: true }; newHost = ''; }
  async function saveEgress() { await setEgress(egOnly ? egHosts.filter((h) => egPick[h]) : null); }
  async function setEgress(next: string[] | null) {
    const empty = !rules.length && !expertCedar && !ceilingNow && !usesNow.length && !next && !budgetNow && !piiNow;
    if (await save(empty ? '' : fileOf(rules, ceilingNow, usesNow, next), 'egress')) { newHost = ''; editEgress = false; }
  }

  // ── Budget (RT-4): over it, it stops until tomorrow (UTC) and an alert is logged ──
  type Budget = { runs_per_day?: number; tokens_per_day?: number; key_calls_per_minute?: number };
  const budgetNow = $derived<Budget | null>(((prof?.policy as any)?.file?.budget ?? null) as Budget | null);
  const usedToday = $derived<{ turns: number; tokens: number } | null>((prof as any)?.budget?.used_today ?? null);
  let bRuns = $state(''); let bTokens = $state(''); let bKey = $state(''); let editBudget = $state(false);
  function startBudget() { bRuns = String(budgetNow?.runs_per_day ?? ''); bTokens = String(budgetNow?.tokens_per_day ?? ''); bKey = String(budgetNow?.key_calls_per_minute ?? ''); editBudget = true; }
  async function saveBudget(clear = false) {
    const n = (v: string) => (v.trim() && Number(v) > 0 ? Math.floor(Number(v)) : undefined);
    const next: Budget | null = clear ? null : Object.fromEntries(Object.entries({ runs_per_day: n(bRuns), tokens_per_day: n(bTokens), key_calls_per_minute: n(bKey) }).filter(([, v]) => v !== undefined)) as Budget;
    const b = next && Object.keys(next).length ? next : null;
    const empty = !rules.length && !expertCedar && !ceilingNow && !usesNow.length && !egressNow && !b && !piiNow;
    if (await save(empty ? '' : fileOf(rules, ceilingNow, usesNow, egressNow, b), 'budget')) editBudget = false;
  }

  // ── Personal data (RT-10): redact what it stores — transcripts, memory ──
  const piiNow = $derived<boolean>(((prof?.policy as any)?.file?.pii ?? '') === 'redact');
  async function setPii(on: boolean) {
    const empty = !rules.length && !expertCedar && !ceilingNow && !usesNow.length && !egressNow && !budgetNow && !on;
    await save(empty ? '' : fileOf(rules, ceilingNow, usesNow, egressNow, budgetNow, on), 'pii');
  }

  const list = (v: any): string[] => Array.isArray(v) ? v.map(String) : v ? [String(v)] : [];
</script>

<section class="agt">
  {#if err}<div class="note bad">{err}</div>{/if}
  {#if brokenErr}<div class="note bad"><b>Its policy no longer compiles</b>, so this agent is stopped everywhere until an org admin or security admin fixes it below: <span class="mono">{brokenErr}</span></div>{/if}
  {#if !prof}<p class="dim">Reading its profile…</p>
  {:else}
    <div class="card">
      <div class="card-head"><h3>1 · What it can reach</h3><span>{prof.version ? `version ${prof.version}` : 'no version yet'} · from its flows</span></div>
      {#if prof.reach}
        <ul class="rows wide">
          <li><span class="lbl">Models</span><span class="val mono">{list(prof.reach.llm).join(', ') || 'none named'}</span><span></span></li>
          <li><span class="lbl">MCP servers</span><span class="val mono">{list(prof.reach.mcp).join(', ') || 'none'}</span><span></span></li>
          <li><span class="lbl">Web hosts</span><span class="val mono">{list(prof.reach.hosts).join(', ') || 'none'}</span><span></span></li>
          <li><span class="lbl">Memory</span><span class="val mono">{list(prof.reach.memory).join(', ') || 'none'}</span><span></span></li>
          <li><span class="lbl">Other flows</span><span class="val mono">{list(prof.reach.subflows).join(', ') || 'none'}</span><span></span></li>
        </ul>
      {:else}<p class="dim">Make a version to see what its flows reach.</p>{/if}
    </div>

    <div class="card">
      <div class="card-head"><h3>2 · What it is bound to</h3><span>model and tools in its Model &amp; tools; the ceiling here</span></div>
      <ul class="rows wide">
        <li><span class="lbl">Model</span><span class="val mono">{list(prof.bound_to.model).join(', ') || 'the platform default'}</span><span></span></li>
        <li><span class="lbl">MCP servers</span><span class="val mono">{list(prof.bound_to.mcp_servers).join(', ') || 'none'}</span><span></span></li>
        <li><span class="lbl">Role ceiling</span><span class="val">{#if ceilingNow && excludedNow.length}<span class="picks"><span class="lead">never acts as</span>{#each excludedNow as r (r)}<span class="pick x">{r}</span>{/each}</span>{:else if ceilingNow}no roles: it can do nothing a role grants{:else}not narrowed: it carries the roles of whoever runs it{/if}</span>
          {#if canEdit}<button class="btn2" onclick={startCeiling}>Change</button>{:else}<span></span>{/if}</li>
        {#if editCeiling}
          <li class="full"><span class="val">
            <span class="picks"><span class="lead">never acts as</span>{#each ROLES as r (r)}<button class="pick" class:x={excl[r]} aria-pressed={!!excl[r]} title={excl[r] ? `${r}: excluded — click to allow` : `${r}: allowed — click to exclude`} onclick={() => (excl = { ...excl, [r]: !excl[r] })}>{excl[r] ? '✕ ' : ''}{r}</button>{/each}</span>
            <span class="dim small">Pick the roles it never acts as, even when someone with that role runs it. Its roles are the caller's, minus these.</span>
            <span class="acts"><button class="btn2 primary" disabled={!!busy} onclick={() => saveCeiling()}>{busy === 'ceiling' ? 'Checking…' : 'Save'}</button>
              {#if ceilingNow}<button class="btn2 quiet" disabled={!!busy} onclick={() => saveCeiling(true)}>Remove the ceiling</button>{/if}
              <button class="btn2 quiet" onclick={() => (editCeiling = false)}>Cancel</button></span></span></li>
        {/if}
        <li><span class="lbl">Runs under</span><span class="val">{#if usesNow.length}<span class="picks">{#each usesNow as u (u)}<span class="pick on">{u}</span>{/each}</span>{:else}no named org policies (those that apply everywhere still do){/if}</span>
          {#if canEdit}<button class="btn2" onclick={() => { editUses = !editUses; pickUse = ''; }}>Change</button>{:else}<span></span>{/if}</li>
        {#if editUses}
          <li class="full"><span class="val">
            {#if usesNow.length}<span class="picks">{#each usesNow as u (u)}<button class="pick" disabled={!!busy} onclick={() => setUses(usesNow.filter((x) => x !== u))} title="Stop running under it">{u} ✕</button>{/each}</span>{/if}
            {#if regPolicies.filter((x) => !usesNow.includes(x)).length}
              <span class="row2"><select bind:value={pickUse} aria-label="Policy"><option value="">Pick one of {owner}'s policies…</option>{#each regPolicies.filter((x) => !usesNow.includes(x)) as x (x)}<option value={x}>{x}</option>{/each}</select>
                <button class="btn2 primary" disabled={!!busy || !pickUse} onclick={() => setUses([...usesNow, pickUse])}>{busy === 'uses' ? 'Checking…' : 'Add'}</button></span>
            {:else}<span class="dim small">{owner ? `${owner} has no policies to run under (policy files with no applies_to, in Security › Files).` : 'Its owner has no policy files.'}</span>{/if}
            <span class="acts"><button class="btn2 quiet" onclick={() => (editUses = false)}>Done</button></span></span></li>
        {/if}
        <li><span class="lbl">Calls out to</span><span class="val">{#if egressNow?.length}<span class="picks">{#each egressNow as h (h)}<span class="pick on">{h}</span>{/each}</span>{:else if egressNow}nowhere{:else}wherever its org allows (never private or cloud-metadata addresses){/if}</span>
          {#if canEdit}<button class="btn2" onclick={startEgress}>Change</button>{:else}<span></span>{/if}</li>
        {#if editEgress}
          <li class="full"><span class="val">
            <span class="picks"><button class="pick" class:on={!egOnly} aria-pressed={!egOnly} onclick={() => (egOnly = false)}>Wherever {owner || 'its org'} allows</button>
              <button class="pick" class:on={egOnly} aria-pressed={egOnly} onclick={() => (egOnly = true)}>Only these hosts</button></span>
            {#if egOnly}
              <span class="picks">{#each egHosts as h (h)}<button class="pick" class:on={egPick[h]} aria-pressed={!!egPick[h]} onclick={() => (egPick = { ...egPick, [h]: !egPick[h] })}>{egPick[h] ? '✓ ' : ''}{h}</button>{/each}</span>
              <span class="row2"><input class="mono" bind:value={newHost} placeholder="another host: api.example.com or *.example.com" onkeydown={(e) => { if (e.key === 'Enter') addHost(); }} />
                <button class="btn2" disabled={!/^(\*\.)?[a-z0-9.-]+$/i.test(newHost.trim())} onclick={addHost}>Add host</button></span>
            {/if}
            <span class="acts"><button class="btn2 primary" disabled={!!busy || (egOnly && !egHosts.some((h) => egPick[h]))} onclick={saveEgress}>{busy === 'egress' ? 'Checking…' : 'Save'}</button>
              <button class="btn2 quiet" onclick={() => (editEgress = false)}>Cancel</button></span></span></li>
        {/if}
        <li><span class="lbl">Budget</span><span class="val">{budgetNow ? [budgetNow.runs_per_day ? `${budgetNow.runs_per_day} turns a day` : '', budgetNow.tokens_per_day ? `${budgetNow.tokens_per_day.toLocaleString()} model tokens a day` : '', budgetNow.key_calls_per_minute ? `${budgetNow.key_calls_per_minute} calls a minute per key` : ''].filter(Boolean).join(' · ') : 'none set'}{usedToday ? ` — today: ${usedToday.turns} turns, ${usedToday.tokens.toLocaleString()} tokens` : ''}</span>
          {#if canEdit}<button class="btn2" onclick={startBudget}>Change</button>{:else}<span></span>{/if}</li>
        {#if editBudget}
          <li class="full"><span class="val">
            <input class="num" type="number" min="1" bind:value={bRuns} placeholder="turns a day" />
            <input class="num" type="number" min="1" bind:value={bTokens} placeholder="model tokens a day" />
            <input class="num" type="number" min="1" bind:value={bKey} placeholder="calls a minute per key" />
            <span class="acts"><button class="btn2 primary" disabled={!!busy} onclick={() => saveBudget()}>{busy === 'budget' ? 'Checking…' : 'Save budget'}</button>
              {#if budgetNow}<button class="btn2 quiet" disabled={!!busy} onclick={() => saveBudget(true)}>No budget</button>{/if}
              <button class="btn2 quiet" onclick={() => (editBudget = false)}>Cancel</button></span></span></li>
        {/if}
        <li><span class="lbl">Personal data</span><span class="val">{piiNow ? 'Redacted from what it stores: transcripts, memory, its memory tools' : 'Stored as said (the decision log is redacted either way)'}</span>
          {#if canEdit}<button class="btn2" disabled={!!busy} onclick={() => setPii(!piiNow)}>{busy === 'pii' ? 'Checking…' : piiNow ? 'Store as said' : 'Redact'}</button>{:else}<span></span>{/if}</li>
        <li><span class="lbl">Tools it may call</span><span class="val">{Array.isArray(prof.bound_to.enabled_tools) ? (prof.bound_to.enabled_tools.length ? prof.bound_to.enabled_tools.join(', ') : 'none') : 'any its servers offer'}</span><span></span></li>
      </ul>
    </div>

    {#if !canEdit}<p class="dim">Only the org's admins and security admins, or the owner of its personal project, change these rules.</p>{/if}

    <p class="dim">{prof.note}</p>
  {/if}
</section>

<style>
  .picks { display: flex; flex-wrap: wrap; gap: 6px; justify-content: flex-start; }
  span.pick { cursor: default; }
  .pick { display: inline-flex; align-items: center; height: 28px; padding: 0 11px; border-radius: 999px; border: 1px solid var(--border); background: var(--bg-surface); font: 12.5px var(--font-sans); color: var(--text-1); cursor: pointer; }
  .pick.x { color: var(--err, #b42318); border-color: color-mix(in srgb, var(--err, #b42318) 40%, var(--border)); background: color-mix(in srgb, var(--err, #b42318) 7%, transparent); }
  .pick.on { border-color: var(--ok, #1a7158); color: var(--ok, #1a7158); background: color-mix(in srgb, var(--ok, #1a7158) 8%, transparent); }
  .picks { width: 100%; }
  li.full > .val { grid-column: 1 / -1; display: flex; flex-direction: column; align-items: flex-start; gap: 8px; }
  .lead { font-size: 12.5px; color: var(--text-3); align-self: center; margin-right: 2px; }
  .row2 { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
  .row2 { width: 100%; }
  .row2 select, .row2 input { flex: 1 1 220px; min-width: 0; height: 32px; padding: 0 10px; border: 1px solid var(--border); border-radius: 8px; background: var(--bg-surface); font: 13px var(--font-sans); }
  .small { font-size: 12px; }
</style>
