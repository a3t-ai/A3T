<script lang="ts">
  /// Security › an org: its identity and its policy files, in one place.
  ///   Overview — the org at a glance, and who looks after what;
  ///   Members — its people and groups, the role each holds in it, and who
  ///     else reaches its projects and how (its admins change roles);
  ///   Single sign-on — its own identity provider, domains and SCIM;
  ///   Policy files — its roles, rules and access, kept as files in A3T (edited in Studio).
  /// Its admins change members and sign-in; its security admins read them. Both
  /// manage the policy files (the org's security). SuperAdmin does everything;
  /// SecurityAdmin reads members and sign-in and manages policy files. The
  /// server checks every one of these; this page only offers what will work.
  import { untrack } from 'svelte';
  import { roles, roleLabel } from '$lib/core/auth/roles.svelte.ts';
  import AccessReviews from './AccessReviews.svelte';
  import PolicyView from './PolicyView.svelte';
  import RoleEditor from './rules/RoleEditor.svelte';
  import * as YAML from 'yaml';
  import PropertiesTree from '$lib/components/shared/PropertiesTree.svelte';
  import WizardHead from '$lib/components/shared/WizardHead.svelte';
  import { openInStudio } from '$lib/stores/panels.svelte.ts';
  import { orgsApi, orgPolicy, securityPolicies, securityCatalogue, type PolicyBroken, loadDirectory, people as peopleApi, type OrgInfo, type OrgRole, type OrgIdp, type DirectoryUser, type AuditPeople, type OrgPolicyFiles, type CatalogueEntry } from '$lib/services/api';
  import { isInfosec } from '$lib/stores/auth';
  import { API_BASE } from '$lib/config';
  import { loadProjects } from '$lib/stores/context.svelte.ts';
  import { bumpItems } from '$lib/stores/apps.svelte.ts';

  /// `project`: open Members filtered to who reaches that project.
  /// `section`: identity (who people are: sign-in, members, roles and groups)
  /// or policy (what is allowed: the org's policy files). Two pages, one org.
  let { org: handle, section = 'identity', project = '', tab = $bindable('overview') }: { org: string; section?: 'identity' | 'policy'; project?: string; tab?: string } = $props();

  const ROLES: OrgRole[] = ['member', 'admin', 'securityadmin'];
  // Names from the role table (ID-1).
  const ROLE_LABEL: Record<string, string> = $derived(Object.fromEntries(['member', 'admin', 'securityadmin'].map((r) => [r, roleLabel('org', r)])));
  const CAP_LABEL: Record<string, string> = $derived({
    ...Object.fromEntries(roles('project').map((r) => [r.id, r.label])),
    'org-admin': roleLabel('org', 'admin', 'Org admin'), 'org-securityadmin': roleLabel('org', 'securityadmin', 'Org security admin'),
    'org-member': roleLabel('org', 'member', 'Org member'), superadmin: 'SuperAdmin', exposed: 'Shared with them',
  });
  const ACCESS_WORD: Record<string, string> = { write: 'builds and changes', run: 'runs', read: 'reads' };

  let org = $state<OrgInfo | null>(null);
  let aud = $state<AuditPeople | null>(null);
  let files = $state<OrgPolicyFiles | null>(null);
  let err = $state('');
  let audErr = $state('');
  let filesErr = $state('');
  let msg = $state(''); let msgOk = $state(false);
  let busy = $state('');
  let directory = $state<DirectoryUser[]>([]);

  const infosec = isInfosec();
  // Members and sign-in: the org's admins and security admins, and InfoSec —
  // admins not when the org lets only its security admins change identity.
  const canAdmin = $derived(!!(org?.can_identity ?? org?.can_admin));
  // Policy files are the org's security: its admins and security admins, and InfoSec.
  const managesFiles = $derived(infosec || org?.my_role === 'admin' || org?.my_role === 'securityadmin');
  const say = (t: string, ok = false) => { msg = t; msgOk = ok; };

  let loadedFor = '';
  $effect(() => {
    const h = handle; const p = project;
    untrack(() => { if (h !== loadedFor) { loadedFor = h; void load(p); } else { fProject = p; fCap = ''; } });
  });

  async function load(p = '') {
    err = ''; msg = ''; org = null; aud = null; files = null; openRow = ''; fQ = ''; fProject = p; fCap = ''; fRole = '';
    const h = handle;
    const [o, a, f, hl] = await Promise.all([orgsApi.list(), peopleApi.audit(h), orgPolicy.files(h), securityPolicies.health()]);
    if (h !== handle) return;
    healthAll = hl.ok ? hl.data?.broken ?? [] : [];
    const found = (o.ok ? o.data?.orgs ?? [] : []).find((x: OrgInfo) => x.handle === h) ?? null;
    if (!found || !found.can_audit) { err = o.ok ? `No org ${h} whose security you look after.` : (o.error ?? 'Organisations could not be read.'); return; }
    org = found;
    aud = a.ok ? a.data ?? null : null; audErr = a.ok ? '' : (a.error ?? `HTTP ${a.status}`);
    files = f.ok ? f.data ?? null : null; filesErr = f.ok ? '' : (f.error ?? `HTTP ${f.status}`);
    if ((found.can_identity ?? found.can_admin) && !directory.length) directory = await loadDirectory();
  }
  // GOV-4: this org's files that no longer compile (its projects are closed).
  let healthAll = $state<PolicyBroken[]>([]);
  const broken = $derived(healthAll.find((b) => b.kind === 'org' && org && (b.owner === org.id || b.owner === org.handle)) ?? null);

  async function refreshOrg() {
    const o = await orgsApi.list();
    const found = (o.ok ? o.data?.orgs ?? [] : []).find((x: OrgInfo) => x.handle === handle) ?? null;
    if (found) org = found;
    const a = await peopleApi.audit(handle);
    if (a.ok) aud = a.data ?? null;
    bumpItems();
  }

  // ── Members: the org's members and everyone else who reaches its projects ──
  // One list. A member's role comes from the org (members table); projects
  // reached come from the audit. People outside the org are listed so an
  // admin sees who reaches its projects without being in it.
  type Person = { id: string; name: string; email: string; account: boolean; member?: OrgInfo['members'][number]; orgRole: string; projects: AuditPeople['users'][number]['projects'] };
  let fQ = $state(''); let fRole = $state(''); let fProject = $state(''); let fCap = $state('');
  let openRow = $state('');
  const everyone = $derived.by((): Person[] => {
    const by = new Map<string, Person>();
    const byEmail = new Map<string, Person>();
    for (const m of org?.members ?? []) {
      const x: Person = { id: m.user_id, name: m.name ?? '', email: m.email ?? '', account: true, member: m, orgRole: m.role, projects: [] };
      by.set(m.user_id, x); if (x.email) byEmail.set(x.email.toLowerCase(), x);
    }
    for (const u of aud?.users ?? []) {
      const x = by.get(u.id) ?? (u.email ? byEmail.get(u.email.toLowerCase()) : undefined);
      if (x) { x.projects = u.projects; x.account = u.account; x.name ||= u.name; x.email ||= u.email; continue; }
      by.set(u.id, { id: u.id, name: u.name, email: u.email, account: u.account, orgRole: u.orgs.find((o) => o.org === handle)?.role ?? '', projects: u.projects });
    }
    const rank = (r: string) => (r === 'securityadmin' ? 0 : r === 'admin' ? 1 : r ? 2 : 3);
    return [...by.values()].sort((x, y) => rank(x.orgRole) - rank(y.orgRole) || (x.name || x.email).localeCompare(y.name || y.email));
  });
  const rows = $derived.by(() => {
    const q = fQ.trim().toLowerCase();
    return everyone.filter((u) => {
      if (q && ![u.email, u.name, u.id].some((x) => (x ?? '').toLowerCase().includes(q))) return false;
      if (fRole === '-' ? !!u.orgRole : fRole && u.orgRole !== fRole) return false;
      if (fProject) {
        const here = u.projects.find((p) => p.namespace === fProject);
        if (!here) return false;
        if (fCap && !here.capacities.includes(fCap as any)) return false;
      }
      return true;
    }).map((u) => ({ ...u, here: fProject ? u.projects.find((p) => p.namespace === fProject) : undefined }));
  });
  const fProjectInfo = $derived(aud?.projects.find((p) => p.namespace === fProject));
  const outsiders = $derived(everyone.filter((u) => !u.orgRole).length);

  let addWho = $state(''); let addRole = $state<OrgRole>('member');
  async function addMember() {
    if (!org) return;
    const q = addWho.trim().toLowerCase();
    const u = directory.find((d) => d.email.toLowerCase() === q || d.id === addWho.trim());
    if (!u) { say('Pick someone from the list: members are matched by account, not by a typed email.'); return; }
    busy = 'member';
    const r = await orgsApi.setMember(org.handle, { user_id: u.id, email: u.email, name: u.name }, addRole);
    busy = '';
    if (!r.ok) { say(r.error ?? 'Could not add them.'); return; }
    addWho = ''; say(`Added ${u.name || u.email} as ${ROLE_LABEL[addRole].toLowerCase()}.`, true);
    await refreshOrg(); void loadProjects(true);
  }
  async function setRole(m: { user_id: string; email?: string; name?: string }, role: OrgRole) {
    if (!org) return;
    busy = 'member';
    const r = await orgsApi.setMember(org.handle, { user_id: m.user_id, email: m.email, name: m.name }, role);
    busy = '';
    if (!r.ok) say(r.error ?? 'Could not change the role.'); else say(`${m.name || m.email || m.user_id} is now ${ROLE_LABEL[role].toLowerCase()}.`, true);
    await refreshOrg(); void loadProjects(true);
  }
  async function removeMember(m: { user_id: string; email?: string; name?: string }) {
    if (!org || !confirm(`Remove ${m.name || m.email || m.user_id} from ${org.handle}?`)) return;
    busy = 'member';
    const r = await orgsApi.removeMember(org.handle, m.user_id);
    busy = '';
    if (!r.ok) say(r.error ?? 'Could not remove them.'); else say(`Removed ${m.name || m.email || m.user_id}.`, true);
    await refreshOrg(); void loadProjects(true);
  }

  // ── ID-10: connect the org's own provider; SCIM keeps its people in step ──
  let idp = $state<OrgIdp | null>(null);
  let conn = $state({ issuer: '', client_id: '', client_secret: '', groups_claim: 'groups', domains: '' });
  let scimToken = $state<{ token: string; base_url: string } | null>(null);
  async function loadIdp() {
    if (!org) return;
    const r = await orgPolicy.idp(org.handle);
    if (!r.ok) return;
    idp = r.data!;
    const s = idp.sso;
    conn = { issuer: s?.issuer ?? '', client_id: s?.client_id ?? '', client_secret: '', groups_claim: s?.groups_claim ?? 'groups', domains: (s?.domains ?? []).join(', ') };
  }
  async function connectIdp() {
    if (!org) return;
    busy = 'idp';
    const r = await orgPolicy.connectIdp(org.handle, { issuer: conn.issuer.trim(), client_id: conn.client_id.trim(), client_secret: conn.client_secret || undefined,
      groups_claim: conn.groups_claim.trim() || undefined, domains: conn.domains.split(',').map((d) => d.trim().toLowerCase()).filter(Boolean) });
    busy = '';
    if (!r.ok) { say(r.error ?? 'Not connected.'); return; }
    say(`${org.handle} now signs in through its own provider (${r.data!.issuer}).`, true);
    await refreshOrg(); await loadIdp();
  }
  async function disconnectIdp() {
    if (!org) return;
    busy = 'idp';
    const r = await orgPolicy.disconnectIdp(org.handle);
    busy = '';
    if (!r.ok) { say(r.error ?? 'Not disconnected.'); return; }
    say(`Sign-in through ${org.handle}'s own provider is off.`, true);
    await refreshOrg(); await loadIdp();
  }
  async function makeScimToken() {
    if (!org) return;
    busy = 'scim';
    const r = await orgPolicy.newScimToken(org.handle);
    busy = '';
    if (!r.ok) { say(r.error ?? 'No token made.'); return; }
    scimToken = { token: r.data!.token, base_url: `${API_BASE.replace(/\/$/, '')}${r.data!.base_url}` };
    await loadIdp();
  }
  async function scimOff() {
    if (!org) return;
    busy = 'scim';
    const r = await orgPolicy.scimOff(org.handle);
    busy = '';
    if (!r.ok) { say(r.error ?? 'SCIM not turned off.'); return; }
    scimToken = null; say('SCIM is off: the token no longer works.', true); await loadIdp();
  }
  $effect(() => { if (tab === 'signin' && org && canAdmin) untrack(() => void loadIdp()); });

  // GOV-5: which groups get which org role is the policy file access/org.yaml.
  const ORG_ACCESS = 'access/org.yaml';
  const orgAccess = $derived.by(() => {
    const f = (files?.files ?? []).find((x) => x.path === ORG_ACCESS || x.path === 'access/org.yml');
    if (!f) return null;
    try { return { f, y: (YAML.parse(f.content) ?? {}) as { groups?: Record<string, string>; default?: string } }; } catch { return { f, y: {} }; }
  });
  async function newOrgAccess() {
    busy = 'oa';
    const r = await orgPolicy.save(handle, ORG_ACCESS, `kind: a3t/org-access\ndescription: Which of ${handle}'s sign-in groups get which org role.\n# group: admin, securityadmin or member\ngroups:\n  ${handle}-admins: admin\n# Everyone else who signs in through the org's provider (leave out: no access).\ndefault: member\n`);
    busy = '';
    if (!r.ok) { say(((r as any).detail?.errors ?? [r.error]).join('; ')); return; }
    await reloadFiles();
    openFileInStudio(ORG_ACCESS);
  }

  // ── Policy files ──
  async function reloadFiles() {
    const f = await orgPolicy.files(handle);
    files = f.ok ? f.data ?? null : files; filesErr = f.ok ? '' : (f.error ?? `HTTP ${f.status}`);
  }
  const openFileInStudio = (path: string) => openInStudio('policy', `org:${handle}`, path);

  const when = (s: string) => { const t = Date.parse(s); return Number.isFinite(t) ? new Date(t).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : '—'; };

  const ALL_STEPS = [
    { id: 'overview', label: 'Overview', icon: '<rect x="2" y="2" width="12" height="12" rx="2"/><path d="M5 6h6M5 9h4"/>', hint: "The org's people at a glance, and who looks after what" },
    { id: 'signin', label: 'Single sign-on', icon: '<rect x="3" y="7" width="10" height="7" rx="1.5"/><path d="M5.5 7V5a2.5 2.5 0 015 0v2"/>', hint: "Connect the org's identity provider so its people sign in with their work account; SCIM keeps them in step" },
    { id: 'members', label: 'Org members', icon: '<circle cx="6" cy="5" r="2.2"/><circle cx="11.5" cy="6" r="1.8"/><path d="M2 13a4 4 0 018 0M9.5 12.5a3 3 0 015 0"/>', hint: 'Its people and groups, the role each holds, and who else reaches its projects' },
    { id: 'reviews', label: 'Access reviews', icon: '<path d="M3 2h10v12H3z"/><path d="M5.5 6l1.5 1.5L10.5 4M5.5 10.5h5"/>', hint: 'Confirm or revoke, item by item, who holds which role and key' },
    { id: 'roles', label: 'Roles', icon: '<circle cx="5" cy="5" r="2"/><circle cx="11" cy="5" r="2"/><path d="M1.5 13a3.5 3.5 0 017 0M7.5 13a3.5 3.5 0 017 0"/>', hint: 'The roles the org has and what each may do' },
  ];
  const IDENTITY_TABS = ['overview', 'signin', 'members', 'roles', 'reviews'];
  const STEPS = IDENTITY_TABS.map((id) => ALL_STEPS.find((x) => x.id === id)!);
  // A tab from the other page (an old link) lands on this page's first tab.
  $effect(() => { if (section !== 'policy' && !STEPS.some((x) => x.id === tab)) tab = STEPS[0].id; });

  // ── Roles: the org's roles are files too (roles/<name>.yaml) ──
  let catalogue = $state<CatalogueEntry[]>([]);
  $effect(() => { if (tab === 'roles' && !catalogue.length) untrack(() => void securityCatalogue().then((c) => { if (c.ok) catalogue = c.data?.permissions ?? []; })); });
  // Roles: an org role is a baseline role minus permissions (roles/<name>.yaml).
  let roleEdit = $state<{ path: string | null; content: string } | null>(null);
  async function roleSaved(m: string) { roleEdit = null; say(m, true); await reloadFiles(); }

  // ── Roles & groups: read from the org's role and access files (and sign-in) ──
  const BASELINE = [
    { name: 'Admin', what: 'builds and changes flows, agents and resources' },
    { name: 'Operator', what: 'runs them' },
    { name: 'Viewer', what: 'reads them' },
  ];
  const parse = (t: string): any => { try { return YAML.parse(t) ?? {}; } catch { return {}; } };
  const orgRoles = $derived((files?.files ?? []).filter((f) => f.kind === 'role').map((f) => ({ f, y: parse(f.content) })));
  const accessFiles = $derived((files?.files ?? []).filter((f) => f.kind === 'access').map((f) => ({ f, y: parse(f.content) })));
  const pairs = (m: any): [string, string][] => (m && typeof m === 'object' ? Object.entries(m).map(([k, v]) => [k, String(v)] as [string, string]) : []);

  const memberCount = (r: string) => (org?.members ?? []).filter((m) => m.role === r).length;
</script>

{#if section === 'policy'}
  <PolicyView owner={handle} level="org" ownerLabel={org?.display_name ?? handle} orgId={org?.id ?? ''} canEdit={managesFiles} name="Policies" meta={`org ${org?.display_name ?? handle} · what is allowed`} bind:tab />
{:else}
<div class="panel-layout">
  <PropertiesTree icon={section === 'policy' ? 'PO' : 'ID'} color="#5530a8" name={section === 'policy' ? 'Policies' : 'Identity'} meta={`org ${org?.display_name ?? handle} · ${section === 'policy' ? 'what is allowed' : 'who people are'}`} nodes={[]} steps={STEPS} activeNode={tab} onselect={(id) => (tab = id)} />
  <div class="panel-col"><div class="panel-content"><div class="pf">
    <WizardHead step={STEPS.find((s) => s.id === tab)} />
    <section class="agt">
    {#if err}<div class="note bad">{err}</div>
    {:else if !org}<p class="dim">Reading {handle}…</p>
    {:else}
      {#if msg}<div class="note" class:bad={!msgOk} class:okn={msgOk}>{msg}</div>{/if}
      {#if broken}<div class="note bad"><b>Its policy files no longer compile</b> (since {new Date(broken.since).toLocaleString()}), so its projects ({broken.closed.join(', ') || 'none'}) refuse every call until they are fixed in Policy files.
        <ul>{#each broken.errors as e (e)}<li class="mono">{e}</li>{/each}</ul></div>{/if}

      {#if tab === 'overview'}
        <div class="card">
          <div class="card-head"><h3>1 · {org.display_name}</h3><span>you are {org.my_role ? ROLE_LABEL[org.my_role].toLowerCase() : infosec ? 'platform InfoSec' : '—'} here</span></div>
          <div class="tiles">
            <div class="tile"><span class="v">{org.members.length}</span><span class="k">members</span></div>
            <div class="tile"><span class="v">{memberCount('admin')}</span><span class="k">admins</span></div>
            <div class="tile"><span class="v">{memberCount('securityadmin')}</span><span class="k">security admins</span></div>
            <div class="tile"><span class="v">{aud?.projects.length ?? '…'}</span><span class="k">projects</span></div>
          </div>
          <ul class="rows">
            <li><span class="lbl">Members</span><span class="val">{org.members.length} · {memberCount('admin')} admin{memberCount('admin') === 1 ? '' : 's'}, {memberCount('securityadmin')} security admin{memberCount('securityadmin') === 1 ? '' : 's'}{outsiders ? ` · ${outsiders} from outside the org reach its projects` : ''}{pairs(orgAccess?.y.groups).length ? ` · ${pairs(orgAccess?.y.groups).length} group${pairs(orgAccess?.y.groups).length === 1 ? '' : 's'}` : ''}</span><button class="btn2" onclick={() => (tab = 'members')}>{canAdmin ? 'Manage' : 'See'}</button></li>
            <li><span class="lbl">Single sign-on</span><span class="val">{org.sso?.idp_alias ? `through ${org.sso.idp_alias}${org.sso.domains?.length ? ` for ${org.sso.domains.join(', ')}` : ''}` : "A3T's own sign-in"}</span><button class="btn2" onclick={() => (tab = 'signin')}>{canAdmin ? 'Set up' : 'See'}</button></li>
            <li><span class="lbl">Roles</span><span class="val">{BASELINE.length} baseline{orgRoles.length ? ` + ${orgRoles.length} of its own (${orgRoles.map((r) => r.y.name ?? r.f.path).join(', ')})` : ''}</span><button class="btn2" onclick={() => (tab = 'roles')}>See</button></li>
          </ul>
        </div>
        <div class="card">
          <div class="card-head"><h3>2 · Who looks after what</h3><span>the server checks each of these</span></div>
          <ul class="rows wide">
            <li><span class="lbl">Org admin</span><span class="val">members, sign-in and policy files; builds in every project of the org</span><span></span></li>
            <li><span class="lbl">Org security admin</span><span class="val">reads members, sign-in and who reaches each project; manages policy files; reads every project</span><span></span></li>
            <li><span class="lbl">SuperAdmin</span><span class="val">everything, every org</span><span></span></li>
            <li><span class="lbl">SecurityAdmin</span><span class="val">reads every org's people and sign-in; manages policy files; the platform's sign-in realm</span><span></span></li>
          </ul>
        </div>

      {:else if tab === 'members'}
        <div class="card">
          <div class="card-head"><h3>1 · People</h3><span>{canAdmin ? 'you can change their roles' : 'read only: its admins change them'}</span></div>
          <div class="uf">
            <input class="tin grow" type="search" bind:value={fQ} placeholder="Find by name or email" aria-label="Find a person" />
            <select class="tin" bind:value={fRole} aria-label="Role in the org">
              <option value="">Everyone</option>
              {#each ROLES as r}<option value={r}>{ROLE_LABEL[r]}s</option>{/each}
              <option value="-">Not in the org</option>
            </select>
            {#if aud?.projects.length}<select class="tin" bind:value={fProject} onchange={() => (fCap = '')} aria-label="Reaches project">
              <option value="">Any project</option>{#each aud.projects as p (p.namespace)}<option value={p.namespace}>{p.namespace}</option>{/each}
            </select>{/if}
            {#if fProject}<select class="tin" bind:value={fCap} aria-label="Their capacity there"><option value="">Any capacity</option>{#each Object.keys(CAP_LABEL) as c}<option value={c}>{CAP_LABEL[c]}</option>{/each}</select>{/if}
          </div>
          <p class="dim small">{rows.length} of {everyone.length}: {org.members.length} in the org{outsiders ? `, ${outsiders} outside it who reach its projects` : ''}{fProject ? ` · ${rows.length} reach ${fProject}` : ''}{fProjectInfo?.everyone ? ', and everyone signed in can run it' : ''}{fProjectInfo?.private ? ' (private)' : ''}.{audErr ? ` Projects reached could not be read: ${audErr}` : ''}</p>
          <ul class="olist">
            {#each rows as u (u.id)}
              <li class="prow">
                <button class="uwho" onclick={() => (openRow = openRow === u.id ? '' : u.id)} aria-expanded={openRow === u.id}>
                  <span class="mname"><b>{u.name || u.email || 'Unnamed account'}</b>{#if u.member?.source === 'sso'}<span class="chip" title="From the org's sign-in: its groups set the role at every sign-in">SSO</span>{/if}</span>
                  <small>{[u.name ? u.email : '', !u.name && !u.email ? u.id : '', !u.account ? 'no sign-in account' : ''].filter(Boolean).join(' · ')}</small>
                </button>
                <span class="uchips">
                  {#if u.here}{#each u.here.capacities as c}<span class="chip here">{CAP_LABEL[c] ?? c}</span>{/each}<span class="dim small">{ACCESS_WORD[u.here.access] ?? u.here.access}</span>
                  {:else}<span class="dim small">{u.projects.length} project{u.projects.length === 1 ? '' : 's'}</span>{/if}
                </span>
                {#if u.member && canAdmin}
                  <select class="tin" value={u.orgRole} disabled={!!busy} onchange={(e) => setRole(u.member!, e.currentTarget.value as OrgRole)} aria-label="Role in the org">
                    {#each ROLES as r}<option value={r}>{ROLE_LABEL[r]}</option>{/each}
                  </select>
                  <button class="btn2 quiet" disabled={!!busy} onclick={() => removeMember(u.member!)}>Remove</button>
                {:else if u.orgRole}<span class="chip" class:sec={u.orgRole !== 'member'}>{ROLE_LABEL[u.orgRole] ?? u.orgRole}</span><span></span>
                {:else}<span class="chip out">outside the org</span>{#if canAdmin && u.account}<button class="btn2 quiet" disabled={!!busy} onclick={() => setRole({ user_id: u.id, email: u.email, name: u.name }, 'member')}>Add</button>{:else}<span></span>{/if}{/if}
                {#if openRow === u.id}
                  <div class="udetail">
                    <ul class="uprojects">{#each u.projects as p (p.namespace)}
                      <li><button class="link" onclick={() => { fProject = p.namespace; fCap = ''; openRow = ''; }}>{p.namespace}</button>
                        <span>{p.capacities.map((c) => CAP_LABEL[c] ?? c).join(', ')}</span><span class="dim">{ACCESS_WORD[p.access] ?? p.access}</span></li>
                    {:else}<li class="dim">reaches none of its projects</li>{/each}</ul>
                  </div>
                {/if}
              </li>
            {:else}<li class="dim">{everyone.length ? 'Nobody matches.' : 'No members yet.'}</li>{/each}
          </ul>
          {#if canAdmin}
            <div class="uf">
              <input class="tin grow" bind:value={addWho} list="org-sec-users" placeholder="Add someone: name or email" onkeydown={(e) => { if (e.key === 'Enter') addMember(); }} aria-label="Person to add" />
              <datalist id="org-sec-users">{#each directory as u}<option value={u.email || u.id}>{u.name}{u.source === 'sso' ? ' (SSO)' : ''}</option>{/each}</datalist>
              <select class="tin" bind:value={addRole} aria-label="As">{#each ROLES as r}<option value={r}>{ROLE_LABEL[r]}</option>{/each}</select>
              <button class="btn2 primary" onclick={addMember} disabled={!!busy || !addWho.trim()}>Add</button>
            </div>
            <p class="dim small">Members see the org's projects that aren't private; admins build in all of them; security admins read all of them and look after the org's security. People who sign in through the org's provider are added at sign-in.</p>
          {/if}
        </div>

        <div class="card">
          <div class="card-head"><h3>2 · Groups</h3><span>groups from the org's sign-in, and the role each gives</span></div>
          <h4 class="sub">In the org, at sign-in</h4>
          {#if org.sso?.idp_alias}
            <ul class="olist">
              {#each pairs(orgAccess?.y.groups) as [g, r] (g)}<li class="rrow"><span class="mono">{g}</span><span>{ROLE_LABEL[r] ?? r}</span><span></span></li>{/each}
              <li class="rrow"><span class="dim">anyone else from {org.sso.idp_alias}</span><span>{orgAccess?.y.default ? `${ROLE_LABEL[orgAccess.y.default] ?? orgAccess.y.default}` : 'no access'}</span><button class="lnk2" onclick={() => (tab = 'signin')}>Single sign-on →</button></li>
            </ul>
          {:else}<p class="dim">No identity provider connected, so no groups: people are added above.</p>{/if}
          {#if org.sso?.idp_alias}
            {#if orgAccess}<p class="dim small">From the policy file <button class="lnk2 mono" onclick={() => openFileInStudio(orgAccess!.f.path)}>{orgAccess.f.path}</button>{orgAccess.f.enforced === false ? ' (switched off: nobody gets an org role at sign-in)' : ''}: versioned, checked and approved like the org's other policy files.</p>
            {:else}<p class="dim small">No <span class="mono">{ORG_ACCESS}</span> yet: people who sign in get no org role until it says which groups get which.</p>
              {#if managesFiles}<div class="acts"><button class="btn2" disabled={!!busy} onclick={newOrgAccess}>Create {ORG_ACCESS}</button></div>{/if}{/if}
          {/if}
          <h4 class="sub">On its projects</h4>
          {#each accessFiles as a (a.f.path)}
            <div class="proj"><span class="mono">{a.y.project ?? '?'}</span>{#if !a.f.enforced}<span class="dim"> · switched off</span>{/if}<button class="lnk2" onclick={() => openFileInStudio(a.f.path)}>Edit in Studio</button></div>
            <ul class="olist">
              {#each pairs(a.y.groups) as [g, r] (g)}<li class="rrow"><span class="mono">{g}</span><span>{r}</span><span class="dim">group</span></li>{/each}
              {#each pairs(a.y.users) as [u, r] (u)}<li class="rrow"><span class="mono">{u}</span><span>{r}</span><span class="dim">person</span></li>{/each}
            </ul>
          {:else}<p class="dim">No group mappings on its projects: people hold project roles as project members (Projects › Access).</p>{/each}
          {#if managesFiles}<p class="dim small">Group mappings are access files: create one under Policies › Files.</p>{/if}
        </div>

      {:else if tab === 'signin'}
        <div class="card">
          <div class="card-head"><h3>1 · Your identity provider</h3><span>{idp?.sso?.issuer ? `connected: ${idp.sso.issuer}` : org.sso?.idp_alias ? `linked: ${org.sso.idp_alias}` : 'not connected: people use A3T\'s own sign-in'}</span></div>
          <p class="dim">Connect the org's own provider (Entra ID, Okta, Google, Keycloak… over OpenID Connect) and its people sign in with their work account. Anyone with an email in its domains lands in {org.handle} only, with the org role their groups give them (see Org members › Groups), checked at every sign-in. Members added by hand are not changed.</p>
          {#if canAdmin}
            <p class="dim">At your provider, register A3T as an app with the redirect URI <span class="mono">{idp?.redirect_uri ?? '…'}</span>, then fill in its details.</p>
            <div class="fields">
              <label class="fld">Issuer<input class="mono" bind:value={conn.issuer} placeholder="https://login.example.com/realms/acme" /></label>
              <label class="fld">Client id<input class="mono" bind:value={conn.client_id} placeholder="a3t" /></label>
              <label class="fld">Client secret<input class="mono" type="password" bind:value={conn.client_secret} placeholder={idp?.sso?.issuer ? 'unchanged' : 'from your provider'} autocomplete="off" /></label>
              <label class="fld">Groups claim<input class="mono" bind:value={conn.groups_claim} placeholder="groups" /></label>
              <label class="fld">Email domains<input bind:value={conn.domains} placeholder="acme.com, acme.co.uk" /></label>
            </div>
            <div class="acts">
              <button class="btn2 primary" disabled={!!busy || !conn.issuer.trim() || !conn.client_id.trim()} onclick={connectIdp}>{busy === 'idp' ? 'Connecting…' : idp?.sso?.issuer ? 'Save' : 'Connect'}</button>
              {#if idp?.sso?.issuer || org.sso?.idp_alias}<button class="btn2 quiet" disabled={!!busy} onclick={disconnectIdp}>Disconnect</button>{/if}
            </div>
          {:else}
            <ul class="olist">
              <li class="rrow"><span class="lbl">Provider</span><span class="mono">{idp?.sso?.issuer ?? org.sso?.idp_alias ?? '—'}</span><span></span></li>
              <li class="rrow"><span class="lbl">Email domains</span><span>{(org.sso?.domains ?? []).join(', ') || '—'}</span><span></span></li>
            </ul>
            <p class="dim small">Read only: {org.handle}'s admins change it.</p>
          {/if}
        </div>
        {#if canAdmin}
          <div class="card">
            <div class="card-head"><h3>2 · Provisioning (SCIM)</h3><span>{idp?.scim.on ? `on since ${idp.scim.since?.slice(0, 10) ?? '—'} · ${idp.scim.users} people, ${idp.scim.deactivated} deactivated` : 'off · optional'}</span></div>
            <p class="dim">Optional. Your provider tells A3T when someone joins, changes or leaves, instead of A3T learning it only when they sign in. Someone deactivated or removed there loses {org.handle} at once: their org membership, their roles on its projects and their sessions.</p>
            <h4 class="sub">To set it up</h4>
            <ol class="steps">
              <li>{#if idp?.scim.on}Your provider already holds a token (A3T can't show it again; replace it if you need a new one).{:else}Make a token below. It is shown only once, so copy it straight away.{/if}</li>
              <li>In your provider, open the app you registered for A3T and turn on provisioning (Entra ID: <i>Provisioning › Automatic</i>; Okta: <i>Provisioning › SCIM</i>).</li>
              <li>Paste the base URL as the tenant or connector URL, and the token as the secret or bearer token. Test the connection there and start provisioning.</li>
            </ol>
            <ul class="olist">
              <li class="rrow"><span class="lbl">Base URL</span><span class="mono">{idp ? `${API_BASE.replace(/\/$/, '')}${idp.scim.base_url}` : '…'}</span><span></span></li>
              {#if scimToken}<li class="rrow"><span class="lbl">Token</span><span class="mono">{scimToken.token}</span><span class="dim">shown once</span></li>{/if}
            </ul>
            <div class="acts">
              <button class="btn2" disabled={!!busy} onclick={makeScimToken}>{busy === 'scim' ? 'Making…' : idp?.scim.on ? 'Replace token' : 'Make a token'}</button>
              {#if idp?.scim.on}<button class="btn2 quiet" disabled={!!busy} onclick={scimOff}>Turn off</button>{/if}
            </div>
            {#if idp?.scim.on}<p class="dim small">Replace the token if it was lost or may have leaked. The old one stops working at once, so paste the new one into your provider straight away or provisioning stops.</p>{/if}
          </div>
        {/if}

      {:else if tab === 'reviews'}
        <AccessReviews org={handle} canReview={managesFiles} />

      {:else if tab === 'roles'}
        {#if roleEdit}
          {#key roleEdit.path ?? 'new'}
            <RoleEditor org={handle} perms={catalogue} path={roleEdit.path} content={roleEdit.content} canEdit={managesFiles} taken={orgRoles.map((r) => String(r.y.name ?? ''))} onclose={() => (roleEdit = null)} onsaved={roleSaved} />
          {/key}
        {:else}
        <div class="card">
          <div class="card-head"><h3>Roles</h3><span>the baseline roles, and {handle}'s own built from them</span><span class="grow"></span>{#if managesFiles}<button class="btn2 primary" onclick={() => (roleEdit = { path: null, content: '' })}>+ New role</button>{/if}</div>
          <ul class="olist">
            {#each BASELINE as r (r.name)}<li class="rrow"><b>{r.name}</b><span class="dim">baseline · {r.what}</span><span></span></li>{/each}
            {#each orgRoles as r (r.f.path)}
              <li class="rrow"><b>{r.y.name ?? r.f.path}</b><span class="dim">{r.y.extends ?? '—'}{(r.y.remove ?? []).length ? ` without ${(r.y.remove ?? []).join(', ')}` : ''}{r.f.enforced ? '' : ' · switched off'}{r.y.description ? ` · ${r.y.description}` : ''}</span>
                <button class="lnk2" onclick={() => (roleEdit = { path: r.f.path, content: r.f.content })}>{managesFiles ? 'Edit' : 'Open'}</button></li>
            {/each}
          </ul>
          {#if !orgRoles.length}<p class="dim small">{handle} has no roles of its own yet.{managesFiles ? ' Create one to give people less than a baseline role, for example an Operator who can\'t change memory.' : ''}</p>{/if}
        </div>
        {/if}

      {/if}
    {/if}
    </section>
  </div></div></div>
</div>
{/if}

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
  .uwho { display: flex; flex-direction: column; align-items: flex-start; min-width: 0; padding: 0; border: 0; background: none; text-align: left; font: inherit; color: inherit; }
  .uwho { cursor: pointer; }
  .uwho b { font-size: 13.5px; color: var(--text-1); }
  .uwho small { font-size: 12px; color: var(--text-4); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 100%; }
  .prow { display: grid; grid-template-columns: minmax(0, 1.2fr) minmax(0, 1fr) 170px 76px; align-items: center; gap: 10px; }
  .prow select { width: 100%; }
  .prow > .chip { justify-self: start; }
  .uchips { display: flex; flex-wrap: wrap; align-items: center; gap: 4px; min-width: 0; }
  .chip { padding: 2px 8px; border-radius: 999px; border: 1px solid var(--border); background: var(--bg-subtle); font-size: 11.5px; color: var(--text-2); white-space: nowrap; }
  .chip.sec { border-color: color-mix(in srgb, #5530a8 40%, var(--border)); color: #5530a8; }
  .chip.out { border-style: dashed; }
  .chip.here { background: var(--bg-surface); }
  .udetail { grid-column: 1 / -1; padding: 10px 12px; border-radius: 8px; background: var(--bg-page); }
  .uprojects { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 4px; }
  .uprojects li { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1.4fr) 120px; gap: 8px; font-size: 12.5px; }
  .link { border: 0; background: none; padding: 0; color: var(--accent, #5530a8); cursor: pointer; font: inherit; text-align: left; }
  /* Own lists, not the shared .rows grid (its label column and narrow-width
     reordering are for label/value rows). */
  .olist { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; }
  .olist > li { padding: 10px 0; border-top: 1px solid var(--divider, var(--border)); }
  .olist > li:first-child { border-top: 0; }
  .lnk2 { border: 0; background: none; padding: 0; color: var(--accent, #5530a8); cursor: pointer; font: inherit; }
  .mname { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .rrow { display: grid; grid-template-columns: minmax(0, 1.2fr) minmax(0, 1fr) 110px; gap: 10px; align-items: baseline; }
  .rrow > :last-child { justify-self: end; }
  .steps { margin: 4px 0 8px; padding-left: 20px; font-size: 12.5px; color: var(--text-2); display: flex; flex-direction: column; gap: 4px; }
  .sub { margin: 6px 0 0; font: 600 12.5px var(--font-sans); color: var(--text-2); }
  .proj { display: flex; gap: 8px; align-items: baseline; margin-top: 6px; font-size: 13px; }
  .proj .lnk2 { margin-left: auto; }
  @container details (max-width: 560px) {
    .rrow { grid-template-columns: 1fr; }
    .prow { grid-template-columns: minmax(0, 1fr) auto; row-gap: 6px; }
    .prow > .uwho { grid-column: 1 / -1; }
    .prow > .uchips { grid-column: 1 / -1; }
    .prow select { width: auto; max-width: 100%; }
    .uprojects li { grid-template-columns: 1fr; }
  }
</style>
