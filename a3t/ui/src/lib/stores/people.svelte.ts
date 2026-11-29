// People by name, not by id. Every place the console shows who did something
// (an author, an approver, who an agent acted for) passes the id through
// `personName`: the first time an id is seen it is resolved — with every other
// id seen in the same moment, in one request (GET /people/names) — and the page
// re-renders with the name. Answers that already name their people (the
// decision log's `people`) are kept with `rememberPeople`, so nothing is asked twice.
import { peopleApi, type PersonName } from '$lib/services/api';
import { getSession } from './auth';

/// id → the person, or null when the server doesn't name them for you.
const known = $state<Record<string, PersonName | null>>({});
const queue = new Set<string>();
let timer: ReturnType<typeof setTimeout> | null = null;

/// A user id (not an agent's or a service's principal id, nor an email).
export function isPersonId(id: string | null | undefined): id is string {
  return !!id && !id.includes(':') && !id.includes('@') && !id.includes(' ') && id.length <= 128;
}

export function rememberPeople(people: Record<string, PersonName> | null | undefined) {
  for (const [id, p] of Object.entries(people ?? {})) if (p) known[id] = p;
}

async function flush() {
  timer = null;
  const ids = [...queue];
  queue.clear();
  const me = getSession()?.user;
  for (let i = 0; i < ids.length; i += 200) {
    const chunk = ids.slice(i, i + 200);
    const r = await peopleApi.names(chunk);
    const got = r.ok ? (r.data?.people ?? {}) : {};
    for (const id of chunk) {
      known[id] = got[id] ?? (me && me.id === id ? { name: me.name ?? '', email: me.email ?? '', handle: '' } : null);
    }
  }
}

function want(id: string) {
  if (id in known || queue.has(id)) return;
  queue.add(id);
  timer ??= setTimeout(() => void flush(), 0);
}

/// What to call `id`: a person's name (else email, else handle); an agent's
/// principal id (`agent:<agent>:<session>`) as its agent; an id nobody names
/// for you, shortened. Reactive: it changes to the name once resolved.
export function personName(id: string | null | undefined): string {
  if (!id) return '';
  if (id.startsWith('agent:')) return id.slice(6).split(':')[0] || id;
  if (!isPersonId(id)) return id;
  const p = known[id];
  if (p === undefined) want(id);
  if (p) return p.name || p.email || p.handle || id;
  return id.length > 13 ? `${id.slice(0, 8)}…` : id;
}

/// The name and, when there is one, the email: "Ann Lee (ann@acme.io)".
export function personFull(id: string | null | undefined): string {
  const n = personName(id);
  const p = id ? known[id] : null;
  return p?.email && p.email !== n ? `${n} (${p.email})` : n;
}

/// A decision's delegation chain, by name: the person, the agents between, the
/// acting agent ("Ann Lee → agent_acme_web_triage → agent_acme_web_ops").
export function delegationChain(r: { principal_kind?: string; principal_id?: string; on_behalf_of?: string | null; via?: string[] | null; agent?: string | null }): string[] {
  if (r.principal_kind !== 'agent') return [personName(r.principal_id)];
  return [
    ...(r.on_behalf_of ? [personName(r.on_behalf_of)] : []),
    ...(r.via ?? []).map((a) => personName(a)),
    r.agent || personName(r.principal_id),
  ];
}
