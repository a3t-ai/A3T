<script lang="ts">
  /// Security — SuperAdmin and SecurityAdmin see the platform (Identity: the SSO
  /// realm; the compiled baseline) and every org; an org's admins and security
  /// admins see their own orgs, owners their personal spaces (the server scopes
  /// each answer). Every set of rules — the platform's baseline, an org's, a
  /// project's, an agent's — opens in the same view (PolicyView: Rules, Test,
  /// Decisions, Changes, Settings, Files), attached at its level
  /// (.ai/POLICY_LEVELS.md). Identity: Overview (the IdP connection), Users.
  import { untrack } from 'svelte';
  import SlidePanel from '$lib/components/shared/SlidePanel.svelte';
  import PropertiesTree from '$lib/components/shared/PropertiesTree.svelte';
  import WizardHead from '$lib/components/shared/WizardHead.svelte';
  import '$lib/components/agent/agent.css';
  import '$lib/components/triggers/triggers.css';
  import OrgSecurity from '$lib/components/security/OrgSecurity.svelte';
  import AgentInventory from '$lib/components/security/AgentInventory.svelte';
  import AgentSecurity from '$lib/components/agent/AgentSecurity.svelte';
  import PolicyView from '$lib/components/security/PolicyView.svelte';
  import { displayName } from '$lib/core/naming';
  import { agentSpaceApi, securityPolicies, orgsApi, idp, getEdition, mcpCall, people as peopleApi, type AuditPeople, type AuditPerson } from '$lib/services/api';
  import { getActivePanel, navigateTo } from '$lib/stores/panels.svelte.ts';
  import { getProject, getProjects, getProfile, loadProjects } from '$lib/stores/context.svelte.ts';
  import { isInfosec, opensSecurity, userRole, ownSpaces } from '$lib/stores/auth';
  import { roles, roleLabel } from '$lib/core/auth/roles.svelte.ts';

  /// Rules at one level, for PolicyView.
  type Lv = { owner: string; level: 'org' | 'personal' | 'project' | 'agent' | 'platform'; ownerLabel: string; project?: string; agent?: string | null; agentProject?: string;
    orgId?: string; canEdit: boolean; name: string; meta: string; icon: string; platformCedar?: string; startNew?: boolean };

  let view = $state<'level' | 'denied' | 'identity' | 'org' | 'agents' | null>(null);
  let lv = $state<Lv | null>(null);
  /// agentpol:<id> — the agent (its rules are opened at its level).
  let polAgent = $state<any>(null);
  let invOrg = $state('');
  let orgH = $state('');
  let orgProject = $state('');
  let orgSection = $state<'identity' | 'policy'>('identity');
  // Policies change only by InfoSec; an org's admins and security admins read theirs.
  const infosec = isInfosec();
  const NO_SECURITY = "Security shows the policies of your own projects, and of the orgs whose admin or security admin you are.";
  let edition = $state<'ce' | 'ee' | null>(null);
  let denied = $state('');
  let tab = $state('overview');

  let shown = '';
  $effect(() => {
    const p = getActivePanel()?.props ?? {};
    const id = p.selectedId as string | undefined;
    const create = p.create;
    untrack(() => {
      if (create && (!id || id === 'policies')) { void openNew(); return; }
      if (!id || id === shown) { if (!id) { shown = ''; view = null; } return; }
      shown = id; void open(id);
    });
  });

  async function ensureEdition() { if (!edition) { const e = await getEdition(); edition = e.ok && e.data?.edition === 'ee' ? 'ee' : 'ce'; } }
  async function open(id: string) {
    // Your orgs (whose security you look after) must be known before deciding.
    await Promise.all([ensureEdition(), loadProjects()]);
    denied = ''; tab = 'overview'; lv = null;
    // Say who it is for, and ask the server nothing it would refuse.
    if (!opensSecurity()) { denied = NO_SECURITY; view = 'denied'; return; }
    // agents:<org id|all> — the agent inventory (GOV-10).
    if (id.startsWith('agents:')) { view = 'agents'; invOrg = id.slice('agents:'.length); return; }
    // agentpol:<id> — an agent's rules: its own file and what it inherits.
    if (id.startsWith('agentpol:')) {
      const aid = id.slice('agentpol:'.length); polAgent = null;
      const la = await mcpCall('list_agents', {});
      polAgent = ((la.ok ? (la.data?.agents ?? la.data ?? []) : []) as any[]).find((a) => a.id === aid) ?? { id: aid, name: aid, namespace: '', mode: '', status: '' };
      const sp = await agentSpaceApi.security(aid);
      lv = { owner: `agent:${aid}`, level: 'agent', ownerLabel: displayName(polAgent), agent: aid, agentProject: polAgent.namespace ?? '', canEdit: sp.ok && !!sp.data?.policy?.can_edit,
        name: `${displayName(polAgent)} — rules`, meta: `agent · ${polAgent.namespace}`, icon: 'AR' };
      tab = 'rules'; view = 'level'; return;
    }
    // projrules:<namespace> — a project's rules: its owner's (org or personal space), filtered to it.
    if (id.startsWith('projrules:')) {
      const ns = id.slice('projrules:'.length);
      const o = await levelOfProject(ns);
      if (!o) { denied = `No project ${ns} whose security you look after.`; view = 'denied'; return; }
      lv = { ...o, project: ns, level: 'project', name: `${ns} — rules`, meta: `project · ${o.level === 'org' ? `org ${o.ownerLabel}` : 'personal'}`, icon: 'PR' };
      tab = 'rules'; view = 'level'; return;
    }
    // org:<handle>[:<tab>] — the org's identity; orgfiles:<handle> — its rules.
    if (id.startsWith('org:') || id.startsWith('orgfiles:')) {
      const [kind, h, t, ns] = id.split(':');
      view = 'org'; orgH = h; orgProject = ns ?? ''; orgSection = kind === 'orgfiles' ? 'policy' : 'identity'; tab = t || (kind === 'orgfiles' ? 'rules' : 'overview'); return;
    }
    const platformOnly = id === 'identity' || id === 'policies' || id.startsWith('identity:') || id === 'baseline';
    if (platformOnly && !infosec) { denied = "The platform's sign-in realm and baseline are for SuperAdmin and SecurityAdmin."; view = 'denied'; return; }
    if (id === 'identity' || id === 'policies' || id.startsWith('identity:')) {
      view = 'identity';
      // identity:users[:<project>] — the Users tab, filtered to a project.
      const [, sub, ns] = id.split(':');
      if (sub === 'users') { tab = 'users'; fQ = ''; fRole = ''; fOrg = ''; fCap = ''; fProject = ns ?? ''; }
      void loadIdp(); return;
    }
    if (id === 'baseline') {
      // The baseline the server enforces, read from it (UI-5): never a copy kept here.
      const b = await securityPolicies.baseline();
      if (!b.ok) { denied = b.error ?? 'The baseline could not be read.'; view = 'denied'; return; }
      lv = { owner: '', level: 'platform', ownerLabel: 'the platform', canEdit: false, name: 'baseline', meta: 'platform · compiled into every runtime · read only', icon: 'BL', platformCedar: b.data?.cedar ?? '' };
      tab = 'rules'; view = 'level'; return;
    }
    denied = `Nothing called ${id} here.`; view = 'denied';
  }
  const close = () => navigateTo('security', 'Security');

  /// Whose rules a project's are: its org's, or its owner's personal space.
  async function levelOfProject(ns: string): Promise<Omit<Lv, 'name' | 'meta' | 'icon' | 'level'> & { level: 'org' | 'personal' } | null> {
    const info = getProjects().find((p) => p.name === ns)?.info;
    if (!info) return null;
    if (info.owner_kind === 'org') {
      const o = await orgsApi.list();
      const org = (o.ok ? o.data?.orgs ?? [] : []).find((x: any) => x.handle === info.owner);
      return { owner: info.owner, level: 'org', ownerLabel: org?.display_name ?? info.owner, orgId: org?.id ?? '',
        canEdit: infosec || org?.my_role === 'admin' || org?.my_role === 'securityadmin' };
    }
    // A personal project's namespace is <handle>-<name>.
    const handle = info.name && ns.endsWith(`-${info.name}`) ? ns.slice(0, -(info.name.length + 1)) : ns.split('-')[0];
    return { owner: handle, level: 'personal', ownerLabel: handle, canEdit: infosec || $ownSpaces.includes(ns) };
  }

  /// New (the header's button): a new rule, where you are — the project picked
  /// in the top bar, else your personal space.
  async function openNew() {
    await Promise.all([ensureEdition(), loadProjects()]);
    const ns = getProject();
    if (ns) { shown = ''; await open(`projrules:${ns}`); if (lv) lv = { ...lv, startNew: true }; return; }
    const me = getProfile()?.handle;
    if (!me) { denied = 'Pick a project first: new rules are made for a project, an org or an agent.'; view = 'denied'; return; }
    lv = { owner: me, level: 'personal', ownerLabel: me, canEdit: true, name: `${me} — rules`, meta: 'personal space', icon: 'PR', startNew: true };
    tab = 'rules'; view = 'level';
  }

  // ── Identity ──
  let idpStatus = $state<any>(null);
  let users = $state<any[]>([]);
  // Everyone with their platform roles, orgs and project access (the audit
  // view); falls back to the plain realm list if that can't be read.
  let aud = $state<AuditPeople | null>(null);
  let audErr = $state('');
  async function loadIdp() {
    const st = await idp.status();
    if (st.status === 403) { denied = 'Security is for SuperAdmin and SecurityAdmin.'; return; }
    idpStatus = st.ok ? st.data : { error: st.error };
    if (idpStatus?.connected) {
      const [u, a] = await Promise.all([idp.users(), peopleApi.audit()]);
      users = u.ok ? (u.data?.users ?? []) : [];
      aud = a.ok ? (a.data ?? null) : null; audErr = a.ok ? '' : (a.error ?? 'Project access could not be read.');
    }
  }
  // Filters: who, platform role, org, project (and their capacity in it).
  let fQ = $state(''); let fRole = $state(''); let fOrg = $state(''); let fProject = $state(''); let fCap = $state('');
  let openRow = $state('');
  const CAP_LABEL: Record<string, string> = $derived({
    ...Object.fromEntries(roles('project').map((r) => [r.id, r.label])),
    'org-admin': roleLabel('org', 'admin', 'Org admin'), 'org-securityadmin': roleLabel('org', 'securityadmin', 'Org security admin'),
    'org-member': roleLabel('org', 'member', 'Org member'), superadmin: 'SuperAdmin', exposed: 'Shared with them',
  });
  const ACCESS_WORD: Record<string, string> = { write: 'builds and changes', run: 'runs', read: 'reads' };
  const audRows = $derived.by(() => {
    if (!aud) return [] as (AuditPerson & { here?: AuditPerson['projects'][number] })[];
    const q = fQ.trim().toLowerCase();
    return aud.users.filter((u) => {
      if (q && ![u.email, u.name, u.id].some((x) => (x ?? '').toLowerCase().includes(q))) return false;
      if (fRole === '-' ? u.realm_roles.length > 0 : fRole && !u.realm_roles.includes(fRole)) return false;
      if (fOrg && !u.orgs.some((o) => o.org === fOrg)) return false;
      if (fProject) {
        const here = u.projects.find((p) => p.namespace === fProject);
        if (!here) return false;
        if (fCap && !here.capacities.includes(fCap as any)) return false;
      }
      return true;
    }).map((u) => ({ ...u, here: fProject ? u.projects.find((p) => p.namespace === fProject) : undefined }));
  });
  const fProjectInfo = $derived(aud?.projects.find((p) => p.namespace === fProject));
  const realmUser = (id: string) => users.find((u) => u.id === id);
  // The realm roles a person can hold. Only a SuperAdmin gives SuperAdmin or
  // SecurityAdmin (the server enforces it too).
  // From the role table (ID-1), lowest first.
  const REALM_ORDER = ['viewer', 'operator', 'admin', 'securityadmin', 'superadmin'];
  const REALM_ROLES = $derived(roles('platform').slice().sort((a, b) => REALM_ORDER.indexOf(a.id) - REALM_ORDER.indexOf(b.id))
    .map((r) => ({ id: r.id, label: r.label, what: r.what, infosec: r.id === 'superadmin' || r.id === 'securityadmin' })));
  type UserEdit = { id: string | null; email: string; name: string; password: string; temporary: boolean; roles: string[]; rolesLoaded: boolean; rolesBefore: string };
  let uEdit = $state<UserEdit | null>(null);
  let uMsg = $state('');
  async function editUser(u: any | null) {
    uMsg = '';
    if (!u) { uEdit = { id: null, email: '', name: '', password: '', temporary: true, roles: ['viewer'], rolesLoaded: true, rolesBefore: '' }; return; }
    uEdit = { id: u.id, email: u.email ?? u.username ?? '', name: '', password: '', temporary: false, roles: [], rolesLoaded: false, rolesBefore: '' };
    const d = await idp.getUser(u.id);
    if (uEdit?.id !== u.id) return;
    if (!d.ok) { uMsg = `Couldn't read their roles (${d.error ?? 'error'}); roles stay as they are.`; return; }
    uEdit.name = d.data?.name ?? '';
    uEdit.roles = ((d.data?.roles ?? []) as string[]).map((r) => r.toLowerCase());
    uEdit.rolesLoaded = true;
    uEdit.rolesBefore = [...uEdit.roles].sort().join(',');
  }
  function toggleRole(id: string) {
    if (!uEdit) return;
    uEdit.roles = uEdit.roles.includes(id) ? uEdit.roles.filter((r) => r !== id) : [...uEdit.roles, id];
  }
  async function saveUser() {
    if (!uEdit) return;
    const known = new Set(REALM_ROLES.map((r) => r.id));
    const picked = uEdit.roles.filter((r) => known.has(r));
    // Roles go only when they were read and changed: an edit that couldn't read
    // them must never wipe them.
    const changed = uEdit.rolesLoaded && [...uEdit.roles].sort().join(',') !== uEdit.rolesBefore;
    if ((changed || !uEdit.id) && !picked.length) { uMsg = 'Give them at least one role. To stop someone signing in, delete them.'; return; }
    const roles = changed || !uEdit.id ? uEdit.roles : undefined;
    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(uEdit.email.trim())) { uMsg = 'The email is the sign-in name.'; return; }
    if (!uEdit.id && !uEdit.password) { uMsg = 'Give a first password.'; return; }
    busy = 'user';
    const r = uEdit.id
      ? await idp.updateUser(uEdit.id, { name: uEdit.name || undefined, password: uEdit.password || undefined, temporary: uEdit.temporary, roles })
      : await idp.createUser({ username: uEdit.email.trim(), email: uEdit.email.trim(), name: uEdit.name || undefined, password: uEdit.password, temporary: uEdit.temporary, roles: roles ?? [] });
    busy = '';
    if (!r.ok) { uMsg = r.error ?? 'Not saved.'; return; }
    uEdit = null; void loadIdp();
  }
  async function deleteUser(u: any) {
    if (!confirm(`Delete ${u.email ?? u.username}? They can no longer sign in.`)) return;
    const r = await idp.deleteUser(u.id);
    if (r.ok) void loadIdp(); else uMsg = r.error ?? 'Not deleted.';
  }

  const ID_STEPS = [
    { id: 'overview', label: 'Overview', icon: '<rect x="2" y="2" width="12" height="12" rx="2"/><path d="M5 6h6M5 9h4"/>', hint: 'The sign-in provider, and how its roles become A3T roles' },
    { id: 'users', label: 'Users', icon: '<circle cx="8" cy="5" r="2.5"/><path d="M3 13a5 5 0 0110 0"/>', hint: 'Who can sign in, and their roles' },
  ];
  const when = (ms: number) => (ms ? new Date(ms).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit' }) : '—');
</script>

{#snippet agentProfile()}<AgentSecurity agent={polAgent} />{/snippet}

<SlidePanel open={view !== null} onclose={close}>
  {#if view === 'level' && lv}
    {#key `${lv.owner}|${lv.project ?? ''}|${lv.startNew ? 'new' : ''}`}
      <PolicyView owner={lv.owner} level={lv.level} ownerLabel={lv.ownerLabel} project={lv.project ?? ''} agent={lv.agent ?? null} agentProject={lv.agentProject ?? ''} orgId={lv.orgId ?? ''} canEdit={lv.canEdit}
        name={lv.name} meta={lv.meta} icon={lv.icon} platformCedar={lv.platformCedar ?? ''} startNew={!!lv.startNew} bind:tab settingsExtra={lv.agent && polAgent ? agentProfile : undefined} />
    {/key}
  {:else if view === 'denied'}
    <div class="pf"><div class="note bad">{denied || NO_SECURITY}</div></div>
  {:else if view === 'org'}
    <OrgSecurity org={orgH} section={orgSection} project={orgProject} bind:tab />

  {:else if view === 'agents'}
    <AgentInventory org={invOrg} />

  {:else if view === 'identity'}
    <div class="panel-layout">
      <PropertiesTree icon="ID" color="#5530a8" name="Identity" meta="sign-in · platform-wide" nodes={[]} steps={ID_STEPS} activeNode={tab} onselect={(id) => (tab = id)} />
      <div class="panel-col"><div class="panel-content"><div class="pf">
        <WizardHead step={ID_STEPS.find((s) => s.id === tab)} />
        <section class="agt">
        {#if denied}<div class="note bad">{denied}</div>
        {:else if edition === 'ce'}<div class="note">Identity is an Enterprise feature: a Community runtime has no single sign-on.</div>
        {:else if tab === 'overview'}
          <div class="card">
            <div class="card-head"><h3>1 · Sign-in provider</h3><span>platform-wide — users and roles live in the SSO realm</span></div>
            <ul class="rows">
              <li><span class="lbl">State</span><span class="val">{#if !idpStatus}…{:else if idpStatus.connected}<span class="dot ok"></span> connected{:else}<span class="dot err"></span> not connected{idpStatus.error ? `: ${idpStatus.error}` : ''}{/if}</span><span></span></li>
              {#if idpStatus?.issuer}<li><span class="lbl">Issuer</span><span class="val mono">{idpStatus.issuer}</span><span></span></li>{/if}
              {#if idpStatus?.realm}<li><span class="lbl">Realm</span><span class="val mono">{idpStatus.realm}</span><span></span></li>{/if}
              <li><span class="lbl">Users</span><span class="val">{users.length}</span><button class="btn2" onclick={() => (tab = 'users')}>Manage</button></li>
            </ul>
          </div>
          <div class="card">
            <div class="card-head"><h3>2 · Roles</h3><span>realm roles become A3T roles at sign-in</span></div>
            <ul class="rows wide">
              <li><span class="lbl">SuperAdmin</span><span class="val">everything, every org — including Security and the Decision log</span><span></span></li>
              <li><span class="lbl">SecurityAdmin</span><span class="val">Security and the Decision log: policies, identity, every decision</span><span></span></li>
              <li><span class="lbl">Admin</span><span class="val">runs projects; sees Security only for an org they are an admin or security admin of, never the Decision log</span><span></span></li>
              <li><span class="lbl">Operator</span><span class="val">today the same as Admin in their projects (A3T maps it to Admin)</span><span></span></li>
              <li><span class="lbl">Viewer</span><span class="val">reads what is in their projects</span><span></span></li>
            </ul>
          </div>
        {:else if idpStatus && !idpStatus.connected}
          <div class="note warn">No sign-in provider is connected{idpStatus.error ? `: ${idpStatus.error}` : ''} — users and their roles live there. See Overview.</div>
        {:else}
          <div class="card">
            <div class="card-head"><h3>Users</h3><span>{users.length} in the realm{aud && aud.count > users.length ? ` · ${aud.count - users.length} more named by projects or orgs` : ''}</span><span class="grow"></span><button class="btn2 rm" onclick={() => editUser(null)}>+ User</button></div>
            {#if uEdit}
              <div class="review">
                <div class="fields">
                  <label class="fld">Email <small>the sign-in name</small><input class="mono" bind:value={uEdit.email} readonly={!!uEdit.id} /></label>
                  <label class="fld">Name<input bind:value={uEdit.name} /></label>
                  <label class="fld">{uEdit.id ? 'New password' : 'Password'} <small>{uEdit.id ? 'empty: unchanged' : ''}</small><input type="password" autocomplete="new-password" bind:value={uEdit.password} /></label>
                    </div>
                <div class="fld full"><span>Roles</span>
                  {#if !uEdit.rolesLoaded}<p class="dim">Reading their roles…</p>
                  {:else}
                    <ul class="rows wide">{#each REALM_ROLES as r (r.id)}
                      {@const locked = !!r.infosec && $userRole !== 'superadmin'}
                      <li><label class="chk"><input type="checkbox" checked={uEdit.roles.includes(r.id)} disabled={locked} onchange={() => toggleRole(r.id)} /> <b>{r.label}</b></label><span class="val dim">{r.what}{locked ? ' — only a SuperAdmin gives this' : ''}</span><span></span></li>
                    {/each}</ul>
                  {/if}
                </div>
                <label class="fld chk"><input type="checkbox" bind:checked={uEdit.temporary} /> They change the password at first sign-in</label>
                <div class="acts"><button class="btn2 primary" disabled={busy === 'user'} onclick={saveUser}>{uEdit.id ? 'Save' : 'Create user'}</button><button class="btn2 quiet" onclick={() => (uEdit = null)}>Cancel</button>{#if uMsg}<span class="err">{uMsg}</span>{/if}</div>
              </div>
            {/if}
            {#if aud}
              <div class="uf">
                <input class="tin grow" type="search" bind:value={fQ} placeholder="Find by name or email" aria-label="Find a person" />
                <select class="tin" bind:value={fRole} aria-label="Platform role">
                  <option value="">Any platform role</option>
                  {#each REALM_ROLES as r (r.id)}<option value={r.id}>{r.label}</option>{/each}
                  <option value="-">No platform role</option>
                </select>
                <select class="tin" bind:value={fOrg} aria-label="Org"><option value="">Any org</option>{#each aud.orgs as o}<option value={o}>{o}</option>{/each}</select>
                <select class="tin" bind:value={fProject} onchange={() => (fCap = '')} aria-label="Has access to project">
                  <option value="">Any project</option>{#each aud.projects as p (p.namespace)}<option value={p.namespace}>{p.namespace}</option>{/each}
                </select>
                {#if fProject}
                  <select class="tin" bind:value={fCap} aria-label="Their capacity there"><option value="">Any capacity</option>{#each Object.keys(CAP_LABEL) as c}<option value={c}>{CAP_LABEL[c]}</option>{/each}</select>
                {/if}
              </div>
              <p class="dim small">{audRows.length} of {aud.count} {aud.count === 1 ? 'person' : 'people'}{fProject ? ` can reach ${fProject}` : ''}{fProjectInfo?.everyone ? ' — and everyone signed in can run it' : ''}{fProjectInfo?.private ? ' (private)' : ''}.
                {#if aud.idp_error}Platform roles may be incomplete: {aud.idp_error}.{/if}</p>
              <ul class="rows wide ul">
                {#each audRows as u (u.id)}
                  {@const ru = realmUser(u.id)}
                  <li class="urow">
                    <button class="uwho" onclick={() => (openRow = openRow === u.id ? '' : u.id)} aria-expanded={openRow === u.id}>
                      <b>{u.name || u.email || u.id}</b><small>{[u.name ? u.email : '', !u.account ? 'no sign-in account' : '', u.account && u.enabled === false ? 'disabled' : ''].filter(Boolean).join(' · ')}</small>
                    </button>
                    <span class="uchips">
                      {#each u.realm_roles as r}<span class="chip" class:sec={r === 'superadmin' || r === 'securityadmin'} title={REALM_ROLES.find((x) => x.id === r)?.what ?? ''}>{REALM_ROLES.find((x) => x.id === r)?.label ?? r}</span>{/each}
                      {#if u.here}<span class="dim small here-lbl">{u.realm_roles.length ? '· ' : ''}in {fProject}:</span>{#each u.here.capacities as c}<span class="chip here">{CAP_LABEL[c] ?? c}</span>{/each}<span class="dim small">{ACCESS_WORD[u.here.access] ?? u.here.access}</span>
                      {:else}<span class="dim small">{u.orgs.length} org{u.orgs.length === 1 ? '' : 's'} · {u.projects.length} project{u.projects.length === 1 ? '' : 's'}</span>{/if}
                    </span>
                    <span class="acts">{#if ru}<button class="btn2" onclick={() => editUser(ru)}>Edit</button><button class="btn2 quiet" onclick={() => deleteUser(ru)}>Delete</button>{/if}</span>
                    {#if openRow === u.id}
                      <div class="udetail">
                        <div><span class="lbl">Orgs</span>{#each u.orgs as o}<span class="chip">{o.org} · {o.role}</span>{:else}<span class="dim">none</span>{/each}</div>
                        <div><span class="lbl">Projects</span>
                          <ul class="uprojects">{#each u.projects as p (p.namespace)}
                            <li><button class="link" onclick={() => { fProject = p.namespace; fCap = ''; openRow = ''; }}>{p.namespace}</button>
                              <span>{p.capacities.map((c) => CAP_LABEL[c] ?? c).join(', ')}</span><span class="dim">{ACCESS_WORD[p.access] ?? p.access}</span></li>
                          {:else}<li class="dim">none</li>{/each}</ul>
                        </div>
                      </div>
                    {/if}
                  </li>
                {:else}<li><span class="dim">Nobody matches.</span><span></span><span></span></li>{/each}
              </ul>
            {:else}
              {#if audErr}<p class="dim small">Project access could not be read ({audErr}); showing the sign-in realm only.</p>{/if}
              <ul class="rows wide">
                {#each users as u (u.id)}
                  <li><span class="lbl">{u.email ?? u.username}</span><span class="val">{u.name ?? ''} <span class="dim">{u.enabled === false ? '· disabled' : ''}</span></span>
                    <span class="acts"><button class="btn2" onclick={() => editUser(u)}>Edit</button><button class="btn2 quiet" onclick={() => deleteUser(u)}>Delete</button></span></li>
                {:else}<li><span class="dim">No users yet.</span><span></span><span></span></li>{/each}
              </ul>
            {/if}
          </div>
        {/if}
        </section>
      </div></div></div>
    </div>
  {/if}
</SlidePanel>

<style>
  .panel-layout { display: grid; grid-template-columns: 280px 1fr; height: 100%; }
  .panel-col { display: flex; flex-direction: column; min-height: 0; min-width: 0; height: 100%; }
  .panel-content { overflow-y: auto; flex: 1; min-height: 0; }
  .pf { padding: 24px 32px; max-width: var(--detail-w); box-sizing: border-box; }
  @container details (max-width: 560px) { .pf { padding: 16px 14px; } }
  .tin { height: 34px; padding: 0 10px; border: 1px solid var(--border); border-radius: 8px; background: var(--bg-surface); font: 13px var(--font-sans); min-width: 0; }
  .review { display: flex; flex-direction: column; gap: 10px; padding: 12px 14px; border: 1px solid var(--border); border-radius: 10px; background: var(--bg-page); }
  .fld.chk { flex-direction: row; align-items: center; gap: 8px; }
  .fld.chk input { width: auto; height: auto; }
  .uf { display: flex; flex-wrap: wrap; gap: 8px; }
  .uf .grow { flex: 1 1 220px; width: auto !important; }
  .uf select { flex: 0 1 170px; width: auto !important; min-width: 0; }
  .small { font-size: 12.5px; margin: 0; }
  .ul .urow { display: grid; grid-template-columns: minmax(0, 1.2fr) minmax(0, 1.5fr) auto; align-items: center; gap: 10px; }
  .uwho { display: flex; flex-direction: column; align-items: flex-start; min-width: 0; padding: 0; border: 0; background: none; text-align: left; cursor: pointer; font: inherit; color: inherit; }
  .uwho b { font-size: 13.5px; color: var(--text-1); }
  .uwho small { font-size: 12px; color: var(--text-4); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 100%; }
  .uchips { display: flex; flex-wrap: wrap; align-items: center; gap: 4px; min-width: 0; }
  .chip { padding: 2px 8px; border-radius: 999px; border: 1px solid var(--border); background: var(--bg-subtle); font-size: 11.5px; color: var(--text-2); white-space: nowrap; }
  .chip.sec { border-color: color-mix(in srgb, #5530a8 40%, var(--border)); color: #5530a8; }
  .chip.here { background: var(--bg-surface); }
  .udetail { grid-column: 1 / -1; display: flex; flex-direction: column; gap: 8px; padding: 10px 12px; border-radius: 8px; background: var(--bg-page); }
  .udetail > div { display: flex; flex-wrap: wrap; gap: 6px; align-items: baseline; }
  .udetail .lbl { min-width: 70px; }
  .uprojects { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 4px; flex: 1 1 auto; }
  .uprojects li { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1.4fr) 120px; gap: 8px; font-size: 12.5px; }
  .link { border: 0; background: none; padding: 0; color: var(--accent, #5530a8); cursor: pointer; font: inherit; text-align: left; }
  @container details (max-width: 560px) { .ul .urow { grid-template-columns: 1fr; } .uprojects li { grid-template-columns: 1fr; } }
</style>
