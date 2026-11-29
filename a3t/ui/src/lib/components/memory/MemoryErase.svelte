<script lang="ts">
  /// Right to erasure: forget what memory holds about a person or a subject, in an
  /// agent's memory (and its branches) or a whole project's. Preview first (how
  /// many records, where), confirm, then the receipt: what was forgotten, by whom,
  /// when, how many — and that a read finds nothing after. Forgotten records are
  /// ADB tombstones: no read returns them; history is kept (purge is separate).
  /// For SuperAdmin, platform SecurityAdmin and the owner org's (security) admins;
  /// the server checks, this only asks.
  import { memoryErasure, type EraseAnswer, type EraseReceipt, type EraseScope } from '$lib/services/api';

  let { scope, people = [], label = 'Forget…', onerased }: {
    scope: EraseScope;
    label?: string;
    /// People seen in this memory (owners), offered as targets.
    people?: string[];
    onerased?: () => void;
  } = $props();

  let open = $state(false);
  let by = $state<'person' | 'subject'>('person');
  let target = $state('');
  let mentions = $state(false);
  let reason = $state('');
  let busy = $state(false);
  let err = $state('');
  let preview = $state<EraseAnswer | null>(null);
  let receipt = $state<EraseReceipt | null>(null);
  let receiptErr = $state('');
  let past = $state<EraseReceipt[] | null>(null);
  let pastErr = $state('');

  const where = $derived('agent' in scope ? `${scope.agent}'s memory and its branches` : `every agent's memory in ${scope.project}, and the project's own`);
  const ask = () => ({ by, target: target.trim(), mentions, reason: reason.trim() });
  const KINDS: Record<string, string> = { agent: 'its space', branch: 'branch', project: 'project', person: 'their context' };
  const TYPES = ['working', 'episodic', 'semantic', 'procedural'];

  async function loadPast() {
    pastErr = '';
    const r = await memoryErasure.receipts(scope);
    if (r.ok) past = r.data?.erasures ?? [];
    else { past = []; pastErr = r.error ?? 'The erasure records could not be read.'; }
  }
  function start() { open = true; preview = null; receipt = null; err = ''; void loadPast(); }
  function reset() { preview = null; err = ''; }

  async function look() {
    if (!target.trim()) return;
    busy = true; err = ''; preview = null; receipt = null;
    const r = await memoryErasure.erase(scope, ask());
    busy = false;
    if (!r.ok) { err = r.error ?? 'It could not be previewed.'; return; }
    preview = r.data ?? null;
  }
  async function forget() {
    if (!preview) return;
    const n = preview.total ?? 0;
    if (!confirm(`Forget ${n} record${n === 1 ? '' : 's'} about ${target.trim()}? No read returns them again. This can't be undone from the console.`)) return;
    busy = true; err = '';
    const r = await memoryErasure.erase(scope, { ...ask(), confirm: true });
    busy = false;
    if (!r.ok) { err = r.error ?? 'It was not erased.'; return; }
    receipt = r.data?.receipt ?? null;
    receiptErr = r.data?.receipt_error ?? '';
    preview = null;
    onerased?.();
    void loadPast();
  }
  function copy(r: EraseReceipt) { void navigator.clipboard?.writeText(JSON.stringify(r, null, 2)); }
  const when = (iso: string) => { const d = new Date(iso); return isNaN(+d) ? iso : d.toLocaleString(); };
</script>

{#if !open}
  <button class="btn2" onclick={start} title="Right to erasure: forget a person or a subject">{label}</button>
{:else}
  <div class="card erase" role="group" aria-label="Forget a person or a subject">
    <div class="card-head"><h3>Forget a person or a subject</h3><span>in {where}</span><span class="grow"></span>
      <button class="link" onclick={() => (open = false)}>Close</button></div>
    <div class="chips" role="radiogroup" aria-label="Forget by">
      <button class:on={by === 'person'} role="radio" aria-checked={by === 'person'} onclick={() => { by = 'person'; mentions = false; reset(); }}>A person</button>
      <button class:on={by === 'subject'} role="radio" aria-checked={by === 'subject'} onclick={() => { by = 'subject'; mentions = true; reset(); }}>A subject</button>
    </div>
    <div class="fields">
      <label>{by === 'person' ? 'Their user id or email' : 'The subject (an entity key such as person:dana, or a value such as ORD-1042)'}
        <input type="text" bind:value={target} oninput={reset} list="erase-people" spellcheck="false" placeholder={by === 'person' ? 'jay@example.com' : 'person:dana'} />
        {#if by === 'person' && people.length}<datalist id="erase-people">{#each people as p (p)}<option value={p}></option>{/each}</datalist>{/if}
      </label>
      <label>Reason, for the record<input type="text" bind:value={reason} placeholder="Erasure request #123" /></label>
    </div>
    <label class="check"><input type="checkbox" bind:checked={mentions} onchange={reset} />
      {by === 'person' ? 'Also records whose text holds their email' : 'Also records whose text mentions it (any memory type, any case)'}</label>
    <p class="dim">{by === 'person'
      ? 'Everything they own (their conversations, the facts learned from them), the facts about them, the working memory of their conversations, and their own context.'
      : 'The facts whose subject or object it is.'}</p>
    {#if err}<p class="err">{err}</p>{/if}
    <div class="acts">
      <button class="btn2" disabled={busy || !target.trim()} onclick={look}>{busy && !preview ? 'Counting…' : 'Preview'}</button>
      {#if preview}<button class="btn2 danger" disabled={busy || !preview.total} onclick={forget}>{busy ? 'Forgetting…' : `Forget ${preview.total} record${preview.total === 1 ? '' : 's'}`}</button>{/if}
    </div>

    {#if preview}
      <div class="sub">
        <h4>Found {preview.total ?? 0} · {preview.by === 'person' ? (preview.target.email ? `${preview.target.user_id} (${preview.target.email})` : preview.target.user_id) : preview.target.subject} · you erase as {preview.role}</h4>
        <div class="scroll">
          <table class="tbl">
            <thead><tr><th>Space</th><th>Where</th>{#each TYPES as t (t)}<th class="num">{t}</th>{/each}<th class="num">All</th></tr></thead>
            <tbody>
              {#each preview.places ?? [] as p (p.namespace)}
                <tr class:none={!p.total}><td class="mono">{p.namespace}</td><td>{KINDS[p.kind] ?? p.kind}</td>
                  {#each TYPES as t (t)}<td class="num">{p.counts?.[t] ?? '—'}</td>{/each}<td class="num"><b>{p.total}</b></td></tr>
              {/each}
            </tbody>
          </table>
        </div>
        {#if !preview.total}<p class="dim">Nothing in this memory matches: nothing to forget.</p>{/if}
      </div>
    {/if}

    {#if receipt}
      <div class="note" class:warn={receipt.status !== 'done'}>
        <div class="row between"><b>{receipt.status === 'done' ? 'Forgotten' : 'Partly forgotten'}: {receipt.total} record{receipt.total === 1 ? '' : 's'}</b>
          <button class="link" onclick={() => copy(receipt!)}>Copy the receipt</button></div>
        <dl class="kv">
          <dt>Receipt</dt><dd class="mono">{receipt.id}</dd>
          <dt>When</dt><dd>{when(receipt.at)}</dd>
          <dt>By</dt><dd>{receipt.requested_by.user} as {receipt.requested_by.role}{receipt.requested_by.impersonated_by ? ` (acting for them: ${receipt.requested_by.impersonated_by})` : ''}</dd>
          {#if receipt.reason}<dt>Reason</dt><dd>{receipt.reason}</dd>{/if}
          <dt>Where</dt><dd>{#each receipt.places.filter((p) => p.total) as p (p.namespace)}<span class="mono">{p.namespace}</span>: {p.total}<br />{:else}nothing matched{/each}</dd>
          <dt>After</dt><dd>{receipt.remaining ? `${receipt.remaining} still read back: try again, or ask for a purge` : 'a read finds none of them'}</dd>
        </dl>
        <p class="dim">{receipt.note}</p>
        {#if receiptErr}<p class="err">{receiptErr}</p>{/if}
      </div>
    {/if}

    <div class="sub">
      <h4>Erasures here</h4>
      {#if pastErr}<p class="err">{pastErr}</p>
      {:else if past === null}<p class="dim">Reading…</p>
      {:else if !past.length}<p class="dim">None yet.</p>
      {:else}
        <ul class="past">
          {#each past as r (r.id)}
            <li><span class="dot" class:ok={r.status === 'done'} class:warn={r.status !== 'done'}></span>
              <span>{when(r.at)}</span><span>{r.by ?? ''} <span class="mono">{r.target ?? ''}</span></span>
              <span>{r.total} forgotten{r.remaining ? ` · ${r.remaining} left` : ''}</span>
              <span class="dim">{r.requested_by?.user} · {r.requested_by?.role}</span>
              <button class="link" onclick={() => copy(r)}>Copy</button></li>
          {/each}
        </ul>
      {/if}
    </div>
  </div>
{/if}

<style>
  .erase { border-color: color-mix(in srgb, var(--err, #b42318) 40%, var(--border)); }
  .fields { display: grid; grid-template-columns: 1fr 1fr; gap: 10px; }
  @container details (max-width: 640px) { .fields { grid-template-columns: 1fr; } }
  label { display: flex; flex-direction: column; gap: 5px; font-size: 12.5px; color: var(--text-2); }
  label.check { flex-direction: row; align-items: center; gap: 8px; }
  input[type='text'] { height: 30px; padding: 0 9px; border: 1px solid var(--border); border-radius: 7px; background: var(--bg-surface); color: var(--text-1); font: 13px var(--font-mono); }
  .sub { display: flex; flex-direction: column; gap: 8px; }
  .scroll { overflow-x: auto; }
  .tbl { width: 100%; border-collapse: collapse; font-size: 12.5px; }
  .tbl th, .tbl td { text-align: left; padding: 6px 8px; border-top: 1px solid var(--divider, var(--border)); white-space: nowrap; }
  .tbl th { font: 500 10.5px var(--font-mono); text-transform: uppercase; letter-spacing: 0.05em; color: var(--text-4); }
  .tbl .num { text-align: right; font-variant-numeric: tabular-nums; }
  .tbl tr.none td { color: var(--text-4); }
  .past { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; }
  .past li { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; padding: 7px 0; border-top: 1px solid var(--divider, var(--border)); font-size: 12.5px; }
</style>
