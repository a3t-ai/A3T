// Who a policy test decides for: a person from the directory (with the A3T roles
// their realm roles carry), or an agent acting for that person. Shared by
// Security › Rules › Test (PolicyView) and an agent's Audit › Test a policy
// (AgentPolicies), so both build the principal the way the real check sees it.
import { idp } from '$lib/services/api';

/// A3T roles a realm role carries (as the server canonicalizes them at sign-in).
export const CANON: Record<string, string[]> = {
  superadmin: ['SuperAdmin', 'SecurityAdmin', 'Admin', 'Operator', 'Viewer'], securityadmin: ['SecurityAdmin'],
  admin: ['Admin', 'Operator', 'Viewer'], operator: ['Admin', 'Operator', 'Viewer'], developer: ['Admin', 'Operator', 'Viewer'], viewer: ['Viewer'],
};

export type TestPerson = { id: string; email?: string; username?: string; name?: string };

/// The people a test can be run as (the sign-in realm; InfoSec only).
export async function testPeople(): Promise<TestPerson[]> {
  const u = await idp.users();
  return u.ok ? (u.data?.users ?? []) : [];
}

/// A person's A3T roles, or an error.
export async function rolesOfPerson(id: string): Promise<{ roles: string[] } | { error: string }> {
  const who = await idp.getUser(id);
  if (!who.ok) return { error: who.error ?? 'Could not read that person.' };
  return { roles: [...new Set(((who.data?.roles ?? []) as string[]).flatMap((r) => CANON[r.toLowerCase()] ?? []))] };
}

/// The principal for a test: the person, or `agent` acting for them.
export async function testPrincipal(person: string, agent?: { agent_id: string; owner?: string; flow_id?: string }): Promise<{ principal: any } | { error: string }> {
  if (!person) return { error: 'Pick a person.' };
  const r = await rolesOfPerson(person);
  if ('error' in r) return r;
  return {
    principal: agent
      ? { kind: 'agent', agent_id: agent.agent_id, on_behalf_of: person, roles: r.roles, ...(agent.owner ? { owner: agent.owner } : {}), ...(agent.flow_id ? { flow_id: agent.flow_id } : {}) }
      : { kind: 'human', user_id: person, roles: r.roles },
  };
}
