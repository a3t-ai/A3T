<script lang="ts">
  /// An agent's rules, in the same list and editor as Security › Rules (its own
  /// file, policies/profile.yaml, and what it inherits, read only). The Agents
  /// app shows it on the agent's Security profile; Security shows the same rules
  /// at the agent's level (PolicyView), with Test, Decisions, Changes and Files.
  import { untrack } from 'svelte';
  import * as YAML from 'yaml';
  import RulesList from './rules/RulesList.svelte';
  import RuleEditor from './rules/RuleEditor.svelte';
  import { orgPolicy, securityCatalogue, type OrgPolicyFiles, type CatalogueEntry } from '$lib/services/api';
  import { displayName } from '$lib/core/naming';
  import { navigateToDetail } from '$lib/stores/panels.svelte.ts';

  let { agent }: { agent: { id: string; name?: string; display_name?: string; namespace?: string } } = $props();

  const key = $derived(`agent:${agent.id}`);
  const label = $derived(displayName(agent as any));
  let files = $state<OrgPolicyFiles | null>(null);
  let err = $state('');
  let msg = $state('');
  let target = $state<{ path: string; index: number } | null | undefined>(undefined);
  let catalogue = $state<CatalogueEntry[]>([]);
  const perms = $derived(catalogue.map((p) => ({ id: p.id, label: p.label })));
  const canEdit = $derived(!!(files as any)?.can_edit);
  const parse = (t: string): any => { try { return YAML.parse(t) ?? {}; } catch { return {}; } };
  const roles = $derived(['Admin', 'Operator', 'Viewer', ...(files?.files ?? []).filter((f) => f.kind === 'role').map((f) => String(parse(f.content)?.name ?? '')).filter(Boolean)]);

  async function load() {
    const f = await orgPolicy.files(key);
    files = f.ok ? f.data ?? null : null; err = f.ok ? '' : (f.error ?? `HTTP ${f.status}`);
  }
  $effect(() => { void key; untrack(() => { target = undefined; msg = ''; void load(); }); });
  $effect(() => { if (!catalogue.length) untrack(() => void securityCatalogue().then((c) => { if (c.ok) catalogue = c.data?.permissions ?? []; })); });
  async function saved(m: string) { target = undefined; msg = m; await load(); }
</script>

<section class="agt ar">
  <div class="card">
    <div class="card-head"><h3>3 · Its rules</h3><span>its own travel with it when it is copied or sold; inherited ones follow the agent above it</span></div>
    <p class="dim">The same rules and editor as Security › Rules for this agent; try them, see their decisions and changes <button class="lnk" onclick={() => navigateToDetail('security', 'Security', `agentpol:${agent.id}`)}>in Security ›</button></p>
  </div>
  {#if msg}<div class="note okn">{msg}</div>{/if}
  {#if err}<div class="note bad">{err}</div>
  {:else if !files}<p class="dim">Reading its rules…</p>
  {:else if target === undefined}
    <RulesList org={key} {files} projects={[]} {perms} {canEdit} ownerLabel={label} agent={agent.id} onopen={(t) => (target = t)} />
  {:else}
    {#key target ? `${target.path}#${target.index}` : 'new'}
      <RuleEditor org={key} {files} projects={[]} {roles} {perms} {canEdit} ownerLabel={label} agent={agent.id} {target} onclose={() => (target = undefined)} onsaved={saved} />
    {/key}
  {/if}
</section>

<style>
  .lnk { border: 0; background: none; padding: 0; color: var(--accent, #5530a8); cursor: pointer; font: inherit; }
  .ar { display: flex; flex-direction: column; gap: 12px; }
  .note.okn { background: color-mix(in srgb, var(--ok, #1a7158) 10%, transparent); color: var(--ok, #1a7158); }
</style>
