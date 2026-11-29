<script lang="ts">
  /// Rules, Changes, Settings and Files — one view of what is allowed, attached
  /// at any level (.ai/POLICY_LEVELS.md): an org, a personal space, a project
  /// (its owner's rules, filtered to it), an agent (its own rules and what it
  /// inherits), or the platform (the compiled baseline, read only). Every level
  /// uses the same rule editor; the server says what the caller may change.
  import { untrack, type Snippet } from 'svelte';
  import * as YAML from 'yaml';
  import { draftPolicy, checkDraft, POLICY_AGENT, type PolicyDraft } from './policyAgent';
  import RulesList from './rules/RulesList.svelte';
  import RuleEditor from './rules/RuleEditor.svelte';
  import GovernSettings from './rules/GovernSettings.svelte';
  import PropertiesTree from '$lib/components/shared/PropertiesTree.svelte';
  import WizardHead from '$lib/components/shared/WizardHead.svelte';
  import { POLICY_STARTERS, type PolicyDir } from '$lib/studio-ui';
  import { openInStudio } from '$lib/stores/panels.svelte.ts';
  import { isInfosec } from '$lib/stores/auth';
  import { orgPolicy, securityPolicies, securityCatalogue, idp, audit as auditApi, type PolicyBroken, type PolicyChange, type ReplayResult, type AuditVerify, type OrgPolicyFiles, type OrgSettings, type OrgGovernance, type CatalogueEntry } from '$lib/services/api';

  type Level = 'org' | 'personal' | 'project' | 'agent' | 'platform';
  let { owner, level, ownerLabel = '', project = '', agent = null, orgId = '', canEdit: canEditProp = false, icon = 'PO', name, meta, tab = $bindable('rules'), platformCedar = '', settingsExtra, startNew = false }: {
    /// The owner's key: an org slug, a personal handle, or agent:<id> ('' for the platform).
    owner: string; level: Level; ownerLabel?: string;
    /// A project's rules are its owner's, opened filtered to it; new rules apply to it.
    project?: string;
    /// An agent's own rules (owner is agent:<id>).
    agent?: string | null;
    /// The org's id (its decision log), for an org or an org's project.
    orgId?: string;
    /// Used until the server says (files.can_edit).
    canEdit?: boolean;
    icon?: string; name: string; meta: string; tab?: string;
    /// The platform's compiled baseline (level platform).
    platformCedar?: string;
    /// More for Settings (an agent: what it is bound to).
    settingsExtra?: Snippet;
    /// Open on a new rule.
    startNew?: boolean;
  } = $props();

  const who_ = $derived(ownerLabel || owner);
  const studioKey = $derived(agent ? `agent:${agent}` : `org:${owner}`);
  let files = $state<OrgPolicyFiles | null>(null);
  let filesErr = $state('');
  let msg = $state(''); let msgOk = $state(false);
  let busy = $state('');
  const say = (t: string, ok = false) => { msg = t; msgOk = ok; };
  const canEdit = $derived(level !== 'platform' && ((files as any)?.can_edit ?? canEditProp));
  /// Files as a set (switched on and off, new files): an org or a personal space.
  const fileOps = $derived(canEdit && !agent);
  /// The org's own settings: its second approver, how long its log is kept.
  const orgOps = $derived(canEdit && !!orgId && !agent);

  let loadedFor = '';
  $effect(() => { const k = `${owner}|${project}|${level}`; untrack(() => { if (k !== loadedFor) { loadedFor = k; void load(); } }); });
  async function load() {
    msg = ''; files = null; filesErr = ''; ruleTarget = startNew ? null : undefined; changes = []; settings = null;
    if (level === 'platform') return;
    const [f, hl] = await Promise.all([orgPolicy.files(owner), securityPolicies.health()]);
    files = f.ok ? f.data ?? null : null; filesErr = f.ok ? '' : (f.error ?? `HTTP ${f.status}`);
    healthAll = hl.ok ? hl.data?.broken ?? [] : [];
    pickFrom(files);
  }
  // GOV-4: rules that no longer compile (their projects are closed).
  let healthAll = $state<PolicyBroken[]>([]);
  const broken = $derived(healthAll.find((b) => (b.kind === 'org' && (b.owner === owner || (!!orgId && b.owner === orgId))) || (b.kind === 'agent' && !!agent && b.owner === agent)) ?? null);

  async function reloadFiles() {
    const f = await orgPolicy.files(owner);
    files = f.ok ? f.data ?? null : files; filesErr = f.ok ? '' : (f.error ?? `HTTP ${f.status}`);
    pickFrom(files);
  }

  // ── New file: a working example of its kind, saved (it must pass the check), then opened in Studio ──
  let openFile = $state('');
  let nDir = $state<PolicyDir>('policies');
  let nName = $state('');
  let nProject = $state('');
  async function newFile() {
    const nm = nName.trim();
    if (!/^[A-Za-z0-9_-]{1,80}$/.test(nm)) { say('Name it with letters, digits, - and _.'); return; }
    const path = `${nDir}/${nm}.yaml`;
    if (files?.files.some((f) => f.path === path)) { say(`${path} already exists.`); return; }
    let text = POLICY_STARTERS[nDir](nm, owner);
    if (nDir === 'access') {
      if (!nProject) { say('Pick the project it gives access to.'); return; }
      text = text.replace(`project: ${owner}-<project>`, `project: ${nProject}`).replace(/^users:\n  someone@example.com: Viewer\n/m, '');
    }
    busy = 'new';
    const r = await orgPolicy.save(owner, path, text);
    busy = '';
    if (!r.ok) { const errs = ((r as any).detail?.errors ?? []) as string[]; say(`Not created: ${r.error ?? `HTTP ${r.status}`}${errs.length ? ` (${errs.join('; ')})` : ''}`); return; }
    nName = '';
    await reloadFiles();
    openInStudio('policy', studioKey, path);
  }
  const openFileInStudio = (path: string) => openInStudio('policy', studioKey, path);

  // Which files are enforced: ticked here, applied together.
  let picked = $state<Record<string, boolean>>({});
  let stopName = $state('');
  let enforceErrors = $state<string[]>([]);
  function pickFrom(f: OrgPolicyFiles | null) {
    picked = Object.fromEntries((f?.files ?? []).map((x) => [x.path, x.enforced !== false]));
    stopName = ''; enforceErrors = [];
  }
  const turningOff = $derived((files?.files ?? []).filter((f) => f.enforced !== false && !picked[f.path]).map((f) => f.path));
  const turningOn = $derived((files?.files ?? []).filter((f) => f.enforced === false && picked[f.path]).map((f) => f.path));
  const enforcedNow = $derived((files?.files ?? []).filter((f) => f.enforced !== false).length);
  const pickAll = (on: boolean) => { picked = Object.fromEntries((files?.files ?? []).map((x) => [x.path, on])); };
  async function applyEnforced() {
    if (turningOff.length && stopName.trim() !== owner) return;
    busy = 'files'; enforceErrors = [];
    const want = (files?.files ?? []).filter((f) => picked[f.path]).map((f) => f.path);
    const r = await orgPolicy.setEnforced(owner, want);
    busy = '';
    if (!r.ok) { enforceErrors = ((r as any).detail?.errors ?? []) as string[]; say(`Not changed: ${r.error ?? `HTTP ${r.status}`}.`); return; }
    if (r.data?.pending) { say(r.data.message ?? 'Held for a second approver.', true); await loadChanges(); return; }
    say(`${want.length} of ${files?.files.length ?? 0} file${files?.files.length === 1 ? '' : 's'} enforced.`, true);
    await reloadFiles();
  }
  const KIND_LABEL: Record<string, string> = { policy: 'rule', role: 'role', access: 'access' };
  const when = (s: string) => { const t = Date.parse(s); return Number.isFinite(t) ? new Date(t).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : '—'; };
  const savedVersion = (v: string) => (/^v\d+$/.test(v) ? v : 'imported');

  const STEPS = [
    { id: 'rules', label: 'Rules', icon: '<path d="M3 4h10M3 8h10M3 12h6"/>', hint: 'Every rule, one row each: open one to read, try or change it, or add a new one' },
    { id: 'test', label: 'Test', icon: '<polygon points="4,2 13,8 4,14"/>', hint: 'A dry run: what would be decided for this request, with these rules as they are' },
    { id: 'decisions', label: 'Decisions', icon: '<rect x="2" y="1" width="12" height="14" rx="1.5"/><path d="M5 5h6M5 8h6M5 11h3"/>', hint: 'What was refused or asked for approval here recently' },
    { id: 'changes', label: 'Changes', icon: '<circle cx="5" cy="8" r="2"/><circle cx="11" cy="8" r="2"/><path d="M7 8h2"/>', hint: 'A second approver for changes, the changes waiting for one, and what was decided' },
    { id: 'settings', label: 'Settings', icon: '<circle cx="8" cy="8" r="2.2"/><path d="M8 1.5v2M8 12.5v2M1.5 8h2M12.5 8h2M3.4 3.4l1.4 1.4M11.2 11.2l1.4 1.4M3.4 12.6l1.4-1.4M11.2 4.8l1.4-1.4"/>', hint: 'Who may change these rules, and who approves a change' },
    { id: 'files', label: 'Files', icon: '<path d="M4 1.5h5l3 3v10H4z"/><path d="M9 1.5v3h3M6 8h4M6 10.5h4"/>', hint: 'The rules as files: each save a version, edit in Studio' },
  ];
  $effect(() => { if (!STEPS.some((x) => x.id === tab)) tab = 'rules'; });

  // ── Shadow mode and replay (GOV-2) ──
  let replays = $state<Record<string, ReplayResult>>({});
  async function toggleShadow(path: string, on: boolean) {
    busy = `sh:${path}`; const r = await orgPolicy.setShadow(owner, path, on); busy = '';
    if (!r.ok) { say(`Not changed: ${((r as any).detail?.errors ?? [r.error]).join('; ')}`); return; }
    say(on ? `${path} runs in shadow mode: what it would refuse goes to the decision log (Shadow), nothing is refused.` : `${path} is off.`, true);
    await reloadFiles();
  }
  async function replayFile(path: string, switchOn: boolean) {
    busy = `rp:${path}`;
    const r = await orgPolicy.replay(owner, switchOn ? { switch_on: [path] } : { removed: [path] });
    busy = '';
    if (!r.ok) { say(`Replay failed: ${((r as any).detail?.errors ?? [r.error]).join('; ')}`); return; }
    replays = { ...replays, [path]: r.data! };
  }

  // ── Describe a rule (GOV-1) ──
  let pDesc = $state('');
  let pBusy = $state(false);
  let pErr = $state('');
  let pDraft = $state<PolicyDraft | null>(null);
  let pReplay = $state<ReplayResult | null>(null);
  let pAbort: AbortController | null = null;
  async function askPolicy() {
    pBusy = true; pErr = ''; pDraft = null; pReplay = null; pAbort = new AbortController();
    const r = await draftPolicy(owner, pDesc.trim(), { projects: project ? [project] : files?.projects ?? [], files: (files?.files ?? []).map((f) => f.path), roles: ruleRoles }, pAbort.signal);
    pBusy = false;
    if (!r.ok) { pErr = r.error; return; }
    pDraft = r.draft;
  }
  async function recheck() {
    if (!pDraft) return;
    busy = 'pchk'; const errors = await checkDraft(owner, pDraft.files); busy = '';
    pDraft = { ...pDraft, ok: errors.length === 0, errors };
  }
  async function replayDraft() {
    if (!pDraft) return;
    busy = 'prp';
    const r = await orgPolicy.replay(owner, { files: pDraft.files.map((f) => ({ path: f.path, content: f.yaml })) });
    busy = '';
    if (!r.ok) { pErr = ((r as any).detail?.errors ?? [r.error]).join('; '); return; }
    pReplay = r.data!;
  }
  async function saveDraft() {
    if (!pDraft) return;
    busy = 'psave'; pErr = '';
    const saved: string[] = [], held: string[] = [];
    for (const f of pDraft.files) {
      const r = await orgPolicy.save(owner, f.path, f.yaml);
      if (!r.ok) { busy = ''; pErr = `${f.path}: ${((r as any).detail?.errors ?? [r.error]).join('; ')}`; await reloadFiles(); return; }
      ((r.data as any)?.pending ? held : saved).push(f.path);
    }
    busy = '';
    say([saved.length ? `Saved ${saved.join(', ')}.` : '', held.length ? `Held for a second approver: ${held.join(', ')}.` : ''].filter(Boolean).join(' '), true);
    pDraft = null; pDesc = ''; pReplay = null;
    await reloadFiles();
  }

  // ── Changes: a second approver (GOV-3) ──
  let fourEyes = $state(false);
  let changes = $state<PolicyChange[]>([]);
  let changeNote = $state<Record<string, string>>({});
  let changeErr = $state<Record<string, string[]>>({});
  let settings = $state<OrgSettings | null>(null);
  let keepDays = $state(0);
  let keepPick = $state(0);
  let hold = $state(false);
  async function loadChanges() {
    if (level === 'platform') return;
    const [r, k, st] = await Promise.all([orgPolicy.changes(owner), orgId && !agent ? orgPolicy.retention(owner) : Promise.resolve(null), orgPolicy.settings(owner)]);
    if (r.ok) { fourEyes = !!r.data?.four_eyes; changes = r.data?.changes ?? []; }
    if (st.ok) settings = st.data ?? null;
    if (k?.ok) { keepDays = k.data?.retention_days ?? 0; hold = !!k.data?.legal_hold; keepPick = keepDays; }
  }
  let checked = $state<AuditVerify | null>(null);
  async function checkLog() {
    if (!orgId) return;
    busy = 'verify'; const r = await auditApi.verify(orgId, 30); busy = '';
    if (!r.ok) { say(`Not checked: ${r.error ?? `HTTP ${r.status}`}.`); return; }
    checked = r.data!;
  }
  async function saveRetention(body: { retention_days?: number; legal_hold?: boolean }) {
    busy = 'ret'; const r = await orgPolicy.setRetention(owner, body); busy = '';
    if (!r.ok) { say(`Not changed: ${r.error ?? `HTTP ${r.status}`}.`); return; }
    say(r.data?.pending ? (r.data.message ?? 'Held for a second approver.') : 'Saved.', true);
    await loadChanges();
  }
  $effect(() => { if ((tab === 'changes' || tab === 'settings' || tab === 'rules') && files) untrack(() => void loadChanges()); });
  async function saveGovernance(g: Partial<OrgGovernance>) {
    busy = 'gov'; const r = await orgPolicy.setGovernance(owner, g); busy = '';
    if (!r.ok) { say(`Not changed: ${r.error ?? `HTTP ${r.status}`}.`); return; }
    say('Saved: it applies at once.', true);
    await loadChanges();
  }
  async function toggleFourEyes() {
    busy = 'four'; const r = await orgPolicy.setFourEyes(owner, !fourEyes); busy = '';
    if (!r.ok) { say(`Not changed: ${r.error ?? `HTTP ${r.status}`}.`); return; }
    say(r.data?.pending ? (r.data.message ?? 'Held for a second approver.') : `The second approver is ${!fourEyes ? 'on' : 'off'}.`, true);
    await loadChanges();
  }
  async function decideChange(c: PolicyChange, yes: boolean) {
    busy = c.id; changeErr = { ...changeErr, [c.id]: [] };
    const r = yes ? await orgPolicy.approve(owner, c.id, changeNote[c.id] ?? '') : await orgPolicy.reject(owner, c.id, changeNote[c.id] ?? '');
    busy = '';
    if (!r.ok) { changeErr = { ...changeErr, [c.id]: ((r as any).detail?.errors ?? [r.error ?? `HTTP ${r.status}`]) as string[] }; return; }
    say(yes ? `Approved and applied: ${c.summary}.` : `Rejected: ${c.summary}.`, true);
    await Promise.all([loadChanges(), reloadFiles()]);
  }
  const pendingChanges = $derived(changes.filter((c) => c.status === 'pending'));

  // ── Rules (one row per rule) and the rule editor ──
  let ruleTarget = $state<{ path: string; index: number } | null | undefined>(undefined);
  let catalogue = $state<CatalogueEntry[]>([]);
  const perms = $derived(catalogue.map((p) => ({ id: p.id, label: p.label })));
  $effect(() => { if (tab === 'rules' && !catalogue.length) untrack(() => void securityCatalogue().then((c) => { if (c.ok) catalogue = c.data?.permissions ?? []; })); });
  $effect(() => { if (tab !== 'rules') untrack(() => (ruleTarget = undefined)); });
  const parse = (t: string): any => { try { return YAML.parse(t) ?? {}; } catch { return {}; } };
  const ruleRoles = $derived(['Admin', 'Operator', 'Viewer', ...(files?.files ?? []).filter((f) => f.kind === 'role').map((f) => String(parse(f.content)?.name ?? '')).filter(Boolean)]);
  async function ruleSaved(m: string) { ruleTarget = undefined; say(m, true); await reloadFiles(); }
  const projectsOf = $derived(files?.projects ?? []);

  // ── Test: a dry run against what is live (InfoSec: the server decides who may) ──
  const infosec = isInfosec();
  const ACTIONS = ['mcp:call', 'tool:invoke', 'resource:create', 'resource:update', 'resource:delete', 'llm:call', 'flow:start', 'flow:deploy'];
  const RES_TYPES = ['Tool', 'Resource', 'Llm', 'Flow', 'Runtime'];
  // A3T roles a realm role carries (as the server canonicalizes them at sign-in).
  const CANON: Record<string, string[]> = {
    superadmin: ['SuperAdmin', 'SecurityAdmin', 'Admin', 'Operator', 'Viewer'], securityadmin: ['SecurityAdmin'],
    admin: ['Admin', 'Operator', 'Viewer'], operator: ['Admin', 'Operator', 'Viewer'], developer: ['Admin', 'Operator', 'Viewer'], viewer: ['Viewer'],
  };
  let users = $state<any[]>([]);
  async function loadUsers() { if (users.length) return; const u = await idp.users(); users = u.ok ? (u.data?.users ?? []) : []; }
  let tUser = $state(''); let tAction = $state('mcp:call'); let tType = $state('Tool'); let tId = $state('list_flows');
  // svelte-ignore state_referenced_locally
  let tProject = $state(project);
  let testRes = $state<any>(null);
  async function runTest() {
    busy = 'test'; testRes = null;
    if (!tUser) { busy = ''; testRes = { error: 'Pick a person.' }; return; }
    const who = await idp.getUser(tUser);
    if (!who.ok) { busy = ''; testRes = { error: who.error ?? 'Could not read that person.' }; return; }
    const roles = [...new Set(((who.data?.roles ?? []) as string[]).flatMap((r) => CANON[r.toLowerCase()] ?? []))];
    // An agent's rules: decided as that agent, acting for the person picked.
    const principal = agent ? { kind: 'agent', agent_id: agent, on_behalf_of: tUser, roles } : { kind: 'human', user_id: tUser, roles };
    const ns = tProject || undefined;
    const r = await securityPolicies.test({ principal, action: tAction, resource: { type: tType, id: tId, ...(ns ? { attributes: { namespace: ns } } : {}) }, include_registry: true });
    busy = ''; testRes = r.ok ? r.data : { error: r.error ?? `HTTP ${r.status}` };
  }

  // ── Decisions: what was refused or asked here ──
  let decisions = $state<any[] | null>(null);
  $effect(() => { if (tab === 'decisions' && decisions === null) untrack(async () => {
    const since_ms = Date.now() - 30 * 864e5;
    const q = agent ? [{ agent }] : project ? [{ project }] : level === 'platform' ? [{}] : orgId ? [{ org: owner }] : (files?.projects ?? []).map((p) => ({ project: p }));
    const got: any[] = [];
    for (const f of q) for (const decision of ['deny', 'ask']) {
      const r = await auditApi.query({ ...f, decision, since_ms, limit: 300 });
      if (r.ok) got.push(...(r.data?.records ?? []));
    }
    decisions = got.filter((d) => level !== 'platform' || (d.policy_ids ?? []).some((x: string) => x.startsWith('baseline')))
      .sort((a, b) => (b.ts_ms ?? 0) - (a.ts_ms ?? 0));
  }); });
  const whenMs = (ms: number) => (ms ? new Date(ms).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : '—');

  // ── The platform: its compiled baseline, statement by statement ──
  const baseRows = $derived.by(() => {
    if (level !== 'platform') return [];
    const out: { id: string; effect: string; reason: string; text: string }[] = [];
    for (const chunk of platformCedar.split(/\n(?=@id\()/)) {
      const id = chunk.match(/@id\(\s*"([^"]+)"\s*\)/)?.[1];
      if (!id) continue;
      out.push({ id, effect: /\bforbid\s*\(/.test(chunk) ? 'forbid' : 'permit', reason: chunk.match(/@reason\(\s*"([^"]*)"\s*\)/)?.[1] ?? '', text: chunk.trim() });
    }
    return out;
  });
  let openBase = $state('');
</script>

<div class="panel-layout">
  <PropertiesTree {icon} color="#5530a8" {name} {meta} nodes={[]} steps={STEPS} activeNode={tab} onselect={(id) => (tab = id)} />
  <div class="panel-col"><div class="panel-content"><div class="pf">
    <WizardHead step={STEPS.find((s) => s.id === tab)} />
    <section class="agt">
    {#if msg}<div class="note" class:bad={!msgOk} class:okn={msgOk}>{msg}</div>{/if}
    {#if broken}<div class="note bad"><b>These rules no longer compile</b> (since {new Date(broken.since).toLocaleString()}), so {broken.closed.join(', ') || 'nothing'} refuses every call until they are fixed.
      <ul>{#each broken.errors as e (e)}<li class="mono">{e}</li>{/each}</ul></div>{/if}

    {#if tab === 'test'}
      {@render test()}
    {:else if tab === 'decisions'}
      {@render recent()}
    {:else if level === 'platform'}
      {@render platform()}
    {:else if filesErr && !files}<div class="note bad">{filesErr}</div>
    {:else if !files}<p class="dim">Reading {who_}'s rules…</p>
    {:else if tab === 'rules'}
      {#if ruleTarget === undefined}
        <RulesList org={owner} {files} projects={projectsOf} {perms} {canEdit} ownerLabel={who_} {agent} {project} onopen={(t) => (ruleTarget = t)} />
      {:else}
        {#key ruleTarget ? `${ruleTarget.path}#${ruleTarget.index}` : 'new'}
          <RuleEditor org={owner} {files} projects={projectsOf} roles={ruleRoles} {perms} {canEdit} ownerLabel={who_} {agent} target={ruleTarget} seed={project && !agent ? { projects: [project] } : null} timezone={settings?.governance.timezone ?? null} onclose={() => (ruleTarget = undefined)} onsaved={ruleSaved} />
        {/key}
      {/if}
    {:else if tab === 'settings'}
      {#if settingsExtra}{@render settingsExtra()}{/if}
      {#if orgId && !agent}
        <GovernSettings org={owner} {settings} busy={busy === 'four' || busy === 'gov' ? busy : ''} onFourEyes={toggleFourEyes} onSave={saveGovernance} />
      {:else}
        <div class="card">
          <div class="card-head"><h3>Who changes these rules</h3><span>{canEdit ? 'you can' : 'read only for you'}</span></div>
          <p class="dim">{agent
            ? `The admins and security admins of the agent's org, the owner of its personal project, and the platform's SuperAdmin and SecurityAdmin. If its org has a second approver, a change waits for one (Changes).`
            : `A personal space: its owner and the platform's SuperAdmin and SecurityAdmin. There is no second approver: a save applies at once.`}</p>
        </div>
      {/if}
    {:else if tab === 'files'}
        {#if filesErr && !files}<div class="note bad">{filesErr}</div>{/if}
        <div class="card">
          <div class="card-head"><h3>1 · What they are</h3><span>files kept in A3T, every save a version</span></div>
          <p class="dim">{#if agent}{who_}'s own rules (one file that travels with it when it is copied or sold) and, read only, what it inherits from the agents above it.{:else}Rules (<span class="mono">policies/</span>), roles (<span class="mono">roles/</span>) and who holds which role on its projects (<span class="mono">access/</span>), as YAML files. Open one to edit it in Studio: it's checked against the org's other files as you type, and a save that would break them is refused.{/if}</p>
          {#if fileOps}
            <div class="uf">
              <select class="tin" bind:value={nDir} aria-label="Kind of file"><option value="policies">Rule (policies/)</option><option value="roles">Role (roles/)</option><option value="access">Access (access/)</option><option value="egress">Calls out (egress/)</option></select>
              <input class="tin grow mono" bind:value={nName} placeholder={nDir === 'policies' ? 'no-external-models' : nDir === 'roles' ? 'support-lead' : nDir === 'egress' ? 'allowed-hosts' : 'support-team'} aria-label="File name" onkeydown={(e) => { if (e.key === 'Enter') newFile(); }} />
              {#if nDir === 'access'}<select class="tin" bind:value={nProject} aria-label="Project"><option value="">Project…</option>{#each files?.projects ?? [] as p}<option value={p}>{p}</option>{/each}</select>{/if}
              <button class="btn2 primary" disabled={!!busy || !nName.trim()} onclick={newFile}>{busy === 'new' ? 'Creating…' : 'New file'}</button>
            </div>
            <p class="dim small">It starts as a working example of its kind and opens in Studio.</p>
          {/if}
        </div>
        {#if fileOps}
          <div class="card">
            <div class="card-head"><h3>Describe a rule</h3><span>{POLICY_AGENT} writes it; you check and save it</span></div>
            <label class="fld full">The rule, in words<textarea rows="3" bind:value={pDesc} placeholder="Operators in acme-web may not delete flows. Agents need a person's OK before merging a pull request."></textarea></label>
            <div class="acts"><button class="btn2 primary" disabled={pBusy || pDesc.trim().length < 8} onclick={askPolicy}>{pBusy ? 'Writing and checking…' : 'Write it'}</button>{#if pBusy}<button class="btn2 quiet" onclick={() => pAbort?.abort()}>Stop</button>{/if}</div>
            {#if pErr}<div class="note bad">{pErr}</div>{/if}
            {#if pDraft}
              {#if pDraft.assumptions.length}<p class="dim">Assumed: {pDraft.assumptions.join('; ')}.</p>{/if}
              {#each pDraft.files as f, i (i)}
                <p class="dim">{f.explanation}</p>
                <label class="fld">File<input class="mono" bind:value={f.path} /></label>
                <textarea class="cedar" rows="10" spellcheck="false" bind:value={f.yaml}></textarea>
              {/each}
              {#if pDraft.ok}<div class="note okn">✓ {pDraft.files.length === 1 ? 'It works' : `The ${pDraft.files.length} files work`} with {who_}'s other files{pDraft.tries > 1 ? ` (asked again ${pDraft.tries - 1}×: the first ${pDraft.tries === 2 ? 'draft' : 'drafts'} didn't check)` : ''}. Nothing is enforced until you save.</div>
              {:else}<div class="note bad">It still doesn't check after {pDraft.tries} tries: {pDraft.errors.join('; ')}. Fix it here (Check again) or describe the rule differently.</div>{/if}
              {#if pReplay}<div class="note">{pReplay.replayed} decisions of the last {pReplay.days} days replayed: <b>{pReplay.flipped} would change</b>.
                {#if pReplay.flips.length}<ul>{#each pReplay.flips.slice(0, 15) as x (x.ts_ms + x.resource)}<li class="mono">{x.before} → {x.after} · {x.principal}{x.on_behalf_of ? ` for ${x.on_behalf_of}` : ''} · {x.action} {x.resource}</li>{/each}</ul>{/if}</div>{/if}
              <div class="acts">
                <button class="btn2" disabled={!!busy || pBusy} onclick={recheck}>Check again</button>
                <button class="btn2" disabled={!!busy || pBusy} onclick={replayDraft}>{busy === 'prp' ? 'Replaying…' : 'Replay the last 7 days'}</button>
                <button class="btn2 primary" disabled={!!busy || pBusy || !pDraft.ok} onclick={saveDraft}>{busy === 'psave' ? 'Saving…' : pDraft.files.length === 1 ? 'Save it' : `Save the ${pDraft.files.length} files`}</button>
                <button class="btn2 quiet" onclick={() => { pDraft = null; pReplay = null; }}>Discard</button>
              </div>
            {/if}
          </div>
        {/if}
        <div class="card">
          <div class="card-head"><h3>2 · Files</h3><span>{!files ? '' : agent ? `its own file${files.files.length > 1 ? ` and ${files.files.length - 1} inherited` : ''} · always on` : `${enforcedNow} of ${files.files.length} enforced · for ${files.projects.length} project${files.projects.length === 1 ? '' : 's'}`}</span><span class="grow"></span>{#if files?.files.length}<button class="btn2" onclick={() => openInStudio('policy', studioKey, files!.files[0].path)}>Open in Studio</button>{/if}</div>
          {#if files?.files.length}
            {#if fileOps}<div class="acts"><button class="btn2 quiet" disabled={!!busy} onclick={() => pickAll(true)}>Enforce all</button><button class="btn2 quiet" disabled={!!busy} onclick={() => pickAll(false)}>Enforce none</button></div>{/if}
            <ul class="olist">
              {#each files.files as f (f.path)}
                <li class="frow" class:off={!picked[f.path]}>
                  <label class="fpick">{#if !agent}<input type="checkbox" bind:checked={picked[f.path]} disabled={!fileOps || !!busy} aria-label="Enforce {f.path}" />{/if}</label>
                  <button class="link mono" onclick={() => openFileInStudio(f.path)} title="Edit in Studio">{f.path}</button>
                  <span class="fkind"><button class="lnk2" onclick={() => (openFile = openFile === f.path ? '' : f.path)} aria-expanded={openFile === f.path}>{openFile === f.path ? 'hide' : 'show'}</button> · {KIND_LABEL[f.kind] ?? f.kind} · <span class="mono">{savedVersion(f.version)}</span></span>
                  <span class="fstate" class:on={f.enforced !== false}>{f.enforced !== false ? 'enforced' : (f as any).shadow ? 'shadow' : 'off'}</span>
                  {#if openFile === f.path}<pre class="fsrc">{f.content}</pre>{/if}
                  {#if fileOps}<span class="facts">
                    {#if f.enforced === false && f.kind === 'policy'}<button class="lnk2" disabled={!!busy} onclick={() => toggleShadow(f.path, !(f as any).shadow)}>{(f as any).shadow ? 'stop shadow' : 'run in shadow'}</button> · {/if}
                    <button class="lnk2" disabled={!!busy} onclick={() => replayFile(f.path, f.enforced === false)}>{busy === `rp:${f.path}` ? 'replaying…' : f.enforced === false ? 'replay switching it on' : 'replay without it'}</button></span>{/if}
                  {#if replays[f.path]}{@const rp = replays[f.path]}
                    <div class="note">{rp.replayed} decisions of the last {rp.days} days replayed: <b>{rp.flipped} would change</b>{rp.skipped ? ` (${rp.skipped} events skipped)` : ''}.
                      {#if rp.flips.length}<ul>{#each rp.flips.slice(0, 20) as x (x.ts_ms + x.resource)}<li class="mono">{x.before} → {x.after} · {x.principal}{x.on_behalf_of ? ` for ${x.on_behalf_of}` : ''} · {x.action} {x.resource}{x.project ? ` · ${x.project}` : ''}</li>{/each}</ul>{/if}</div>
                  {/if}</li>
              {/each}
            </ul>
            {#if enforceErrors.length}<div class="note bad">Those files don't work on their own: {enforceErrors.join('; ')}</div>{/if}
            {#if fileOps && (turningOff.length || turningOn.length)}
              <div class="stop">
                <p class="dim small">{[turningOn.length ? `turns on ${turningOn.length}` : '', turningOff.length ? `turns off ${turningOff.length}` : ''].filter(Boolean).join(', ')}.
                  {#if turningOff.length}A file switched off stops applying at once; it stays here, and stays off when the repo is read again, until you switch it back on.{/if}</p>
                <div class="uf">
                  {#if turningOff.length}<input class="tin grow" type="text" bind:value={stopName} placeholder="Type {owner} to switch them off" aria-label="Type the name to confirm" />{/if}
                  <button class="btn2 {turningOff.length ? 'danger' : 'primary'}" disabled={!!busy || (turningOff.length > 0 && stopName.trim() !== owner)} onclick={applyEnforced}>{busy === 'files' ? 'Applying…' : turningOff.length ? `Switch off ${turningOff.length}${turningOn.length ? ` and on ${turningOn.length}` : ''}` : `Enforce ${turningOn.length}`}</button>
                  <button class="btn2 quiet" disabled={!!busy} onclick={() => pickFrom(files)}>Undo</button>
                </div>
              </div>
            {/if}
          {:else}<p class="empty">No files yet: only the platform's rules apply.</p>{/if}
        </div>
    {:else}
        {#if !orgId || agent}
        <div class="card">
          <div class="card-head"><h3>1 · Second approver</h3><span>{agent ? (fourEyes ? "on in its org: a change waits for another admin" : "off in its org: a change applies at once") : 'none in a personal space: a save applies at once'}</span></div>
          <p class="dim">{agent ? "A change to an agent's own rules follows its org's second approver (the org's Changes)." : 'A personal space has one owner, so nothing waits for a second person. In an org, its security admins can require one.'}</p>
        </div>
        {:else}
        <div class="card">
          <div class="card-head"><h3>1 · Second approver</h3><span>{fourEyes ? 'on: every change waits for another admin' : 'off: a change applies at once'}</span><span class="grow"></span>
            {#if orgOps}<button class="btn2" disabled={busy === 'four'} onclick={toggleFourEyes}>{fourEyes ? 'Turn off…' : 'Turn on'}</button>{/if}</div>
          <p class="dim">With it on, a save, removal or switch of {who_}'s policy files, and a change to one of its agents' own rules, is checked and then waits here until another of its admins or security admins approves it. Nobody approves their own change. Turning it off is a change too.</p>
        </div>
        <div class="card">
          <div class="card-head"><h3>Decision log</h3><span>{hold ? 'on legal hold: nothing is purged' : keepDays ? `kept ${keepDays} days` : 'kept forever'}</span></div>
          <p class="dim">How long {who_}'s decisions are kept in its log. Once a day older ones are forgotten (ADB keeps their history), unless the org is on legal hold. Shortening it, or lifting a hold, needs the second approver when it is on.</p>
          {#if orgOps}
            <div class="acts">
              <select bind:value={keepPick} aria-label="Keep decisions for"><option value={0}>Forever</option><option value={90}>90 days</option><option value={365}>1 year</option><option value={730}>2 years</option><option value={2555}>7 years</option></select>
              <button class="btn2" disabled={busy === 'ret' || keepPick === keepDays} onclick={() => saveRetention({ retention_days: keepPick })}>Save</button>
              <button class="btn2" class:danger={hold} disabled={busy === 'ret'} onclick={() => saveRetention({ legal_hold: !hold })}>{hold ? 'Lift the legal hold' : 'Put on legal hold'}</button>
            </div>
          {/if}
          <div class="acts"><button class="btn2" disabled={busy === 'verify'} onclick={checkLog}>{busy === 'verify' ? 'Checking…' : 'Check its log (last 30 days)'}</button></div>
          {#if checked}
            <div class="note" class:bad={!checked.ok} class:okn={checked.ok}>
              {checked.ok ? '✓ Intact' : '✕ Not intact'}: {checked.records} decisions on {checked.chains} chain{checked.chains === 1 ? '' : 's'}{checked.unchained ? ` (${checked.unchained} from before chaining)` : ''}; {checked.anchors_checked} anchor{checked.anchors_checked === 1 ? '' : 's'} matched.
              {#if checked.gaps.length}<br />Gaps: {checked.gaps.map((g) => `${g.chain} ${g.after}→${g.before}`).join('; ')}{/if}
              {#if checked.edits.length}<br />Edited: {checked.edits.map((e) => `${e.chain} #${e.seq}`).join('; ')}{/if}
              {#if checked.broken_links.length}<br />Broken links: {checked.broken_links.length}{/if}
              {#if checked.anchor_mismatch.length}<br />Anchors that don't match: {checked.anchor_mismatch.length}{/if}
            </div>
          {/if}
        </div>
        {/if}
        <div class="card">
          <div class="card-head"><h3>2 · Waiting</h3><span>{pendingChanges.length}</span></div>
          {#if !pendingChanges.length}<p class="dim">Nothing waiting.</p>
          {:else}
            {#each pendingChanges as c (c.id)}
              <div class="review">
                <p><b>{c.summary}</b> · {c.by} · {when(c.at)}</p>
                {#if c.target === 'file' && c.op === 'save'}<pre class="mono cedar">{c.payload?.content ?? ''}</pre>{/if}
                {#if c.target === 'agent' && c.op === 'save'}<pre class="mono cedar">{c.payload?.policy ?? ''}</pre>{/if}
                {#if c.target === 'file' && c.op === 'enforce'}<p class="dim">Enforced after it: {(c.payload?.enforced ?? []).join(', ') || 'none'}</p>{/if}
                {#if (changeErr[c.id] ?? []).length}<ul class="note bad">{#each changeErr[c.id] as e (e)}<li>{e}</li>{/each}</ul>{/if}
                {#if c.can_decide}
                  <label class="fld full">Note <small>kept with the decision</small><input bind:value={changeNote[c.id]} maxlength="500" /></label>
                  <div class="acts"><button class="btn2 primary" disabled={!!busy} onclick={() => decideChange(c, true)}>{busy === c.id ? 'Applying…' : 'Approve and apply'}</button>
                    <button class="btn2 danger" disabled={!!busy} onclick={() => decideChange(c, false)}>Reject</button></div>
                {:else}<div class="acts"><span class="dim">Yours: another admin approves it.</span><button class="btn2 quiet" disabled={!!busy} onclick={() => decideChange(c, false)}>Withdraw</button></div>{/if}
              </div>
            {/each}
          {/if}
        </div>
        {#if changes.length > pendingChanges.length}
          <div class="card">
            <div class="card-head"><h3>3 · Decided</h3><span>latest first</span></div>
            <ul class="rows wide">
              {#each changes.filter((c) => c.status !== 'pending') as c (c.id)}
                <li><span class="lbl">{c.status}</span><span class="val">{c.summary} · by {c.by} · {c.status} by {c.decided_by} {when(c.decided_at ?? '')}{c.note ? ` · ${c.note}` : ''}</span><span></span></li>
              {/each}
            </ul>
          </div>
        {/if}
    {/if}
    </section>
  </div></div></div>
</div>

{#snippet test()}
  <div class="card">
    <div class="card-head"><h3>1 · The request</h3><span>{agent ? `${who_}, acting for someone` : 'who, doing what, to what'}</span></div>
    {#if !infosec}<p class="dim">Trying a decision is for SuperAdmin and SecurityAdmin; the decisions themselves are under Decisions.</p>
    {:else}
      <div class="fields">
        <label class="fld">{agent ? 'Acting for' : 'As'}<select bind:value={tUser} onfocus={loadUsers}><option value="">Pick a person…</option>{#each users as u (u.id)}<option value={u.id}>{u.email ?? u.username}</option>{/each}</select></label>
        <label class="fld">Action<select bind:value={tAction}>{#each ACTIONS as a (a)}<option>{a}</option>{/each}</select></label>
        <label class="fld">Resource type<select bind:value={tType}>{#each RES_TYPES as r (r)}<option>{r}</option>{/each}</select></label>
        <label class="fld">Resource<input class="mono" bind:value={tId} placeholder="list_flows" /></label>
        {#if !agent}<label class="fld">In project<select bind:value={tProject}><option value="">—</option>{#each files?.projects ?? [] as p (p)}<option value={p}>{p}</option>{/each}</select></label>{/if}
      </div>
      <div class="acts"><button class="btn2 primary" disabled={!!busy} onclick={runTest}>{busy === 'test' ? 'Deciding…' : 'Decide'}</button></div>
    {/if}
  </div>
  {#if testRes}
    <div class="card">
      <div class="card-head"><h3>2 · Decision</h3><span>nothing ran; nothing was recorded</span></div>
      {#if testRes.error}<div class="note bad">{testRes.error}</div>
      {:else}
        {@const d = String(testRes.decision ?? testRes.result ?? '').toLowerCase()}
        <div class="verdict {d.startsWith('allow') ? 'ok' : d.startsWith('ask') ? 'ask' : 'no'}">{d.startsWith('allow') ? 'Allowed' : d.startsWith('ask') ? 'Asks for approval' : 'Denied'}</div>
        <ul class="rows">
          {#if testRes.reason}<li><span class="lbl">Why</span><span class="val">{testRes.reason}</span><span></span></li>{/if}
          {#if (testRes.policy_ids ?? []).length}<li><span class="lbl">Decided by</span><span class="val mono">{testRes.policy_ids.join(', ')}</span><span></span></li>{/if}
        </ul>
      {/if}
    </div>
  {/if}
{/snippet}

{#snippet recent()}
  <div class="card">
    <div class="card-head"><h3>Refused or asked</h3><span>last 30 days{agent ? ` · ${who_}'s calls` : project ? ` · in ${project}` : ''}</span></div>
    {#if decisions === null}<p class="dim">Reading the log…</p>
    {:else if decisions.length}
      <ul class="tl">{#each decisions.slice(0, 100) as d, i (i)}<li class="ev" class:err={d.decision === 'deny'}><span class="ic">{d.decision === 'deny' ? '✕' : '?'}</span>
        <div><div class="t">{d.principal_id}{d.on_behalf_of ? ` for ${d.on_behalf_of}` : ''} · <span class="mono">{d.action}</span> {d.resource_type} <span class="mono">{d.resource_id}</span></div>{#if d.reason}<div class="m">{d.reason}</div>{/if}</div><time>{whenMs(d.ts_ms)}</time></li>{/each}</ul>
    {:else}<p class="empty">Nothing refused or asked here in the last 30 days.</p>{/if}
  </div>
{/snippet}

{#snippet platform()}
  {#if tab === 'rules'}
    <div class="card">
      <div class="card-head"><h3>The baseline</h3><span>{baseRows.length} statements, compiled into every runtime · read only</span></div>
      <ul class="olist">
        {#each baseRows as b (b.id)}
          <li><button class="brow" onclick={() => (openBase = openBase === b.id ? '' : b.id)}>
            <span class="st" class:forbid={b.effect === 'forbid'}>{b.effect}</span><span class="say">{b.reason || `Permits ${b.id.replace(/^baseline\//, '').replace(/-/g, ' ')}`}</span><span class="mono small dim">{b.id}</span></button>
            {#if openBase === b.id}<pre class="fsrc">{b.text}</pre>{/if}</li>
        {/each}
      </ul>
    </div>
  {:else if tab === 'files'}
    <div class="card">
      <div class="card-head"><h3>baseline.cedar</h3><span>ships with each release · read only</span></div>
      <pre class="fsrc tall">{platformCedar}</pre>
    </div>
  {:else if tab === 'changes'}
    <div class="card"><div class="card-head"><h3>Changes</h3><span>with each release</span></div>
      <p class="dim">The baseline changes only with a new A3T release; nothing here waits for approval. Org, project and agent rules are changed at their own level.</p></div>
  {:else}
    <div class="card"><div class="card-head"><h3>Who changes these rules</h3><span>nobody here</span></div>
      <p class="dim">The baseline is deny-by-default: it permits what each platform role may do, and every other level's rules only restrict it. A forbid always beats a permit.</p></div>
  {/if}
{/snippet}

<style>
  .panel-layout { display: grid; grid-template-columns: 280px 1fr; height: 100%; }
  .panel-col { display: flex; flex-direction: column; min-height: 0; min-width: 0; height: 100%; }
  .panel-content { overflow-y: auto; flex: 1; min-height: 0; }
  .pf { padding: 24px 32px; max-width: var(--detail-w); box-sizing: border-box; }
  @container details (max-width: 560px) { .pf { padding: 16px 14px; } }
  .tin { height: 34px; padding: 0 10px; border: 1px solid var(--border); border-radius: 8px; background: var(--bg-surface); font: 13px var(--font-sans); min-width: 0; }
  .note.okn { background: color-mix(in srgb, var(--ok, #1a7158) 10%, transparent); color: var(--ok, #1a7158); }
  .uf { display: flex; flex-wrap: wrap; gap: 8px; }
  .uf .grow { flex: 1 1 220px; width: auto !important; }
  .uf select { flex: 0 1 170px; width: auto !important; min-width: 0; }
  .small { font-size: 12.5px; margin: 0; }
  .link { border: 0; background: none; padding: 0; color: var(--accent, #5530a8); cursor: pointer; font: inherit; text-align: left; }
  .fsrc { flex: 1 1 100%; margin: 6px 0 0; padding: 10px 12px; border-radius: 8px; background: #111214; color: #f4f4f5; font: 12px/1.55 var(--font-mono); white-space: pre-wrap; overflow-x: auto; max-height: 360px; }
  /* Own lists, not the shared .rows grid (its label column and narrow-width
     reordering are for label/value rows). */
  .olist { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; }
  .olist > li { padding: 10px 0; border-top: 1px solid var(--divider, var(--border)); }
  .olist > li:first-child { border-top: 0; }
  .frow { display: grid; grid-template-columns: 22px minmax(0, 1fr) auto 64px; align-items: center; gap: 10px; }
  .frow .link { overflow-wrap: anywhere; }
  .frow .facts { grid-column: 2 / -1; font-size: 12px; color: var(--text-3); }
  .frow > .note { grid-column: 1 / -1; }
  .lnk2 { border: 0; background: none; padding: 0; color: var(--accent, #5530a8); cursor: pointer; font: inherit; }
  .fkind { font-size: 12.5px; color: var(--text-3); white-space: nowrap; }
  .frow.off .link, .frow.off .fkind { opacity: 0.55; }
  .frow .fsrc { grid-column: 1 / -1; }
  .fpick input { width: 16px; height: 16px; margin: 0; }
  .fstate { font-size: 11.5px; color: var(--text-4); text-align: right; }
  .fstate.on { color: var(--ok, #1a7158); }
  .stop { display: flex; flex-direction: column; gap: 8px; padding-top: 10px; border-top: 1px solid var(--border); }
  @container details (max-width: 560px) {
    .frow { grid-template-columns: 22px minmax(0, 1fr) 56px; }
    .frow .fkind { grid-column: 2 / -1; grid-row: 2; }
  }
  .brow { display: grid; grid-template-columns: 64px minmax(0, 1fr) auto; gap: 10px; align-items: baseline; width: 100%; border: 0; background: none; padding: 0; text-align: left; font: inherit; color: inherit; cursor: pointer; }
  .brow .say { color: var(--text-1); }
  .st { font: 500 11px var(--font-sans); border-radius: 999px; padding: 2px 9px; background: color-mix(in srgb, var(--ok, #1a7158) 13%, transparent); color: var(--ok, #1a7158); text-align: center; }
  .st.forbid { background: color-mix(in srgb, #b42318 12%, transparent); color: #b42318; }
  .fsrc.tall { max-height: 70vh; }
  .verdict { align-self: flex-start; padding: 6px 14px; border-radius: 8px; font: 600 15px var(--font-sans); }
  .verdict.ok { background: color-mix(in srgb, var(--ok, #1a7158) 14%, transparent); color: var(--ok, #1a7158); }
  .verdict.no { background: color-mix(in srgb, var(--err) 12%, transparent); color: var(--err); }
  .verdict.ask { background: var(--warn-bg, #fbf0e0); color: var(--warn, #b45309); }
  @container details (max-width: 560px) { .brow { grid-template-columns: 64px minmax(0, 1fr); } .brow .mono { display: none; } }
</style>
