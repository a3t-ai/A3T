// A3T API Client — handles JWT auth, token refresh, and all backend calls
//
// Base URL is configured via environment or defaults to same origin.
// All requests include Authorization: Bearer <token> when authenticated.

import { API_BASE } from '$lib/config';
import { rememberPeople } from '$lib/stores/people.svelte.ts';

interface ApiResponse<T = any> {
  ok: boolean;
  data?: T;
  error?: string;
  status: number;
  /// The error response's body. A refusal can carry more than a message — a
  /// runtime delete answers 409 with the reschedule plan to show first.
  detail?: any;
}

// ── Token management ──

let accessToken: string | null = null;
let refreshToken: string | null = null;
let onAuthExpired: (() => void) | null = null;
/// Where the session's tokens are kept between page loads and shared between
/// tabs (the auth store's localStorage). A refresh token is good once (ID-6), so
/// every renewal is written back and every tab reads the newest before renewing.
let tokenStore: { read: () => { access: string; refresh: string } | null; write: (access: string, refresh: string) => void } | null = null;
let renewTimer: ReturnType<typeof setTimeout> | null = null;

export function setTokens(access: string, refresh: string) {
  accessToken = access;
  refreshToken = refresh;
  scheduleRenewal();
}

export function clearTokens() {
  accessToken = null;
  refreshToken = null;
  if (renewTimer) { clearTimeout(renewTimer); renewTimer = null; }
}

export function useTokenStore(store: typeof tokenStore) {
  tokenStore = store;
}

/// When a JWT runs out (unix seconds), or null.
function expiresAt(token: string | null): number | null {
  try { const exp = JSON.parse(atob(token!.split('.')[1].replace(/-/g, '+').replace(/_/g, '/'))).exp; return typeof exp === 'number' ? exp : null; } catch { return null; }
}

/// Renew a minute before the access token runs out, so streams and direct
/// fetches (which don't retry on 401) always hold a live token.
function scheduleRenewal() {
  if (renewTimer) { clearTimeout(renewTimer); renewTimer = null; }
  const exp = expiresAt(accessToken);
  if (!exp || !refreshToken || typeof window === 'undefined') return;
  const ms = Math.max(5_000, exp * 1000 - Date.now() - 60_000);
  renewTimer = setTimeout(() => { void tryRefresh().then((ok) => { if (!ok && onAuthExpired) onAuthExpired(); }); }, ms);
}

export function getAccessToken(): string | null {
  return accessToken;
}

export function onTokenExpired(callback: () => void) {
  onAuthExpired = callback;
}

// ── Core fetch wrapper ──

/// Every request counts in the status bar while in flight (see core/status/activity),
/// and tells it whether the server answered at all.
async function request<T = any>(
  path: string,
  options: RequestInit = {},
  requireAuth = true,
): Promise<ApiResponse<T>> {
  const span = begin(requestKind(path, options));
  const res = await send<T>(path, options, requireAuth);
  if (res.status === 0) reached(false, `${requestLabel(path, options)}: ${res.error ?? 'no answer'}. The console could not reach the A3T API; it retries with the next request.`);
  else reached(true);
  // A server fault is shown, naming what failed — a page that only says nothing
  // came back leaves people guessing. (4xx are the page's to explain.)
  if (res.status >= 500) {
    messages.error(`${requestLabel(path, options)} failed (${res.status})`, { key: `5xx:${requestLabel(path, options)}`, detail: res.error ?? `The server answered ${res.status}.`, source: 'api' });
  }
  end(span, res.ok);
  return res;
}

/// What a request is, in a few words: its method and path, or the tool an MCP
/// call (POST /message) runs.
function requestLabel(path: string, options: RequestInit = {}): string {
  const p = path.split('?')[0];
  if (p === '/message' && typeof options.body === 'string') {
    try { const b = JSON.parse(options.body); const n = b?.params?.name; if (n) return `${n}${b?.params?.arguments?.name ? ` ${b.params.arguments.name}` : ''}`; } catch { /* not JSON */ }
  }
  return `${(options.method ?? 'GET').toUpperCase()} ${p}`;
}

async function send<T = any>(
  path: string,
  options: RequestInit = {},
  requireAuth = true,
): Promise<ApiResponse<T>> {
  const headers: Record<string, string> = {
    // Which A3T client is calling (the `via` rule condition).
    'X-A3T-Client': 'console',
    'Content-Type': 'application/json',
    ...(options.headers as Record<string, string> || {}),
  };

  if (requireAuth && accessToken) {
    headers['Authorization'] = `Bearer ${accessToken}`;
  }

  try {
    const res = await fetch(`${API_BASE}${path}`, {
      ...options,
      headers,
    });

    // Token expired — try refresh
    if (res.status === 401 && requireAuth && refreshToken) {
      const refreshed = await tryRefresh();
      if (refreshed) {
        // Retry with new token
        headers['Authorization'] = `Bearer ${accessToken}`;
        const retry = await fetch(`${API_BASE}${path}`, { ...options, headers });
        const data = await retry.json().catch(() => null);
        return { ok: retry.ok, data, status: retry.status, error: retry.ok ? undefined : data?.error };
      }
      // Refresh failed — session expired
      if (onAuthExpired) onAuthExpired();
      return { ok: false, error: 'Session expired', status: 401 };
    }

    const data = await res.json().catch(() => null);
    return {
      ok: res.ok,
      data: res.ok ? data : undefined,
      // Prefer the human sentence over the code ("confirm required").
      error: res.ok ? undefined : (data?.message || data?.error || `HTTP ${res.status}`),
      status: res.status,
      detail: res.ok ? undefined : data,
    };
  } catch (e) {
    return { ok: false, error: `Network error: ${e}`, status: 0 };
  }
}

let renewing: Promise<boolean> | null = null;

/// Renew the session once, however many requests ask at the same moment, and in
/// one tab at a time (Web Locks); a tab that waited takes the tokens the other
/// one stored instead of spending the same refresh token again.
function tryRefresh(): Promise<boolean> {
  if (!renewing) renewing = renewOnce().finally(() => { renewing = null; });
  return renewing;
}

function adoptStored(): boolean {
  const s = tokenStore?.read();
  if (s?.refresh && s.refresh !== refreshToken) { setTokens(s.access, s.refresh); return true; }
  return false;
}

async function renewOnce(): Promise<boolean> {
  const run = async (): Promise<boolean> => {
    if (adoptStored()) return true;
    if (!refreshToken) return false;
    try {
      const res = await fetch(`${API_BASE}/auth/refresh`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ refresh_token: refreshToken }),
      });
      if (res.ok) {
        const data = await res.json();
        setTokens(data.access_token, data.refresh_token);
        tokenStore?.write(data.access_token, data.refresh_token);
        return true;
      }
      // Renewed a moment ago elsewhere: the newer tokens are in storage.
      if (res.status === 409) return adoptStored();
    } catch { /* network: the caller reports it */ }
    return false;
  };
  const locks = typeof navigator !== 'undefined' ? (navigator as any).locks : undefined;
  return locks?.request ? locks.request('a3t-session-renew', run) : run();
}

/// End a session on the server (ID-6): its tokens stop working on every pod.
export async function endSession(access: string | null, refresh: string | null): Promise<void> {
  try {
    await fetch(`${API_BASE}/auth/logout`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...(access ? { Authorization: `Bearer ${access}` } : {}) },
      body: JSON.stringify(refresh ? { refresh_token: refresh } : {}),
      keepalive: true,
    });
  } catch { /* signed out here either way */ }
}

// ── Auth endpoints (public — no JWT needed) ──

export interface LoginResponse {
  access_token: string;
  refresh_token: string;
  token_type: string;
  expires_in: number;
  user: {
    id: string;
    org_id: string;
    email: string;
    name: string;
    role: string;
  };
}

export async function login(email: string, password: string, otp?: string): Promise<ApiResponse<LoginResponse>> {
  return request<LoginResponse>('/auth/login', {
    method: 'POST',
    body: JSON.stringify({ email, password, ...(otp ? { otp } : {}) }),
  }, false);
}

/// First sign-in with a temporary password: prove it, set the new one, and sign in.
export async function firstPassword(email: string, password: string, newPassword: string): Promise<ApiResponse<LoginResponse>> {
  return request<LoginResponse>('/auth/first-password', {
    method: 'POST',
    body: JSON.stringify({ email, password, new_password: newPassword }),
  }, false);
}

/** Change your own password; the server checks the current one. */
export async function changePassword(currentPassword: string, newPassword: string): Promise<ApiResponse<{ ok: boolean }>> {
  return request<{ ok: boolean }>('/auth/change-password', {
    method: 'POST',
    body: JSON.stringify({ current_password: currentPassword, new_password: newPassword }),
  });
}

export async function signup(name: string, email: string, password: string): Promise<ApiResponse<LoginResponse>> {
  return request<LoginResponse>('/auth/signup', {
    method: 'POST',
    body: JSON.stringify({ name, email, password }),
  }, false);
}

export async function getMe(): Promise<ApiResponse<LoginResponse['user']>> {
  return request('/auth/me');
}

// ── MCP tool calls (authenticated) ──

// ── Platform database (FlowR EE: embedded LanceDB or ADB platform tables) ──

export interface PlatformDbStatus { backend: 'lancedb' | 'adb'; describe: string; adb_supported: boolean; config: Record<string, any> | null }

export async function getPlatformDb(): Promise<ApiResponse<PlatformDbStatus>> {
  return request<PlatformDbStatus>('/registry/platform-db');
}

// ── ADB embedding settings (ADB W9.10), through FlowR ──

export interface AdbEmbeddingSettings { provider: 'local' | 'openai'; model: string; dimension: number; url?: string; api_key_env?: string }
export interface AdbEmbeddingStatus { source: 'settings' | 'default'; settings: AdbEmbeddingSettings; active: { model: string; dimension: number } | null; pending: number }

/** The ADB at `adbUrl`: its embedding settings and how many records await a vector. */
export async function getAdbEmbedding(adbUrl: string): Promise<ApiResponse<{ success: boolean; data?: AdbEmbeddingStatus; error?: string }>> {
  return request(`/registry/adb-embedding?url=${encodeURIComponent(adbUrl)}`);
}

/** Save new embedding settings on the ADB at `adbUrl`; ADB checks them, then restarts to apply. */
export async function setAdbEmbedding(adbUrl: string, settings: AdbEmbeddingSettings): Promise<ApiResponse<{ success: boolean; data?: { restart: boolean; reembed: boolean }; error?: string }>> {
  return request('/registry/adb-embedding', { method: 'PUT', body: JSON.stringify({ url: adbUrl, settings }) });
}

// ── ADB SQL (superadmin debug view over everything in ADB's Lance), through FlowR ──

export interface AdbSqlResult { columns: string[]; rows: Record<string, string | null>[] }

/** Read-only SQL on the ADB resource `namespace/name` (memory, memory_current, memory_raw, platform tables). Superadmin only. */
export async function adbSql(resource: string, sql: string, limit?: number): Promise<ApiResponse<{ success: boolean; data?: AdbSqlResult; error?: string }>> {
  return request('/registry/adb-sql', { method: 'POST', body: JSON.stringify({ resource, sql, limit }) });
}

// ── ADB hot cache rules (ADB W10), through FlowR ──

export type AdbCacheKeep = 'all' | 'none' | { last: number } | { bytes: number | string } | { within: string };
export interface AdbCacheRule { memory: 'working' | 'tools' | 'procedural' | 'semantic' | 'episodic'; scope?: string; keep: AdbCacheKeep }
export interface AdbCacheSettings { max_bytes: number | string; rules: AdbCacheRule[]; vectors?: boolean }
export interface AdbCacheBucket { memory: string; scope: string; rows: number; bytes: number; complete: boolean }
export interface AdbCacheStats { rows: number; bytes: number; max_bytes: number; hits: number; misses: number; mismatches: number; buckets: AdbCacheBucket[] }
export interface AdbCacheStatus { mode: 'on' | 'off' | 'shadow'; source: 'settings' | 'environment' | 'default'; settings: AdbCacheSettings; stats: AdbCacheStats | null }

/** The ADB at `adbUrl`: its hot cache rules and figures. */
export async function getAdbCache(adbUrl: string): Promise<ApiResponse<{ success: boolean; data?: AdbCacheStatus; error?: string }>> {
  return request(`/registry/adb-cache?url=${encodeURIComponent(adbUrl)}`);
}

/** Save hot cache rules on the ADB at `adbUrl`; it rebuilds its cache with them at once. */
export async function setAdbCache(adbUrl: string, settings: AdbCacheSettings): Promise<ApiResponse<{ success: boolean; data?: { stats: AdbCacheStats | null; took_ms: number }; error?: string }>> {
  return request('/registry/adb-cache', { method: 'PUT', body: JSON.stringify({ url: adbUrl, settings }) });
}

/** Copy every platform table to `target`, then switch A3T to it. */
export async function switchPlatformDb(target: { backend: 'adb' | 'lancedb'; url?: string; flight_url?: string }): Promise<ApiResponse<{ from: string; to: string; tables: number; rows: number }>> {
  return request('/registry/platform-db/switch', { method: 'POST', body: JSON.stringify(target) });
}

export async function mcpCall(toolName: string, args: Record<string, any> = {}): Promise<ApiResponse> {
  const res = await request('/message', {
    method: 'POST',
    body: JSON.stringify({
      jsonrpc: '2.0',
      method: 'tools/call',
      id: Date.now(),
      params: { name: toolName, arguments: args },
    }),
  });

  if (res.ok && res.data?.result) {
    const content = res.data.result.content?.[0];
    // Check isError FIRST. A failed tool call still carries its message as text,
    // so extracting text before this returned {ok:true, data:"id is required"}
    // and callers rendered the error as if it were the artifact's body.
    if (res.data.result.isError) {
      return { ok: false, error: content?.text || 'MCP error', status: 400 };
    }
    if (content?.type === 'text') {
      try {
        return { ok: true, data: JSON.parse(content.text), status: 200 };
      } catch {
        return { ok: true, data: content.text, status: 200 };
      }
    }
    return { ok: true, data: res.data.result, status: 200 };
  }

  return res;
}

// ── Convenience wrappers ──

export const flows = {
  list: (namespace?: string) => mcpCall('list_flows', namespace ? { namespace } : {}),
  get: (name: string, namespace = 'default') => mcpCall('get_flow', { name, namespace }),
  execute: (name: string, namespace = 'default', input?: any) => mcpCall('execute_flow', { name, namespace, ...(input ? { input } : {}) }),
  status: (instanceId: string) => mcpCall('get_execution_status', { instance_id: instanceId }),
  getExecStatus: (instanceId: string) => mcpCall('get_execution_status', { instance_id: instanceId }),
};

export const resources = {
  list: (namespace?: string) => mcpCall('list_resources', namespace ? { namespace } : {}),
  get: (name: string, namespace = 'default') => mcpCall('get_resource', { name, namespace }),
  create: (name: string, typeRef: string, config: any, namespace = 'default') =>
    mcpCall('create_resource', { name, namespace, type_ref: typeRef, config }),
  /** Update a resource's config (registry PUT — body is the new config object). */
  update: (namespace: string, name: string, config: any) =>
    request(`/registry/resources/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}`, {
      method: 'PUT', body: JSON.stringify(config),
    }),
  /** Delete a resource (registry REST DELETE — the MCP delete_resource tool is Cedar-gated in EE).
   *  A runtime with deployments answers 409 + its reschedule plan; repeat with `confirm` = its name. */
  remove: (namespace: string, name: string, confirm?: string) =>
    request(`/registry/resources/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}${confirm ? `?confirm=${encodeURIComponent(confirm)}` : ''}`, {
      method: 'DELETE',
    }),
};

// ── Projects, orgs and profiles ──
// All three are A3T flows (a3t/backend/flows/a3t): flow_a3t_projects, flow_a3t_orgs
// and flow_a3t_profile, over platform-DB tables. The flows decide who may see and
// change what, from the caller's principal — the UI only asks.
//
// A personal project's namespace is <profile handle>-<name>; an org's is
// <org handle>-<name>. Moving a personal project to an org renames it.
export type ProjectRole = 'owner' | 'developer' | 'operator' | 'viewer';
export type ProjectMember = { kind: 'user' | 'group'; id: string; email?: string; name?: string; role: ProjectRole };
export type ProjectInfo = {
  namespace: string;
  owner_kind: 'user' | 'org';
  owner: string;
  name: string;
  display_name?: string;
  description?: string;
  private: boolean;
  members: ProjectMember[];
  /// Project rules on top of the org baseline (Projects → Policy): preset keys,
  /// and `runtime` (isolated | shared; unset = the org's setting).
  policy: Record<string, any>;
  environments: string[];
  created_by?: string;
  created_at?: string;
  /// The caller's role: owner/developer/operator/viewer (member), org-admin,
  /// org-securityadmin, org-member, or superadmin.
  role: string;
  can_admin: boolean;
};
export type OrgRole = 'member' | 'admin' | 'securityadmin';
export type OrgInfo = {
  id: string; handle: string; display_name: string; created_at?: string;
  my_role: OrgRole | null; can_admin: boolean;
  /// May change its members and sign-in (flow_a3t_orgs 1.4.2): SuperAdmin,
  /// SecurityAdmin, its security admins, and its admins unless identity is locked.
  can_identity?: boolean;
  /// Sees its members and sign-in without changing them: SuperAdmin,
  /// SecurityAdmin, the org's admins and security admins.
  can_audit?: boolean;
  /// Where the org's flows run: its own runtimes only, or the shared ones.
  runtime: 'isolated' | 'shared';
  /// Sign-in through the org's own identity provider (admins see it); null = off.
  sso?: OrgSso | null;
  /// `sso`: made at sign-in from the org's groups (rewritten each time);
  /// `invite`: added here by an admin.
  members: { user_id: string; email?: string; name?: string; role: OrgRole; source?: 'sso' | 'invite' }[];
};
/// The org's own identity provider; which groups get which role is its access/org.yaml (GOV-5).
export type OrgSso = { idp_alias: string; domains: string[] };
export type ProfileInfo = { handle: string; user_id: string; email?: string; name?: string };

/// Run one of the project flows; a flow's own refusal ({ ok: false, error })
/// comes back as an error.
async function projectFlow(name: string, input: Record<string, any>): Promise<{ ok: boolean; data?: any; error?: string }> {
  const res = await execFlow(name, 'a3t', input, { silent: true });
  if (!res.ok) return res;
  if (res.data?.ok === false) return { ok: false, error: res.data.error ?? 'Refused' };
  return { ok: true, data: res.data };
}

export const projectsApi = {
  /** Projects you can see (with your role), your profile, your orgs, and every
   *  namespace that is a project (to hide the ones you can't see). */
  list: () => projectFlow('flow_a3t_projects', { action: 'list' }),
  create: (p: { owner_kind: 'user' | 'org'; owner: string; name: string; display_name?: string; description?: string; private?: boolean }) =>
    projectFlow('flow_a3t_projects', { action: 'create', ...p }),
  update: (namespace: string, changes: Partial<Pick<ProjectInfo, 'display_name' | 'description' | 'private' | 'members' | 'policy'>>) =>
    projectFlow('flow_a3t_projects', { action: 'update', namespace, ...changes }),
  remove: (namespace: string) => projectFlow('flow_a3t_projects', { action: 'delete', namespace }),
  /** Move a personal project to an org. `dry_run` (the default) reports what
   *  would move and what outside the project refers to it. */
  move: (namespace: string, to_org: string, dry_run = true) =>
    projectFlow('flow_a3t_projects', { action: 'move', namespace, to_org, dry_run }),
};

/// Who else may use a project — read, clone, run, never change. `kind` labels
/// it: community (any org's), or shared / training (the platform orgs').
export type Exposure = { audience: 'none' | 'orgs' | 'public'; orgs?: string[]; kind?: 'community' | 'shared' | 'training' };

/// Publish into an exposed project, or clone something exposed into your own:
/// FlowR copies it (secrets stay server-side) if you may read the source and
/// change the target.
export const shareApi = {
  copy: (p: { kind: 'flow' | 'resource' | 'trigger'; from: string; name?: string; id?: string; to: string }) =>
    projectFlow('flow_a3t_share', p),
};

/// A flow's releases: list them, and roll the active one back or forward.
export const releasesApi = {
  versions: (namespace: string, name: string) => projectFlow('flow_a3t_releases', { action: 'versions', namespace, name }),
  activate: (namespace: string, name: string, version: string) => projectFlow('flow_a3t_releases', { action: 'activate', namespace, name, version }),
};

/** A new person's first run (`a3t/flow_a3t_onboarding`): `start` gives someone
 *  who signed up with Google, GitHub or LinkedIn their handle and their demo
 *  project, and is a no-op for everyone else; it answers their onboarding. */
export interface Onboarding { user_id: string; handle: string; project: string; step: string; created_at?: string }
export const onboardingApi = {
  start: (who: { email?: string; name?: string }) =>
    projectFlow('flow_a3t_onboarding', { action: 'start', ...who }) as Promise<{ ok: boolean; data?: { onboarding: Onboarding | null; created?: boolean }; error?: string }>,
};

export const profileApi = {
  get: () => projectFlow('flow_a3t_profile', { action: 'get' }),
  claim: (handle: string, email?: string, name?: string) => projectFlow('flow_a3t_profile', { action: 'claim', handle, email, name }),
  /** Change your handle: every personal project <old>-<name> moves to <new>-<name>.
   *  A preview (what would move, and who else refers to it) unless `dry_run` is false. */
  rename: (handle: string, dry_run = true) => projectFlow('flow_a3t_profile', { action: 'rename', handle, dry_run }) as
    Promise<{ ok: boolean; data?: { from: string; to?: string; moves: { from: string; to: string; flows: string[]; resources: string[]; triggers: string[]; external_references: string[] }[] }; error?: string }>,
};

export const orgsApi = {
  list: () => projectFlow('flow_a3t_orgs', { action: 'list' }),
  /** The creator becomes the org's first admin; email/name label that row. */
  create: (org: string, display_name: string, creator?: { email?: string; name?: string }) =>
    projectFlow('flow_a3t_orgs', { action: 'create', org, display_name, ...creator }),
  remove: (org: string) => projectFlow('flow_a3t_orgs', { action: 'delete', org }),
  setMember: (org: string, user: { user_id: string; email?: string; name?: string }, role: OrgRole) =>
    projectFlow('flow_a3t_orgs', { action: 'set_member', org, role, ...user }),
  removeMember: (org: string, user_id: string) => projectFlow('flow_a3t_orgs', { action: 'remove_member', org, user_id }),
  setRuntime: (org: string, runtime: 'isolated' | 'shared') => projectFlow('flow_a3t_orgs', { action: 'set_runtime', org, runtime }),
  /** Sign-in per org (.ai/A3T_ORG_SSO_SPEC.md); an empty idp_alias turns it off. */
};

/// Everyone who can be added to an org or project: local users and, in EE, the
/// identity provider's. Ids are what the server knows a signed-in user as.
export type DirectoryUser = { id: string; email: string; name: string; source: 'local' | 'sso' };
export async function loadDirectory(): Promise<DirectoryUser[]> {
  const out: DirectoryUser[] = [];
  try {
    const local = await execFlow('flow_a3t_users', 'a3t', { input: { action: 'list', org_id: 'org-default' } }, { silent: true });
    const rows = Array.isArray(local.data) ? local.data : (local.data?.rows ?? []);
    // One entry per id: an install that seeded twice has duplicate rows.
    for (const u of rows) if (u?.id && !out.some((x) => x.id === u.id)) out.push({ id: u.id, email: u.email ?? '', name: u.name ?? '', source: 'local' });
  } catch { /* not allowed, or no local users */ }
  try {
    // The full IdP list is InfoSec's; a project owner or org admin gets the
    // narrower directory (id, name, email) to pick members from.
    let sso = await idp.users();
    if (!sso.ok && sso.status === 403) sso = await request('/directory/users', { method: 'GET' });
    for (const u of sso.ok ? (sso.data?.users ?? []) : []) {
      if (u?.id && !out.some((x) => x.email && x.email === u.email)) out.push({ id: u.id, email: u.email ?? u.username ?? '', name: u.name ?? u.username ?? '', source: 'sso' });
    }
  } catch { /* CE, or no one to pick from */ }
  return out;
}

// ── Executions (run history — persisted in the storage backend) ──
export const executions = {
  /** Recent runs, newest-first. Optional namespace/name filter + limit. */
  list: (opts: { limit?: number; namespace?: string; name?: string } = {}) =>
    mcpCall('list_executions', {
      ...(opts.limit ? { limit: opts.limit } : {}),
      ...(opts.namespace ? { namespace: opts.namespace } : {}),
      ...(opts.name ? { name: opts.name } : {}),
    }),
  /** Full status + input/output/error for one instance. */
  get: (instanceId: string) => mcpCall('get_execution_status', { instance_id: instanceId }),
};

/** Runs on the durable engine store: list, read, start, debug, re-run. */
export const runsApi = {
  list: (opts: { namespace?: string; namespaces?: string[]; name?: string; status?: string[]; limit?: number; cursor?: string } = {}) =>
    mcpCall('list_runs', opts),
  get: (runId: string) => mcpCall('get_run', { run_id: runId }),
  journal: (runId: string, afterSeq = 0) => mcpCall('get_run_journal', { run_id: runId, after_seq: afterSeq }),
  start: (args: { namespace: string; name: string; input?: any; debug?: boolean; breakpoints?: Breakpoint[]; pause_on_start?: boolean }) =>
    mcpCall('start_run', args),
  debug: (runId: string, command: DebugCommand, stepKey?: string) =>
    mcpCall('debug_run', { run_id: runId, command, ...(stepKey ? { step_key: stepKey } : {}) }),
  setBreakpoints: (runId: string, breakpoints: Breakpoint[]) => mcpCall('set_breakpoints', { run_id: runId, breakpoints }),
  editInput: (runId: string, stepKey: string, input: any) => mcpCall('edit_step_input', { run_id: runId, step_key: stepKey, input }),
  cancel: (runId: string, reason?: string) => mcpCall('cancel_run', { run_id: runId, ...(reason ? { reason } : {}) }),
  rerun: (runId: string, opts: { from_seq?: number; input?: any; debug?: boolean; breakpoints?: Breakpoint[] } = {}) =>
    mcpCall('rerun_run', { run_id: runId, ...opts }),
  /// A CloudEvent into a project: wakes the runs whose `listen` it completes.
  sendEvent: (namespace: string, event: any) => mcpCall('send_event', { namespace, event }),
};
export type Breakpoint = { step_key: string; when?: 'before' | 'after' | 'on_error'; condition?: string; hit?: number; enabled?: boolean };
export type DebugCommand = 'continue' | 'step_over' | 'step_into' | 'step_out' | 'run_to' | 'stop';

// ── Audit / decision log (EE — durable in ADB EPISODIC, AUD-1) ──
/// Server-side filters (exact values) and paging: pass the answer's
/// `next_before_ms` as `before_ms` for the next page. `q` ranks by meaning.
/// GOV-10: the agent inventory (an org's, or every org's for platform InfoSec).
export type InventoryRow = {
  id: string; name: string; project: string; org: string; owner: string; status: string; template: string;
  model: any; mcp_servers: string[]; tools: any; keys_live: number; keys_total: number; own_policy: boolean; rules: number;
  role_ceiling: string[] | null; egress: string[] | null; last_activity: string | null; created_at: string; risk: 'high' | 'medium' | 'low'; why: string;
};
/// One agent as Security sees it: keys, effective access (decided by policy, as
/// the agent acting for its owner), and what changed.
export type AgentAccess = { kind: string; what: string; decision: { state: 'allowed' | 'blocked' | 'needs approval' | 'reached'; by?: string[]; why?: string; approver?: string | null } };
export type AgentSecurityView = {
  agent: InventoryRow; keys: AgentKey[]; access: AgentAccess[];
  changes: { at: string; what: string; by?: any; approved_by?: any; changed?: string[] | null; version?: string; key?: string }[];
  acts_as: { own_key: string; ceiling: string[] | null; outside: string };
  policy: { set: boolean; rules: string[] };
};
export const agentSecurity = {
  get: (id: string) => request<AgentSecurityView>(`/security/agents/${encodeURIComponent(id)}`, { method: 'GET' }),
  revokeKeys: (id: string) => request<{ agent_id: string; revoked: number }>(`/security/agents/${encodeURIComponent(id)}/keys/revoke`, { method: 'POST' }),
};
export const agentInventory = (org?: string) =>
  request<{ count: number; high: number; medium: number; low: number; agents: InventoryRow[] }>(`/security/agents${org ? `?org=${encodeURIComponent(org)}` : ''}`, { method: 'GET' });

/// Every role, in one table (ID-1): a3t/policies/roles.yaml.
export const securityRoles = () => request<{ version: number; roles: any[] }>('/security/roles', { method: 'GET' });

/// A policy file set that stopped compiling: what is wrong and what it closed.
export type PolicyBroken = { kind: 'org' | 'agent'; owner: string; org?: string | null; errors: string[]; closed: string[]; since: string };

export type AuditQuery = { org?: string; project?: string; agent?: string; principal?: string; action?: string; decision?: string; since_ms?: number; before_ms?: number; q?: string; limit?: number };
export interface AuditPage { count: number; records: any[]; people?: Record<string, PersonName>; scope: string; orgs?: string[]; next_before_ms?: number | null; aql?: string; source?: string }
/// GOV-11: access reviews of an org.
export type AccessReview = { id: string; name: string; status: 'open' | 'closed'; created_by: string; created_at: string; closed_at?: string; items: number; pending: number; revoked: number };
export type AccessReviewItem = { id: string; kind: 'org_role' | 'project_role' | 'agent_key'; subject: string; detail: string; target: any; decision: 'pending' | 'keep' | 'revoke'; decided_by?: string; decided_at?: string };
export const accessReviews = {
  list: (org: string) => request<{ reviews: AccessReview[] }>(`/security/orgs/${encodeURIComponent(org)}/reviews`, { method: 'GET' }),
  create: (org: string, name: string) => request<{ id: string }>(`/security/orgs/${encodeURIComponent(org)}/reviews`, { method: 'POST', body: JSON.stringify({ name }) }),
  get: (org: string, id: string) => request<{ review: AccessReview; items: AccessReviewItem[] }>(`/security/orgs/${encodeURIComponent(org)}/reviews/${encodeURIComponent(id)}`, { method: 'GET' }),
  decide: (org: string, id: string, item: string, decision: 'keep' | 'revoke', note = '') =>
    request(`/security/orgs/${encodeURIComponent(org)}/reviews/${encodeURIComponent(id)}/items/${encodeURIComponent(item)}`, { method: 'POST', body: JSON.stringify({ decision, note }) }),
  close: (org: string, id: string) => request(`/security/orgs/${encodeURIComponent(org)}/reviews/${encodeURIComponent(id)}/close`, { method: 'POST' }),
};

/// AUD-4: an org's decision chains, checked (gaps, edits, anchors).
export type AuditVerify = { ok: boolean; records: number; chains: number; unchained: number; gaps: any[]; edits: any[]; broken_links: any[]; anchors_checked: number; anchor_mismatch: any[]; note: string };

/// A person as the console names them (GET /people/names, and the decision log's `people`).
export type PersonName = { name: string; email: string; handle: string };
export const peopleApi = {
  /** Names for user ids: yourself, whoever shares an org or project with you (InfoSec: anyone). */
  names: (ids: string[]) => request<{ people: Record<string, PersonName> }>(`/people/names?${new URLSearchParams({ ids: ids.join(',') })}`, { method: 'GET' }),
};

export const audit = {
  verify: (org: string, days = 7) => request<AuditVerify>(`/security/audit/verify?${new URLSearchParams({ org, days: String(days) })}`, { method: 'GET' }),
  query: (q: AuditQuery = {}) => {
    const p = new URLSearchParams();
    for (const [k, v] of Object.entries(q)) if (v !== undefined && v !== null && v !== '') p.set(k, String(v));
    // The people its decisions name come with it: kept, so each shows by name.
    return request<AuditPage>(`/security/audit?${p}`, { method: 'GET' }).then((r) => { if (r.ok) rememberPeople(r.data?.people); return r; });
  },
  /** Most-recent decisions, newest first. */
  recent: (limit = 100, denialsOnly = false, project?: string) =>
    audit.query({ limit, decision: denialsOnly ? 'deny' : undefined, project }),
};

export const state = {
  get: (key: string) => mcpCall('get_state', { key }),
  set: (key: string, value: any, ttlSecs?: number) =>
    mcpCall('set_state', { key, value, ...(ttlSecs ? { ttl_secs: ttlSecs } : {}) }),
};

// ── EE security policies (Cedar) ──
// Cedar policies are stored as `type: cedar` registry resources; the operate
// surface (list/reload/test) is served by flowr-server's /security/policies*.
/** The flows and resources that name a resource (`<ns>/<name>`), among those you can see. */
export const resourceUsedBy = (ns: string, name: string) =>
  request<{ flows: { namespace: string; name: string; version: string }[]; resources: { namespace: string; name: string; type: string }[] }>(
    `/registry/resources/${encodeURIComponent(ns)}/${encodeURIComponent(name)}/used-by`, { method: 'GET' });

export interface PolicyTestBody {
  principal: { kind: string; user_id?: string; roles?: string[]; agent_id?: string; service_id?: string };
  action: string;
  resource: { type: string; id: string; attributes?: Record<string, any> };
  attributes?: Record<string, any>;
  draft_policies?: string[];
  include_registry?: boolean;
  /** The project the draft would be saved in (none: a platform policy). */
  draft_namespace?: string;
}
/** Public edition probe — {edition:'ce'|'ee', enforcing, policy_hook, features}. */
export const getEdition = () => request('/edition', { method: 'GET' }, false);

export const securityPolicies = {
  /** The baseline policy pack the server enforces, and its version. */
  baseline: () => request<{ cedar: string; version: string }>('/security/baseline', { method: 'GET' }),
  /** Policy files that no longer compile and what they closed (GOV-4). */
  health: () => request<{ broken: PolicyBroken[]; count: number }>('/security/policy-health', { method: 'GET' }),
  /** List saved Cedar policy resources with their source. */
  list: () => request('/security/policies', { method: 'GET' }),
  /** Hot-reload the active policy set — no pod restart. Validate-before-swap. */
  reload: () => request('/security/policies/reload', { method: 'POST' }),
  /** Dry-run a decision against baseline (+registry, +draft). No mutation. */
  test: (body: PolicyTestBody) =>
    request('/security/policies/test', { method: 'POST', body: JSON.stringify(body) }),
  /** Create a new Cedar policy (registry resource, SoD-gated). */
  save: (namespace: string, name: string, cedar: string, description?: string) =>
    request('/registry/resources', {
      method: 'POST',
      body: JSON.stringify({ name, namespace, type: 'cedar', config: { cedar, description } }),
    }),
  /** Update an existing Cedar policy's source (SoD-gated; type keyed off stored resource). */
  update: (namespace: string, name: string, cedar: string, description?: string) =>
    request(`/registry/resources/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}`, {
      method: 'PUT',
      body: JSON.stringify({ cedar, description }),
    }),
  /** Delete a Cedar policy (SoD-gated). */
  remove: (namespace: string, name: string) =>
    request(`/registry/resources/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}`, { method: 'DELETE' }),
};

// ── Runtime console (deployments, pause/resume, runtime state, metrics) ──
const enc = encodeURIComponent;
export const opsApi = {
  /** Every runtime with its deployments, live activity and host metrics. */
  overview: () => request('/ops/overview', { method: 'GET' }),
  probe: (id: string) => request(`/ops/deployments/${enc(id)}/probe`, { method: 'GET' }),
  /** pause | resume | restart | undeploy. `reason` is shown to whoever finds it paused. */
  deployment: (id: string, action: 'pause' | 'resume' | 'restart' | 'undeploy' | 'terminate', reason?: string) =>
    request(`/ops/deployments/${enc(id)}/${action}`, { method: 'POST', body: JSON.stringify(reason ? { reason } : {}) }),
  /** hibernate | pause | resume — admin only. */
  runtime: (name: string, action: 'hibernate' | 'pause' | 'resume') =>
    request(`/ops/runtimes/${enc(name)}/${action}`, { method: 'POST' }),
  /** What terminating a runtime would do (changes nothing). */
  terminatePlan: (name: string) => request(`/ops/runtimes/${enc(name)}/terminate`, { method: 'GET' }),
  /** Terminate: cancel its runs, remove it, reschedule what was deployed there. */
  terminate: (name: string) =>
    request(`/ops/runtimes/${enc(name)}/terminate`, { method: 'POST', body: JSON.stringify({ confirm: name }) }),
  pausedResponse: (name: string, status: 503 | 404) =>
    request(`/ops/runtimes/${enc(name)}/paused-response`, { method: 'PUT', body: JSON.stringify({ status }) }),
};

/** `GET /canvas/agents/:id`: what deploying one agent involves. */
export interface AgentDeployView {
  agent: { id: string; name: string; project: string; agentRef: string; flowRef: string };
  canvas: { namespace: string; name: string; summary: any; spec: any } | null;
  placement: { placedRuntime: string | null; matched: boolean; mode: string; namespace: string; error?: string } | null;
  deployment: { id: string; runtime: string; state: string; canvas: string; mode: string; deployedAt: string; deployedBy: string } | null;
  /** The one space every instance reads and writes, as its turns resolve it: its own
   *  (`own`), the namespace its turn flow names (`agent`: its id), none (`off`:
   *  ephemeral), or set by a turn flow of its own (`flow`). */
  memory: { resource: string | null; namespace: string | null; own: boolean; source: 'own' | 'agent' | 'off' | 'flow'; defaultNamespace?: string };
  presets: { namespace: string; name: string; description: string; mode: string; scaling: any; session: string }[];
}

// ── Canvas / deployment (flow deployment metadata) ──
export const canvasApi = {
  /** List registered runtime pools (type_ref=runtime resources, typed). */
  runtimes: () => request('/canvas/runtimes', { method: 'GET' }),
  /** Dry-run: resolve a flow's effective canvas + the runtime it maps to. */
  placement: (ns: string, name: string) =>
    request(`/canvas/flows/${encodeURIComponent(ns)}/${encodeURIComponent(name)}/placement`, { method: 'GET' }),
  /** Deploy a flow (CE: logical placement; EE: controller orchestration). */
  deploy: (ns: string, name: string) =>
    request(`/canvas/flows/${encodeURIComponent(ns)}/${encodeURIComponent(name)}/deploy`, { method: 'POST' }),
  /** Deploy a stored canvas by name (a flow's or an agent's). */
  deployResource: (ns: string, name: string) =>
    request(`/canvas/canvases/${encodeURIComponent(ns)}/${encodeURIComponent(name)}/deploy`, { method: 'POST' }),
  // ── Agents are deploy targets: each through a canvas of its own ──
  /** An agent's deployment: its canvas, where it lands, its live record, its one memory space, the presets. */
  agent: (id: string) => request<AgentDeployView>(`/canvas/agents/${encodeURIComponent(id)}`, { method: 'GET' }),
  /** Make or change an agent's canvas: `spec` replaces it, `from` copies a preset's shape. */
  putAgent: (id: string, body: { spec?: any; from?: string } = {}) =>
    request<AgentDeployView>(`/canvas/agents/${encodeURIComponent(id)}`, { method: 'PUT', body: JSON.stringify(body) }),
  /** Deploy an agent (its canvas made first, from the body, when it has none). */
  deployAgent: (id: string, body: { spec?: any; from?: string } = {}) =>
    request<any>(`/canvas/agents/${encodeURIComponent(id)}/deploy`, { method: 'POST', body: JSON.stringify(body) }),
  /** Live deployment status from the A3T controller (EE); empty in CE. */
  deployments: () => request('/canvas/deployments', { method: 'GET' }),
  /** The published CanvasSpec JSON Schema (single source for authoring/verification). */
  schema: () => request('/canvas/schema', { method: 'GET' }),
  /** Runtime pools are registry resources — reuse registry CRUD to manage them. */
  createRuntime: (namespace: string, name: string, cfg: { labels?: Record<string,string>; namespace?: string; url?: string; default?: boolean }) =>
    request('/registry/resources', { method: 'POST', body: JSON.stringify({ name, namespace, type: 'runtime', config: cfg }) }),

  // ── Canvases are type_ref=canvas registry resources (config = the canvas spec) ──
  /** List saved canvases. */
  list: () => request('/registry/resources?type=canvas', { method: 'GET' }),
  /** Create a canvas. */
  create: (namespace: string, name: string, spec: any) =>
    request('/registry/resources', { method: 'POST', body: JSON.stringify({ name, namespace, type: 'canvas', config: spec }) }),
  /** Update a canvas's spec. */
  update: (namespace: string, name: string, spec: any) =>
    request(`/registry/resources/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}`, { method: 'PUT', body: JSON.stringify(spec) }),
  /** Delete a canvas. */
  remove: (namespace: string, name: string) =>
    request(`/registry/resources/${encodeURIComponent(namespace)}/${encodeURIComponent(name)}`, { method: 'DELETE' }),
  /** List flows + agents (palette for the designer). */
  flows: () => request('/registry/resources?type=workflow', { method: 'GET' }),
  /** Every registry resource — what a canvas can depend on. */
  resources: () => request('/registry/resources', { method: 'GET' }),
};

/** Files: browse a storage resource (s3, minio, gcs, azure, ftp) — read only. */
export const storageApi = {
  list: (ns: string, name: string, prefix = '') =>
    request(`/storage/${encodeURIComponent(ns)}/${encodeURIComponent(name)}/list?prefix=${encodeURIComponent(prefix)}`, { method: 'GET' }),
  preview: (ns: string, name: string, path: string) =>
    request(`/storage/${encodeURIComponent(ns)}/${encodeURIComponent(name)}/preview?path=${encodeURIComponent(path)}`, { method: 'GET' }),
};

// ── EE IdP administration (Keycloak) ──
export interface IdpNewUser {
  username: string; email?: string; password: string; name?: string; temporary?: boolean; roles?: string[];
}
export interface IdpUpdateUser {
  name?: string; email?: string; enabled?: boolean; password?: string; temporary?: boolean; roles?: string[];
}
/** A SuperAdmin acting as a user or a role: a short-lived token for them
 *  (FlowR impersonate.rs; the decision log records the SuperAdmin too). */
export const impersonateApi = (body: ({ user_id: string } | { role: string }) & { reason: string }) =>
  request<{ access_token: string; expires_in: number; user: { id: string; email: string; name: string; role: string; org_id: string }; act: { sub: string; email: string } }>(
    '/auth/impersonate', { method: 'POST', body: JSON.stringify(body) });

/** One way someone reaches a project (see flowr-server people.rs). */
export type PeopleCapacity = 'owner' | 'developer' | 'operator' | 'viewer' | 'org-admin' | 'org-securityadmin' | 'org-member' | 'superadmin' | 'security-admin' | 'exposed';
export interface ProjectPerson { id: string; email: string; name: string; account: boolean; access: 'write' | 'run' | 'read' | 'audit'; capacities: PeopleCapacity[]; you: boolean }
export interface ProjectPeople {
  namespace: string; kind: 'personal' | 'org' | 'platform' | 'legacy'; owner: string; private: boolean;
  you: { capacities: PeopleCapacity[]; access: string; sees_all: boolean };
  total: number; offset: number; people: ProjectPerson[];
  groups: { group: string; capacity: 'everyone' | 'exposed'; access: string }[];
  idp_error?: string | null;
}
export interface AuditPerson {
  id: string; email: string; name: string; enabled: boolean; account: boolean; roles: string[]; realm_roles: string[];
  orgs: { org: string; role: string }[];
  projects: { namespace: string; access: string; capacities: PeopleCapacity[] }[];
}
export interface AuditPeople {
  count: number; users: AuditPerson[];
  projects: { namespace: string; kind: string; owner: string; private: boolean; everyone: boolean; people: number }[];
  orgs: string[]; org?: string | null; idp_error?: string | null;
}
export const people = {
  /** Who can reach a project, and how — what you see depends on your place in it. */
  ofProject: (ns: string, opts: { q?: string; capacity?: string; offset?: number; limit?: number } = {}) => {
    const qs = new URLSearchParams();
    for (const [k, v] of Object.entries(opts)) if (v !== undefined && v !== '') qs.set(k, String(v));
    const tail = qs.toString();
    return request<ProjectPeople>(`/projects/${encodeURIComponent(ns)}/people${tail ? `?${tail}` : ''}`, { method: 'GET' });
  },
  /** Everyone, their platform roles, orgs and project access (SuperAdmin / SecurityAdmin);
   *  with `org`, that org's members and who reaches its projects (also its own
   *  admins and security admins; no platform roles then). */
  audit: (org?: string) => request<AuditPeople>(`/security/people${org ? `?org=${encodeURIComponent(org)}` : ''}`, { method: 'GET' }),
};

/// An org's policy files (policies/, roles/, access/ YAML), kept as files in
/// A3T's database: every save is a version; each file is switched on or off.
export interface OrgPolicyFile { path: string; kind: string; content: string; version: string; updated_at: string; enforced: boolean }
export interface OrgPolicyFiles { org: string; projects: string[]; files: OrgPolicyFile[] }
/// Who may change an org's policies and identity, who approves, its time zone.
export interface OrgGovernance { policy_lock: 'both' | 'security'; identity_lock: 'both' | 'security'; approver: 'securityadmin' | 'admin'; timezone: string | null }
export interface OrgSettings {
  org: string; four_eyes: boolean; pending: number; governance: OrgGovernance;
  /// The caller: platform | securityadmin | admin | member | ''.
  my_role: string; can_govern: boolean; can_approve: boolean;
}
export interface OrgPolicyFileDetail {
  org: string; path: string;
  file: { kind: string; content: string; version: string; updated_at: string; enforced: boolean } | null;
  history: { version: string; action: 'create' | 'save' | 'delete' | 'on' | 'off' | string; content: string; by: string; at: string }[];
}
/// A check of the org's enforced files with drafts in place: nothing is saved.
export interface OrgPolicyCheck { ok: boolean; checked: string[]; errors?: string[]; compiled?: any }
const orgBase = (org: string) => `/security/orgs/${encodeURIComponent(org)}`;
export type OrgIdp = {
  org: string;
  redirect_uri?: string;
  sso: { idp_alias?: string; domains?: string[]; issuer?: string; client_id?: string; groups_claim?: string; connected_by?: string; connected_at?: string } | null;
  scim: { on: boolean; since?: string | null; base_url: string; users: number; deactivated: number };
};
export const orgPolicy = {
  files: (org: string) => request<OrgPolicyFiles>(`${orgBase(org)}/files`, { method: 'GET' }),
  file: (org: string, path: string) => request<OrgPolicyFileDetail>(`${orgBase(org)}/file?path=${encodeURIComponent(path)}`, { method: 'GET' }),
  /// Saved only if the org's enforced files still work with it (422 + `errors` otherwise).
  /// `shadow`: a new (or switched-off) rule file goes straight into shadow mode, never enforced.
  save: (org: string, path: string, content: string, opts: { shadow?: boolean } = {}) =>
    request<{ path: string; version: string; changed: boolean; enforced: boolean; shadow?: boolean; pending?: boolean; message?: string }>(`${orgBase(org)}/file?path=${encodeURIComponent(path)}`, { method: 'PUT', body: JSON.stringify({ content, ...(opts.shadow ? { shadow: true } : {}) }) }),
  remove: (org: string, path: string) => request(`${orgBase(org)}/file?path=${encodeURIComponent(path)}`, { method: 'DELETE' }),
  validate: (org: string, files: { path: string; content: string }[] = [], removed: string[] = []) =>
    request<OrgPolicyCheck>(`${orgBase(org)}/validate`, { method: 'POST', body: JSON.stringify({ files, removed }) }),
  /// Which files are enforced (the rest stay kept, switched off). Refused
  /// (422, `errors`) if those files don't work on their own.
  setEnforced: (org: string, enforced: string[]) =>
    request<{ org: string; enforced: number; off: number; switched: number; errors?: string[]; pending?: boolean; message?: string }>(`${orgBase(org)}/files/enforced`, { method: 'PUT', body: JSON.stringify({ enforced }) }),
  /// GOV-2: run a switched-off rule file in shadow mode (evaluated and logged, not enforced).
  setShadow: (org: string, path: string, shadow: boolean) =>
    request<{ shadow: boolean }>(`${orgBase(org)}/files/shadow`, { method: 'PUT', body: JSON.stringify({ path, shadow }) }),
  /// GOV-2: replay a change against the org's last `days` of decisions.
  replay: (org: string, change: { files?: { path: string; content: string }[]; removed?: string[]; switch_on?: string[]; days?: number }) =>
    request<ReplayResult>(`${orgBase(org)}/replay`, { method: 'POST', body: JSON.stringify(change) }),
  /// AUD-6: how long its decisions are kept (0: forever), and its legal hold.
  /// ID-10: the org's own identity provider (connected by its admins) and SCIM.
  idp: (org: string) => request<OrgIdp>(`${orgBase(org)}/idp`, { method: 'GET' }),
  connectIdp: (org: string, body: { issuer: string; client_id: string; client_secret?: string; groups_claim?: string; domains?: string[]; display_name?: string }) =>
    request<{ ok: boolean; idp_alias: string; issuer: string; domains: string[]; groups_claim: string }>(`${orgBase(org)}/idp`, { method: 'PUT', body: JSON.stringify(body) }),
  disconnectIdp: (org: string) => request(`${orgBase(org)}/idp`, { method: 'DELETE' }),
  newScimToken: (org: string) => request<{ token: string; base_url: string; note: string }>(`${orgBase(org)}/scim/token`, { method: 'POST' }),
  scimOff: (org: string) => request(`${orgBase(org)}/scim/token`, { method: 'DELETE' }),
  retention: (org: string) => request<{ retention_days: number; legal_hold: boolean }>(`${orgBase(org)}/retention`, { method: 'GET' }),
  setRetention: (org: string, body: { retention_days?: number; legal_hold?: boolean }) =>
    request<{ retention_days?: number; legal_hold?: boolean; pending?: boolean; message?: string }>(`${orgBase(org)}/retention`, { method: 'PUT', body: JSON.stringify(body) }),
  /// GOV-3: the org's second approver for policy changes.
  settings: (org: string) => request<OrgSettings>(`${orgBase(org)}/settings`, { method: 'GET' }),
  /// Who governs the org (its security admins and the platform's change it).
  setGovernance: (org: string, g: Partial<OrgGovernance>) =>
    request<{ org: string; governance: OrgGovernance }>(`${orgBase(org)}/settings`, { method: 'PUT', body: JSON.stringify(g) }),
  setFourEyes: (org: string, four_eyes: boolean) =>
    request<{ four_eyes?: boolean; changed?: boolean; pending?: boolean; message?: string }>(`${orgBase(org)}/settings`, { method: 'PUT', body: JSON.stringify({ four_eyes }) }),
  changes: (org: string) => request<{ org: string; four_eyes: boolean; changes: PolicyChange[] }>(`${orgBase(org)}/changes`, { method: 'GET' }),
  approve: (org: string, id: string, note = '') =>
    request<{ approved: boolean; errors?: string[] }>(`${orgBase(org)}/changes/${encodeURIComponent(id)}/approve`, { method: 'POST', body: JSON.stringify({ note }) }),
  reject: (org: string, id: string, note = '') =>
    request(`${orgBase(org)}/changes/${encodeURIComponent(id)}/reject`, { method: 'POST', body: JSON.stringify({ note }) }),
};

/// What a replay found (GOV-2): the decisions that would flip.
export type ReplayResult = {
  days: number; read: number; replayed: number; skipped: number; flipped: number; unchanged: number; note: string;
  flips: { ts_ms: number; principal: string; on_behalf_of?: string; agent?: string; action: string; resource: string; project?: string;
    before: string; after: string; policy_ids: string[]; reason?: string }[];
};

/// A policy change held for a second approver (GOV-3).
export type PolicyChange = {
  id: string; target: 'file' | 'agent' | 'settings'; op: string; subject: string; summary: string;
  by: string; at: string; status: 'pending' | 'approved' | 'rejected' | 'withdrawn';
  decided_by?: string; decided_at?: string; note?: string; payload?: any; can_decide?: boolean;
};

export const idp = {
  /** Is Keycloak admin configured + reachable? */
  status: () => request('/security/idp/status', { method: 'GET' }),
  /** List realm users. */
  users: () => request('/security/idp/users', { method: 'GET' }),
  /** One user's detail + roles (for edit). */
  getUser: (id: string) => request(`/security/idp/users/${encodeURIComponent(id)}`, { method: 'GET' }),
  /** Create a user in the IdP realm and assign roles. */
  createUser: (u: IdpNewUser) =>
    request('/security/idp/users', { method: 'POST', body: JSON.stringify(u) }),
  /** Update a user (partial: profile / password / roles). */
  updateUser: (id: string, u: IdpUpdateUser) =>
    request(`/security/idp/users/${encodeURIComponent(id)}`, { method: 'PUT', body: JSON.stringify(u) }),
  /** Delete a user. */
  deleteUser: (id: string) =>
    request(`/security/idp/users/${encodeURIComponent(id)}`, { method: 'DELETE' }),
};

// ── Global progress + notifications ──

import { messages } from '$lib/core/status/messages';

import { actionKind, begin, end, openConnection, reached, requestKind } from '$lib/core/status/activity';

// ── Shared exec helper: execute_flow + poll for result ──

/// A failure the A3T base handled (UX ST-1) reaches the console as the engine's
/// text, e.g. "Workflow execution failed. … - Error: raised error
/// [https://a3t.io/errors/input]: Couldn't do that: name is required". Show the
/// person only the plain message; anything else is returned unchanged.
export function plainError(raw: string): string {
  const m = /raised error \[https:\/\/a3t\.io\/errors\/[a-z]+\]: ([\s\S]*)$/.exec(raw ?? '');
  return m ? m[1].trim() : raw;
}

// ── The A3T control plane: platform flows are tools of the A3T agents ──
// Plan "A3T control plane as A3T agents": the dash reads and changes A3T through
// the A3T agents' tools (FlowR AT-1, POST /agents/{agent}/tools/{tool}), not by
// running platform flows itself. A call still names the flow and its action; this
// table says which agent owns the flow and how the tool is named
// (tool_a3t_<object>_<action>). `wrap`: the flow reads its arguments from `.input`.
const A3T_TOOLS: Record<string, { agent: string; obj: string; wrap: boolean; dflt?: string }> = {
  flow_a3t_agents: { agent: 'agent_a3t_agents', obj: 'agent', wrap: true },
  flow_a3t_agent_control: { agent: 'agent_a3t_agents', obj: 'agent', wrap: false },
  flow_a3t_templates: { agent: 'agent_a3t_templates', obj: 'template', wrap: true },
  flow_a3t_projects: { agent: 'agent_a3t_projects', obj: 'project', wrap: false, dflt: 'list' },
  flow_a3t_orgs: { agent: 'agent_a3t_projects', obj: 'org', wrap: false, dflt: 'list' },
  flow_a3t_profile: { agent: 'agent_a3t_projects', obj: 'profile', wrap: false, dflt: 'get' },
  flow_a3t_onboarding: { agent: 'agent_a3t_projects', obj: 'onboarding', wrap: false, dflt: 'get' },
  flow_a3t_users: { agent: 'agent_a3t_projects', obj: 'user', wrap: true },
  flow_a3t_resources: { agent: 'agent_a3t_resources', obj: 'resource', wrap: true },
  flow_a3t_settings: { agent: 'agent_a3t_resources', obj: 'setting', wrap: true },
  flow_a3t_canvas: { agent: 'agent_a3t_runtime', obj: 'canvas', wrap: true },
  flow_a3t_releases: { agent: 'agent_a3t_runtime', obj: 'release', wrap: false, dflt: 'versions' },
  flow_a3t_audit: { agent: 'agent_a3t_governance', obj: 'audit', wrap: true },
  flow_a3t_early_access: { agent: 'agent_a3t_governance', obj: 'early_access', wrap: true, dflt: 'list' },
  flow_a3t_knowledge: { agent: 'agent_a3t_knowledge', obj: 'knowledge', wrap: true },
};
/// Flows that are one tool, whatever their input.
const A3T_ONE_TOOL: Record<string, { agent: string; tool: string }> = {
  flow_a3t_error_log: { agent: 'agent_a3t_governance', tool: 'tool_a3t_error_list' },
  flow_a3t_share: { agent: 'agent_a3t_runtime', tool: 'tool_a3t_share' },
  flow_a3t_resource_test: { agent: 'agent_a3t_resources', tool: 'tool_a3t_resource_test' },
};

/// The agent, tool and arguments for a call to a platform flow, or null when the
/// flow is not one of the A3T agents' tools.
export function a3tToolFor(flow: string, input: any): { agent: string; tool: string; args: Record<string, any> } | null {
  const one = A3T_ONE_TOOL[flow];
  if (one) {
    const { action: _a, ...args } = (input?.input ?? input ?? {}) as Record<string, any>;
    return { agent: one.agent, tool: one.tool, args };
  }
  const m = A3T_TOOLS[flow];
  if (!m) return null;
  const src = ((m.wrap ? input?.input : input) ?? {}) as Record<string, any>;
  const { action, ...args } = src;
  const act = (action as string | undefined) ?? m.dflt;
  if (!act) return null;
  let tool = `tool_a3t_${m.obj}_${act}`;
  if (flow === 'flow_a3t_agents' && act === 'create') tool = 'tool_a3t_agent_record_create';
  if (flow === 'flow_a3t_agent_control' && act === 'get') tool = 'tool_a3t_agent_describe';
  return { agent: m.agent, tool, args };
}

/// Call one of an agent's tools on its control plane (AT-1). Answers the tool's output.
/// An agent's memory space, versions and memory branches (FlowR's /agents/{id}/…).
/// The space is the namespace its memory lives in on the org's ADB — the agent's
/// id, where the core agent keeps it; versions and branches need it registered.
export type AgentSecurity = {
  agent_id: string; project: string; version: string | null;
  reach: { hosts?: string[]; mcp?: string[]; llm?: string[]; memory?: string[]; subflows?: string[] } | null;
  bound_to: { model: any; mcp_servers: any; enabled_tools: any };
  policy: { set: boolean; rules: string[]; source: string | null; updated_by: string | null; can_edit: boolean;
    /** Its rules as the Cedar the engine enforces for this agent. */
    cedar?: string | null;
    /** The policies of the agents it inherits from (applied to it too). */
    inherited?: { from: string; rules: string[]; source: string; cedar: string | null }[];
    history: { version: string; action: string; by: string; at: string }[] };
  note: string;
};
export type CatalogueEntry = { id: string; label: string; tools?: string[]; actions?: string[]; enforced_by?: string; note?: string };
/** Every permission a rule can name (a3t/policies/catalogue.yaml). */
export const securityCatalogue = () => request<{ verbs: Record<string, string>; permissions: CatalogueEntry[] }>('/security/catalogue');

const ag = (id: string, rest = '') => `/agents/${encodeURIComponent(id)}${rest}`;

/** Right to erasure (UAT A4): forget a person or a subject in an agent's memory or a project's. */
export type EraseAsk = { by: 'person' | 'subject'; target: string; mentions?: boolean; reason?: string; confirm?: boolean };
export type ErasePlace = { namespace: string; kind: 'agent' | 'branch' | 'project' | 'person'; agent: string | null; total: number;
  counts?: Record<string, number>; forgotten?: Record<string, number>; remaining?: Record<string, number> };
export type EraseReceipt = { id: string; at: string; status: 'done' | 'incomplete'; total: number; remaining: number; reason: string; note: string;
  requested_by: { user: string; role: string; impersonated_by: string | null }; places: ErasePlace[];
  scope?: { kind: string; project: string; agent?: string | null }; by?: string; target?: string };
export type EraseAnswer = { scope: { kind: 'agent' | 'project'; project: string; agent: string | null }; by: 'person' | 'subject';
  target: { user_id?: string; email?: string | null; subject?: string }; mentions: boolean; role: string;
  preview?: boolean; places?: ErasePlace[]; total?: number; receipt?: EraseReceipt; receipt_error?: string };
export type EraseScope = { agent: string } | { project: string };
const eraseBase = (s: EraseScope) => 'agent' in s ? ag(s.agent, '/memory') : `/projects/${encodeURIComponent(s.project)}/memory`;
export const memoryErasure = {
  /** Without `confirm`, a preview: how many records each memory space holds. */
  erase: (s: EraseScope, ask: EraseAsk) => request<EraseAnswer>(`${eraseBase(s)}/erase`, { method: 'POST', body: JSON.stringify(ask) }),
  receipts: (s: EraseScope) => request<{ erasures: EraseReceipt[] }>(`${eraseBase(s)}/erasures`),
};
export const agentSpaceApi = {
  memory: (id: string) => request<{ namespace: string | null; own: boolean; resource: string }>(ag(id, '/memory')),
  register: (id: string) => request(ag(id, '/memory'), { method: 'PUT', body: JSON.stringify({ namespace: id }) }),
  versions: (id: string) => request<{ versions: AgentVersion[] }>(ag(id, '/versions')),
  makeVersion: (id: string, note: string) => request<AgentVersion>(ag(id, '/versions'), { method: 'POST', body: JSON.stringify({ note }) }),
  branches: (id: string) => request<{ branches: MemoryBranch[] }>(ag(id, '/branches')),
  branch: (id: string, name: string) => request<MemoryBranch>(ag(id, '/branches'), { method: 'POST', body: JSON.stringify({ name }) }),
  dropBranch: (id: string, name: string) => request(ag(id, `/branches/${encodeURIComponent(name)}`), { method: 'DELETE' }),
  conflicts: (id: string, name: string) => request<any>(ag(id, `/branches/${encodeURIComponent(name)}/conflicts`)),
  merge: (id: string, name: string, body: Record<string, unknown>) => request<any>(ag(id, `/branches/${encodeURIComponent(name)}/merge`), { method: 'POST', body: JSON.stringify(body) }),
  /// Its keys: tokens for its data plane. A new key is returned once (`key`).
  keys: (id: string) => request<{ keys: AgentKey[] }>(ag(id, '/keys')),
  /// ID-5: a key expires (`expires_in_days`, default 90, at most 365).
  makeKey: (id: string, name: string, expires_in_days = 90) => request<AgentKey & { key: string }>(ag(id, '/keys'), { method: 'POST', body: JSON.stringify({ name, expires_in_days }) }),
  /// ID-5: a new key in its place; the old one keeps working for `grace_hours` (default 24), then expires.
  rotateKey: (id: string, keyId: string, grace_hours = 24) =>
    request<AgentKey & { key: string; old_expires_at: string }>(ag(id, `/keys/${encodeURIComponent(keyId)}/rotate`), { method: 'POST', body: JSON.stringify({ grace_hours }) }),
  revokeKey: (id: string, keyId: string) => request(ag(id, `/keys/${encodeURIComponent(keyId)}`), { method: 'DELETE' }),
  /// RT-5, the kill switch: blocked, and its runs in flight cancelled on every pod.
  kill: (id: string, reason: string) => request<{ blocked: boolean; was: string; cancelled_runs: string[] }>(ag(id, '/kill'), { method: 'POST', body: JSON.stringify({ reason }) }),
  /** The agent's security profile: what it reaches, what it is bound to, its own rules. */
  security: (id: string) => request<AgentSecurity>(ag(id, '/security')),
  /** Save the agent's own policy (a kind: a3t/policy file); checked before it is saved. */
  savePolicy: (id: string, policy: string) => request<{ rules: string[] }>(ag(id, '/policy'), { method: 'PUT', body: JSON.stringify({ policy }) }),
  dropPolicy: (id: string) => request(ag(id, '/policy'), { method: 'DELETE' }),
  promote: (id: string, name: string, newAgent: { id: string; name: string }) => request<any>(ag(id, `/branches/${encodeURIComponent(name)}/promote`), { method: 'POST', body: JSON.stringify({ new_agent: newAgent }) }),
};
export interface AgentVersion { version: string; template: { id: string; version: string }; memory: { namespace: string; tag: string } | null; note: string; created_by: string; created_at: string }
export interface AgentKey { id: string; name: string; prefix: string; created_by: string; created_at: string; last_used_at: string; revoked_at: string; expires_at?: string; rotated_from?: string }
export interface MemoryBranch { id: string; name: string; parent: string; created_by: string; point_ts: number }

export async function agentTool(agent: string, tool: string, args: Record<string, any> = {}): Promise<ApiResponse> {
  const r = await request<any>(`/agents/${encodeURIComponent(agent)}/tools/${encodeURIComponent(tool)}`, { method: 'POST', body: JSON.stringify(args) });
  return r.ok ? { ...r, data: r.data?.output } : r;
}

export async function execFlow(
  flowName: string,
  namespace: string,
  input: Record<string, any>,
  /// `memoryBranch`: run it on that memory branch of the agents it calls (AC-6).
  opts: { maxPolls?: number; pollInterval?: number; silent?: boolean; memoryBranch?: string } = {},
): Promise<{ ok: boolean; data?: any; error?: string }> {
  const maxPolls = opts.maxPolls ?? 20;
  const pollInterval = opts.pollInterval ?? 500;
  const silent = opts.silent ?? false;

  // Remap per-action flow names to consolidated CRUD flows
  // e.g. "flow_a3t_templates-list" → flow "flow_a3t_templates" with input.action = "list"
  const actionMatch = flowName.match(/^(flow_a3t_(?:templates|agents|canvas|resources|users|audit))-(list|get|create|update|delete)$/);
  let actualFlowName = flowName;
  let actualInput = input;
  if (actionMatch) {
    actualFlowName = actionMatch[1];
    // Wrap input with action ONLY if not already wrapped
    if (!input?.input?.action) {
      actualInput = { input: { action: actionMatch[2], ...input } };
    }
  }

  // A platform flow is a tool of an A3T agent: call it there (an agent tool runs
  // on main, so a run on a memory branch goes to execute_flow, which carries it).
  const routed = opts.memoryBranch ? null : a3tToolFor(actualFlowName, actualInput);
  if (routed) {
    const r = await agentTool(routed.agent, routed.tool, routed.args);
    if (!r.ok) {
      const err = plainError(r.error ?? `${routed.tool} failed`);
      if (!silent) messages.error(err, { source: flowName });
      return { ok: false, error: err };
    }
    return { ok: true, data: r.data };
  }

  // One span over the whole call: the polls in between keep it busy.
  const span = begin(actionKind(actualInput?.input?.action));

  try {
    // Step 1: Execute
    const execRes = await mcpCall('execute_flow', { name: actualFlowName, namespace, input: actualInput, ...(opts.memoryBranch ? { memory_branch: opts.memoryBranch } : {}) });
    if (!execRes.ok) {
      end(span, false);
      const err = plainError(execRes.error ?? `Failed to execute ${flowName}`);
      if (!silent) messages.error(err, { source: flowName });
      return { ok: false, error: err };
    }

    // Step 2: Use the result if the server already has it.
    //
    // execute_flow waits for the flow and returns "Workflow execution completed
    // … Output:\n<json>". This used to be discarded: the client took only the
    // instance id, slept 500 ms, then asked again — paying a fixed half second
    // plus a second round trip on every page load, for an answer it already had.
    const text = typeof execRes.data === 'string' ? execRes.data : '';
    if (/Status:\s*completed/i.test(text)) {
      const out = text.split(/\nOutput:\n/)[1];
      if (out !== undefined) {
        try {
          const parsed = JSON.parse(out);
          // A null output used to yield the whole status object (`d.output ?? d`
          // below); keep that by letting it fall through to the poll.
          if (parsed !== null) {
            end(span);
            return { ok: true, data: parsed };
          }
        } catch { /* unexpected shape — fall back to polling below */ }
      }
    }
    const match = text.match(/Instance ID:\s*`?([0-9a-f-]+)`?/);
    const instanceId = match?.[1];

    if (!instanceId) {
      end(span, !!(execRes.data?.rows || execRes.data?.output));
      if (execRes.data?.rows || execRes.data?.output) {
        return { ok: true, data: execRes.data };
      }
      const err = 'No instance ID in response';
      if (!silent) messages.error(err, { source: flowName });
      return { ok: false, error: err };
    }

    // Step 3: Still running (a long flow outlived the server's wait) — poll.
    // Check first, then wait: sleeping BEFORE the first check added a fixed
    // delay even when the answer was already there.
    for (let i = 0; i < maxPolls; i++) {
      if (i > 0) await new Promise(r => setTimeout(r, pollInterval));
      const statusRes = await mcpCall('get_execution_status', { instance_id: instanceId });
      if (!statusRes.ok) continue;
      const d = statusRes.data;
      if (d?.status === 'Completed' || d?.status === 'completed') {
        end(span);
        return { ok: true, data: d.output ?? d };
      }
      if (d?.status === 'Failed' || d?.status === 'failed') {
        end(span, false);
        const err = plainError(d.error ?? `${flowName} failed`);
        if (!silent) messages.error(err, { source: flowName });
        return { ok: false, error: err };
      }
    }

    end(span, false);
    console.log(`[execFlow] ${flowName} TIMED OUT after ${maxPolls} polls`);
    const err = `${flowName} timed out`;
    if (!silent) messages.error(err, { source: flowName });
    return { ok: false, error: err };

  } catch (e) {
    end(span, false);
    const err = String(e);
    if (!silent) messages.error(err, { source: flowName });
    return { ok: false, error: err };
  }
}


// ── Live agent token stream (SSE over fetch) ──
//
// Uses fetch + ReadableStream rather than EventSource because EventSource cannot
// send an Authorization header, and putting the bearer token in the query string
// would leak it into access logs and browser history.
//
// `afterSeq` resumes an interrupted stream: the server replays anything newer
// before switching to live chunks, so a reconnect loses nothing.
export function streamChat(
  sessionId: string,
  handlers: {
    onToken?: (text: string) => void;
    onTool?: (name: string) => void;
    onDone?: (finalContent: string) => void;
    onSeq?: (seq: number) => void;
  },
  afterSeq = 0,
): { close: () => void } {
  const ctrl = new AbortController();
  const closeConn = openConnection();
  ctrl.signal.addEventListener('abort', closeConn);

  (async () => {
    try {
      const headers: Record<string, string> = { Accept: 'text/event-stream' };
      if (accessToken) headers['Authorization'] = `Bearer ${accessToken}`;
      const res = await fetch(
        `${API_BASE}/chat/stream/${encodeURIComponent(sessionId)}?after=${afterSeq}`,
        { headers, signal: ctrl.signal },
      );
      if (!res.ok || !res.body) return;

      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buf = '';
      let ev: { id?: string; event?: string; data: string[] } = { data: [] };

      const dispatch = () => {
        if (!ev.event && ev.data.length === 0) return;
        const data = ev.data.join('\n');
        if (ev.id) handlers.onSeq?.(Number(ev.id));
        if (ev.event === 'token') handlers.onToken?.(data);
        else if (ev.event === 'tool') handlers.onTool?.(data);
        else if (ev.event === 'done') handlers.onDone?.(data);
        ev = { data: [] };
      };

      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        buf += decoder.decode(value, { stream: true });
        let nl: number;
        while ((nl = buf.indexOf('\n')) >= 0) {
          const line = buf.slice(0, nl).replace(/\r$/, '');
          buf = buf.slice(nl + 1);
          if (line === '') { dispatch(); continue; }   // blank line ends an event
          if (line.startsWith(':')) continue;          // keep-alive comment
          const c = line.indexOf(':');
          const field = c < 0 ? line : line.slice(0, c);
          const val = c < 0 ? '' : line.slice(c + 1).replace(/^ /, '');
          if (field === 'id') ev.id = val;
          else if (field === 'event') ev.event = val;
          else if (field === 'data') ev.data.push(val);
        }
      }
      dispatch();
    } catch {
      // Aborted or network drop — the caller falls back to polling + rehydration.
    } finally {
      closeConn();
    }
  })();

  return { close: () => ctrl.abort() };
}

/// Server-side conversation history for a session (the agent persists it under
/// `agent:session:<id>` with a TTL). Used to rehydrate after a navigation so a
/// reply that landed while the page was unmounted is not lost.
// ── Chat sessions (server-owned, so history follows the user across devices) ──
//
// The transcripts have always been in LanceDB, but the *list* of conversations
// used to live only in one browser's localStorage, so signing in elsewhere showed
// an empty sidebar. These three read the owner-scoped index the agent maintains.

export type ChatSessionSummary = {
  session_id: string;      // full server id, "<agent>:<clientId>"
  title: string;
  message_count: number;
  updated_at: string;
};

/// The signed-in user's conversations with any agent, newest first. Never
/// another user's: the server reads only the caller's own index.
export async function fetchChatSessions(): Promise<ChatSessionSummary[]> {
  const res = await request<{ sessions: ChatSessionSummary[] }>('/chat/sessions');
  if (!res.ok || !Array.isArray(res.data?.sessions)) return [];
  return res.data!.sessions;
}

/// The A3T UI agent: who AI Chat talks to.
export const UI_AGENT = 'agent_a3t_assistant';

/// Is this one of AI Chat's own conversations? AI Chat mints `session-…` ids and
/// talks to the platform's agents only: the UI agent, a platform agent a
/// SuperAdmin picked (`agent_a3t_…`, `agent_system_…`), or no agent at all (the
/// assistant before it had a record). An agent's Chat tab (`try-…`), a designer's
/// AI tab (`designer-…`) and the rules editor (`ask-…`) talk through the same
/// /chat, but those are the agent's or the editor's, not AI Chat's.
export function isAiChatSession(serverId: string): boolean {
  const i = serverId.indexOf(':');
  const agent = i < 0 ? '' : serverId.slice(0, i);
  const id = i < 0 ? serverId : serverId.slice(i + 1);
  return id.startsWith('session-') && (agent === '' || /^agent_(a3t|system)_[a-z0-9_]+$/.test(agent));
}

/// AI Chat's conversations, newest first.
export async function fetchAiChatSessions(): Promise<ChatSessionSummary[]> {
  return (await fetchChatSessions()).filter((s) => isAiChatSession(s.session_id));
}

/// One transcript as renderable turns. 404 covers both "no such session" and
/// "not yours" — the server does not distinguish, on purpose.
export async function fetchChatSession(
  serverSessionId: string,
): Promise<{ role: string; content: string }[]> {
  const res = await request<{ messages: { role: string; content: string }[] }>(
    `/chat/sessions/${encodeURIComponent(serverSessionId)}`);
  if (!res.ok || !Array.isArray(res.data?.messages)) return [];
  return res.data!.messages;
}

/// Delete a conversation server-side. Sessions have no TTL, so this is the only
/// thing that removes one.
export async function deleteChatSession(serverSessionId: string): Promise<boolean> {
  const res = await request(`/chat/sessions/${encodeURIComponent(serverSessionId)}`,
    { method: 'DELETE' });
  return res.ok;
}

// ── Permissions answered in a conversation ──
//
// What the user allowed or declined when the agent asked. Session-scoped and
// server-owned, so they are the same on every device the conversation opens on.

export interface SessionPermission {
  key: string;
  action: string;
  resource_type: string;
  /// The tool, qualified by MCP server where there is one (`server/tool`).
  resource_id: string;
  verdict: 'granted' | 'denied';
  scope: 'once' | 'session' | 'agent';
  reason: string;
  decided_by: string;
  decided_at_ms: number;
  remaining_uses?: number | null;
}

export async function listSessionPermissions(sessionId: string): Promise<SessionPermission[]> {
  const res = await request<{ permissions: SessionPermission[] }>(
    `/chat/sessions/${encodeURIComponent(sessionId)}/permissions`);
  return res.ok && res.data?.permissions ? res.data.permissions : [];
}

/// Reopen a refusal. This does NOT grant it: the agent asks again next time it
/// needs the tool, so the permission is still given with the context of a real
/// request rather than by a stray click in a list.
export async function liftPermission(sessionId: string, key: string): Promise<boolean> {
  const res = await request<{ lifted: boolean }>(
    `/chat/sessions/${encodeURIComponent(sessionId)}/permissions/lift`,
    { method: 'POST', body: JSON.stringify({ key }) });
  return !!(res.ok && res.data?.lifted);
}

/// Approvals this conversation is currently blocked on.
///
/// The agent streams the question as a data part, but a stream frame is a
/// one-shot: miss it — a reload, a dropped connection, a client that started
/// listening a moment late — and the run stays suspended with nothing on screen
/// to answer. The pending list is server-held state, so it is the reliable
/// source; the stream frame just makes the card appear instantly when it works.
export interface PendingApproval {
  request_id: string;
  tool: string;
  server?: string | null;
  arguments?: any;
  reason?: string;
  scopes?: string[];
}

export async function listPendingApprovals(): Promise<PendingApproval[]> {
  const res = await request<{ inputs: any[] }>('/inputs');
  if (!res.ok || !Array.isArray(res.data?.inputs)) return [];
  return res.data.inputs
    // Deliberately NOT filtered by session. Matching the conversation key meant
    // agreeing on it across the route, the server-side transcript row and the
    // agent-prefixed id the runtime uses — and any mismatch silently hid the
    // card, leaving a suspended agent with no way to be answered. A pending
    // approval always belongs to a run this user started, and answering one they
    // are not the approver for is refused server-side, so showing every pending
    // question is both safe and far harder to get wrong.
    .filter((i) => i?.request_type === 'authz')
    .map((i) => ({
      request_id: i.id,
      tool: i.context?.tool ?? 'a tool',
      server: i.context?.server ?? null,
      arguments: i.context?.arguments,
      reason: i.context?.reason ?? i.message ?? '',
      scopes: Array.isArray(i.options) ? i.options : ['once', 'session'],
    }));
}

/// Answer a pending approval. The agent is suspended on this request id and
/// resumes as soon as the answer lands.
export async function answerApproval(
  requestId: string,
  allow: boolean,
  scope: 'once' | 'session',
): Promise<boolean> {
  const res = await request(`/inputs/${encodeURIComponent(requestId)}`, {
    method: 'POST',
    body: JSON.stringify({ allow, scope }),
  });
  return res.ok;
}

/// The approvals inbox (GOV-7): every question waiting on a person — from a
/// chat, a flow's agent, a trigger or an API call — with what it would do.
export interface InboxItem {
  id: string;
  title: string;
  tool: string;
  server?: string | null;
  arguments?: any;
  reason: string;
  agent: string;
  approver?: string | null;
  onBehalfOf?: string | null;
  owner?: string | null;
  project?: string | null;
  rule?: string | null;
  session?: string | null;
  scopes: string[];
  createdAt?: string | null;
  expiresAt?: string | null;
  /** Durable (journaled run, survives restarts) or in this FlowR only. */
  durable: boolean;
  /** The server's word on whether the caller may answer it (a rule names a role, not a person). */
  canAnswer?: boolean;
}

export const approvalsApi = {
  async pending(): Promise<{ ok: boolean; items: InboxItem[]; error?: string }> {
    const res = await request<{ inputs: any[] }>('/inputs');
    if (!res.ok) return { ok: false, items: [], error: res.error };
    const items = (res.data?.inputs ?? []).filter((i: any) => i?.request_type === 'authz').map((i: any): InboxItem => ({
      id: i.id ?? i.request_id,
      title: i.title ?? `Allow ${i.context?.tool ?? 'a tool'}?`,
      tool: i.context?.tool ?? 'a tool',
      server: i.context?.server ?? null,
      arguments: i.context?.arguments,
      reason: i.context?.reason ?? i.message ?? '',
      agent: String(i.agent_id ?? '').replace(/^agent:/, ''),
      approver: i.context?.approver ?? null,
      canAnswer: typeof i.can_answer === 'boolean' ? i.can_answer : undefined,
      onBehalfOf: i.context?.on_behalf_of ?? null,
      owner: i.context?.agent_owner ?? null,
      project: i.context?.namespace ?? null,
      rule: i.context?.rule ?? null,
      session: i.context?.session_id ?? null,
      scopes: Array.isArray(i.options) ? i.options : ['once'],
      createdAt: i.created_at ?? null,
      expiresAt: i.expires_at ?? null,
      durable: !!i.run_id,
    }));
    items.sort((a, b) => String(b.createdAt ?? '').localeCompare(String(a.createdAt ?? '')));
    return { ok: true, items };
  },
  /// Answer one. Only its approver may; anyone else is told it does not exist.
  answer(id: string, allow: boolean, scope: 'once' | 'session', reason?: string) {
    return request(`/inputs/${encodeURIComponent(id)}`, {
      method: 'POST',
      body: JSON.stringify({ allow, scope, ...(reason ? { reason } : {}) }),
    });
  },
};

// ── Pins (per user, server-side so they follow you across devices) ──

export type PinMap = Record<string, string[]>;

export async function fetchPins(): Promise<PinMap> {
  const res = await request<{ pins: PinMap }>('/ui/pins');
  return res.ok && res.data?.pins ? res.data.pins : {};
}

/// Pin or unpin one item. Returns the whole updated set, so callers never merge.
export async function setPin(kind: string, id: string, pinned: boolean): Promise<PinMap> {
  const res = await request<{ pins: PinMap }>('/ui/pins', {
    method: 'POST', body: JSON.stringify({ kind, id, pinned }),
  });
  return res.ok && res.data?.pins ? res.data.pins : {};
}

export async function fetchAgentHistory(sessionId: string): Promise<{ role: string; content: string }[]> {
  const res = await mcpCall('get_state', { key: `agent:session:${sessionId}` });
  if (!res.ok) return [];
  let v: any = res.data;
  if (v && typeof v === 'object' && 'value' in v) v = (v as any).value;
  if (typeof v === 'string') { try { v = JSON.parse(v); } catch { return []; } }
  const msgs = v?.messages;
  if (!Array.isArray(msgs)) return [];
  // Only user/assistant turns with text are renderable; tool traffic stays internal.
  return msgs
    .filter((m: any) => (m?.role === 'user' || m?.role === 'assistant') && typeof m?.content === 'string' && m.content.trim())
    .map((m: any) => ({ role: m.role, content: m.content }));
}

// ── Webhook chat: POST to an agent's endpoint (trigger), then poll for the result ──
//
// The webhook is fire-and-forget — it returns a delivery ack with the run instance id
// embedded in targets[0] ("workflow:ns/name (INSTANCE_ID)"). We extract it and poll
// get_execution_status for the final output.
/// Post a payload to a webhook trigger's path (`/webhook/<path>`); the answer
/// lists what it started.
export function fireWebhook(path: string, body: unknown) {
  return request(`/webhook${path.startsWith('/') ? '' : '/'}${path}`, { method: 'POST', body: JSON.stringify(body ?? {}) });
}

export async function webhookChat(
  epPath: string,
  body: Record<string, any>,
  opts: { maxPolls?: number; pollInterval?: number } = {},
): Promise<{ ok: boolean; data?: any; error?: string }> {
  const maxPolls = opts.maxPolls ?? 90;
  const pollInterval = opts.pollInterval ?? 1000;
  const span = begin('running');
  try {
    // Clean path form: /webhook/agent/{id}/chat (epPath begins with "/")
    const url = epPath.startsWith('/') ? `/webhook${epPath}` : `/webhook/${epPath}`;
    const post = await request(url, {
      method: 'POST',
      body: JSON.stringify(body),
    });
    if (!post.ok) { end(span, false); return { ok: false, error: post.error ?? `Webhook ${epPath} failed` }; }

    const targets: string[] = post.data?.targets ?? [];
    const m = (targets[0] || '').match(/\(([0-9a-f-]+)\)/);
    const instanceId = m?.[1];
    if (!instanceId) { end(span, false); return { ok: false, error: `No trigger/endpoint for ${epPath}` }; }

    for (let i = 0; i < maxPolls; i++) {
      await new Promise(r => setTimeout(r, pollInterval));
      const st = await mcpCall('get_execution_status', { instance_id: instanceId });
      if (!st.ok) continue;
      const d = st.data;
      if (d?.status === 'Completed' || d?.status === 'completed') { end(span); return { ok: true, data: d.output ?? d }; }
      if (d?.status === 'Failed' || d?.status === 'failed') { end(span, false); return { ok: false, error: d.error ?? 'agent run failed' }; }
    }
    end(span, false);
    return { ok: false, error: 'agent run timed out' };
  } catch (e) {
    end(span, false);
    return { ok: false, error: String(e) };
  }
}
