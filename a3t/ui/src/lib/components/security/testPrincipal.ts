// Who a policy test decides for: a person from the directory (with the A3T roles
// their realm roles carry), or an agent acting for that person. Shared by
// Security › Rules › Test (PolicyView) and an agent's Audit › Test a policy
// (AgentPolicies), so both build the principal the way the real check sees it.
import { idp, loadDirectory } from '$lib/services/api';

/// A3T roles a realm role carries (as the server canonicalizes them at sign-in).
export const CANON: Record<string, string[]> = {
  superadmin: ['SuperAdmin', 'SecurityAdmin', 'Admin', 'Operator', 'Viewer'], securityadmin: ['SecurityAdmin'],
  admin: ['Admin', 'Operator', 'Viewer'], operator: ['Admin', 'Operator', 'Viewer'], developer: ['Admin', 'Operator', 'Viewer'], viewer: ['Viewer'],
};

export type TestPerson = { id: string; email?: string; username?: string; name?: string };

/// The people a test can be run as: the sign-in realm for InfoSec; for an org's
/// admins and a project's owner, the people they can add (the directory).
export async function testPeople(): Promise<TestPerson[]> {
  const u = await idp.users();
  if (u.ok) return u.data?.users ?? [];
  return (await loadDirectory()).map((d) => ({ id: d.id, email: d.email, name: d.name }));
}

/// A person's A3T roles, or an error.
export async function rolesOfPerson(id: string): Promise<{ roles: string[] } | { error: string }> {
  const who = await idp.getUser(id);
  // Only InfoSec reads someone's realm roles. Their tenant roles don't decide a
  // call anyway — their access in the project does (the server scopes them) —
  // so anyone else tests with every tenant role and the project narrows it.
  if (!who.ok && who.status === 403) return { roles: ['Admin', 'Operator', 'Viewer'] };
  if (!who.ok) return { error: who.error ?? 'Could not read that person.' };
  return { roles: [...new Set(((who.data?.roles ?? []) as string[]).flatMap((r) => CANON[r.toLowerCase()] ?? []))] };
}

/// The principal for a test: the person, or `agent` acting for them.
export async function testPrincipal(person: string, agent?: { agent_id: string; owner?: string; flow_id?: string; project?: string }): Promise<{ principal: any } | { error: string }> {
  if (!person) return { error: 'Pick a person.' };
  const r = await rolesOfPerson(person);
  if ('error' in r) return r;
  return {
    principal: agent
      ? { kind: 'agent', agent_id: agent.agent_id, on_behalf_of: person, roles: r.roles, ...(agent.owner ? { owner: agent.owner } : {}), ...(agent.flow_id ? { flow_id: agent.flow_id } : {}), ...(agent.project ? { project: agent.project } : {}) }
      : { kind: 'human', user_id: person, roles: r.roles },
  };
}
