// Names in A3T (a3t/NAMING.md): every item has an ID, <kind>_<namespace>_<function>
// (flow_, tmpl_, agent_, trg_, llm_, db_, mcp_, sec_, cnv_, rt_, pol_, tool_), and a
// display name people read. The console shows the display name first and the ID
// under it; an item without a display name shows a readable form of its ID.

const KINDS = ['flow', 'tmpl', 'agent', 'trg', 'llm', 'db', 'mcp', 'sec', 'cnv', 'rt', 'pol', 'tool'];

/// `tmpl_a3t_agent` in `a3t` → "Agent"; `llm_a3t_claude_cli_max` → "Claude cli max";
/// a name outside the convention ("Austra", "prod-ha") → "Austra", "Prod ha".
export function humanizeId(id: string, namespace?: string): string {
  let s = (id ?? '').split('/').pop() ?? '';
  const kind = KINDS.find((k) => s.startsWith(`${k}_`));
  if (kind) s = s.slice(kind.length + 1);
  const ns = (namespace ?? '').toLowerCase().replace(/[^a-z0-9]+/g, '_').replace(/^_+|_+$/g, '');
  if (kind && ns && s.startsWith(`${ns}_`) && s.length > ns.length + 1) s = s.slice(ns.length + 1);
  const words = s.replace(/[_-]+/g, ' ').trim();
  return words ? words.charAt(0).toUpperCase() + words.slice(1) : id;
}

/// What to show for an item: its title or display name, else its ID made readable.
export function displayName(item: { id?: string; name?: string; title?: string | null; display_name?: string | null; namespace?: string }): string {
  const given = (item.title ?? item.display_name ?? '').trim();
  if (given) return given;
  return humanizeId(item.name ?? item.id ?? '', item.namespace);
}

/// The trigger that serves an agent's chat endpoint: trg_<namespace>_<function>_chat
/// for agent_<namespace>_<function> (its id is its name, a3t/NAMING.md).
export function chatTrigger(agentId: string): string {
  return `trg_${agentId.replace(/^agent_/, '')}_chat`;
}

/// An agent's ID and name: agent_<namespace>_<function> ("" if nothing is left to name it by).
export function agentName(namespace: string, name: string): string {
  const slug = (v: string) => v.toLowerCase().replace(/[^a-z0-9]+/g, '_').replace(/^_+|_+$/g, '');
  const ns = slug(namespace || 'default'), raw = slug(name || '');
  if (raw === `agent_${ns}`) return '';
  if (raw.startsWith(`agent_${ns}_`)) return raw;
  const fn = raw.replace(/^agent_/, '');
  return fn ? `agent_${ns}_${fn}` : '';
}

/// The function part of an agent's ID in its project: agent_<namespace>_<function>
/// → <function> (`agent_acme_web_bot` in `acme-web` → `bot`); an ID outside the
/// convention loses only its `agent_`. What a copy, fork or child is named from,
/// so the project prefix is never doubled.
export function agentFunction(namespace: string, id: string): string {
  const slug = (v: string) => v.toLowerCase().replace(/[^a-z0-9]+/g, '_').replace(/^_+|_+$/g, '');
  const ns = slug(namespace || 'default'), raw = slug(id || '');
  if (raw.startsWith(`agent_${ns}_`) && raw.length > ns.length + 7) return raw.slice(ns.length + 7);
  return raw.replace(/^agent_/, '');
}
