<script lang="ts">
  /// How the agent is deployed: its own canvas (placement, scaling, session,
  /// restarts — the Canvas form), Deploy, and the one memory space every
  /// instance of it shares. FlowR's /canvas/agents/{id}: the agent is the deploy
  /// target, its canvas runs its turn flow for it alone.
  import { untrack } from 'svelte';
  import { canvasApi, type AgentDeployView } from '$lib/services/api';
  import { navigateToDetail } from '$lib/stores/panels.svelte.ts';
  import CanvasDesigner from '$lib/components/editor/CanvasDesigner.svelte';
  import type { AgentRec } from './agentData';

  let { agent, canEdit, onchanged, ongo }: {
    agent: AgentRec;
    canEdit: boolean;
    /// The deployment changed: reload what every tab reads.
    onchanged: () => void;
    /// Open another tab of the agent (its Memory tab).
    ongo?: (tab: string) => void;
  } = $props();

  let view = $state<AgentDeployView | null>(null);
  let err = $state('');
  let msg = $state('');
  let busy = $state('');
  let editing = $state(false);
  /// The preset a first deploy starts from; '' = the default shape.
  let from = $state('');

  async function load(id: string) {
    const r = await canvasApi.agent(id);
    if (agent.id !== id) return;
    if (r.ok && r.data) { view = r.data; err = ''; } else { view = null; err = r.error ?? 'Its deployment could not be read.'; }
  }
  $effect(() => { const id = agent.id; untrack(() => { view = null; editing = false; msg = ''; from = ''; void load(id); }); });

  const spec = $derived(view?.canvas?.spec ?? null);
  const deployed = $derived(!!view?.deployment);
  const chosen = $derived(view?.presets.find((p) => `${p.namespace}/${p.name}` === from) ?? null);
  const instances = (s: any) => s ? `${s.min}–${s.max} ${s.max === 1 ? 'instance' : 'instances'}${s.metric ? `, scaled on ${s.metric}${s.target ? ` (${s.target} each)` : ''}` : ''}` : '—';

  async function deploy() {
    busy = 'deploy'; msg = ''; err = '';
    const r = await canvasApi.deployAgent(agent.id, view?.canvas ? {} : from ? { from } : {});
    busy = '';
    if (r.ok && r.data?.deployed) {
      msg = r.data.edition === 'ee' ? `Deployed on ${r.data.placedRuntime ?? 'its runtime'}.` : `Placed on ${r.data.placedRuntime ?? 'its runtime'}.`;
      if (r.data.agent) view = r.data.agent;
      onchanged();
    } else err = r.data?.error ?? r.error ?? 'It was not deployed.';
  }

  /// The Canvas form, saved as this agent's canvas (the server binds it to the agent).
  async function saveSpec(s: any): Promise<{ ok: boolean; error?: string }> {
    const r = await canvasApi.putAgent(agent.id, { spec: s });
    if (!r.ok || !r.data) return { ok: false, error: r.error ?? 'Not saved.' };
    view = r.data;
    msg = deployed ? 'Saved. Deploy again to apply it to the running instances.' : 'Saved.';
    return { ok: true };
  }
  async function startEditing() {
    msg = ''; err = '';
    // The form edits its canvas; make it first (from the chosen preset) when it has none.
    if (!view?.canvas) {
      busy = 'prepare';
      const r = await canvasApi.putAgent(agent.id, from ? { from } : {});
      busy = '';
      if (!r.ok || !r.data) { err = r.error ?? 'Its canvas was not made.'; return; }
      view = r.data;
    }
    editing = true;
  }
</script>

<div class="card">
  <div class="card-head"><h3>How it runs</h3><span>its own canvas: where it loads, how many instances, what each keeps</span></div>
  {#if !view && !err}<p class="dim">…</p>
  {:else if view}
    {#if spec}
      <dl class="kv">
        <dt>Loads into</dt><dd>{spec.placement?.mode === 'isolated' ? 'an isolated sandbox of its own' : 'a shared runtime pool'}
          {#if view.placement?.placedRuntime}<span class="dim">— on <span class="mono">{view.placement.placedRuntime}</span></span>{:else}<span class="err"> — no runtime takes it</span>{/if}</dd>
        <dt>Instances</dt><dd>{instances(spec.lifecycle?.scaling)}</dd>
        <dt>Sessions</dt><dd>{spec.lifecycle?.session === 'persistent' ? 'persistent — each run resumes from the last checkpoint' : 'ephemeral — each run starts clean'}</dd>
        <dt>State</dt><dd>{spec.lifecycle?.state === 'paused' ? 'hibernated — the next call wakes it' : 'running'}</dd>
        <dt>Restarts</dt><dd>{spec.lifecycle?.restart?.policy ?? 'on-failure'}, {spec.lifecycle?.restart?.backoff ?? 'exponential'} backoff · if a dependency is down: {spec.health?.onDependencyDown ?? 'queue'}</dd>
        <dt>Canvas</dt><dd><button class="link mono" onclick={() => navigateToDetail('canvas', 'Canvas', view!.canvas!.name)}>{view.canvas!.namespace}/{view.canvas!.name}</button>
          <span class="dim">runs <span class="mono">{view.agent.flowRef}</span> for this agent</span></dd>
      </dl>
    {:else}
      <p class="dim">Not deployed yet: it answers on its endpoint through the shared runtime. Deploying gives it a canvas of its own — start from a preset or the default (shared pool, one instance) and change it any time.</p>
      <div class="row">
        <select class="pick" bind:value={from} aria-label="Start from" disabled={!canEdit}>
          <option value="">Default — shared pool, one instance, ephemeral</option>
          {#each view.presets as p (p.namespace + '/' + p.name)}<option value={`${p.namespace}/${p.name}`}>{p.name.replace(/^cnv_[^_]+_/, '').replace(/_/g, ' ')}{p.description ? ` — ${p.description}` : ''}</option>{/each}
        </select>
      </div>
      {#if chosen}<p class="dim">{chosen.mode === 'isolated' ? 'Isolated sandbox' : 'Shared pool'} · {instances(chosen.scaling)} · {chosen.session}</p>{/if}
    {/if}
    {#if canEdit}
      <div class="acts">
        <button class="btn2 primary" disabled={!!busy} onclick={deploy}>{busy === 'deploy' ? 'Deploying…' : deployed ? 'Deploy again' : 'Deploy'}</button>
        <button class="btn2" disabled={!!busy} onclick={() => (editing ? (editing = false) : startEditing())}>{editing ? 'Close the form' : busy === 'prepare' ? 'Preparing…' : 'Change how it runs'}</button>
      </div>
    {/if}
    {#if msg}<p class="ok">{msg}</p>{/if}
  {/if}
  {#if err}<p class="err">{err}</p>{/if}
</div>

{#if editing && view?.canvas}
  <div class="card form">
    <CanvasDesigner embedded canvas={{ name: view.canvas.name, namespace: view.canvas.namespace, config: view.canvas.spec }}
      onclose={() => (editing = false)} onsavespec={saveSpec} />
  </div>
{/if}

{#if view}
  <div class="card">
    <div class="card-head"><h3>Shared memory</h3><span>every instance reads and writes the same memory</span></div>
    {#if view.memory.source === 'off'}
      <p class="dim">None: it runs ephemeral, so no instance keeps memory between turns.</p>
    {:else if view.memory.source === 'flow'}
      <p class="dim">Its turn flow <span class="mono">{view.agent.flowRef}</span> sets its memory itself.</p>
    {:else}
      <dl class="kv">
        <dt>Space</dt><dd><span class="mono">{view.memory.namespace}</span>{#if !view.memory.own} <span class="dim">— named by its turn flow; not registered as a space of its own</span>{/if}</dd>
        <dt>On</dt><dd class="mono">{view.memory.resource}</dd>
      </dl>
    {/if}
    <p class="dim">Scaling adds instances, never memories: what one instance learns, the others recall. Sessions above are per conversation; this space is per agent.</p>
    {#if ongo}<div class="acts"><button class="link" onclick={() => ongo('memory')}>Memory →</button></div>{/if}
  </div>
{/if}

<style>
  .kv { grid-template-columns: 100px 1fr; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; }
  .pick { flex: 1 1 260px; min-width: 0; height: 34px; padding: 0 10px; border: 1px solid var(--border); border-radius: 8px; background: var(--bg-surface); font: 13px var(--font-sans); color: var(--text-1); }
  .ok { color: var(--green, #1a7158); font-size: 12.5px; margin: 0; }
  .card.form { padding: 0; overflow: hidden; }
  .card.form :global(.cd-embedded) { height: auto; }
  .card.form :global(.cd-embody) { overflow: visible; }
</style>
