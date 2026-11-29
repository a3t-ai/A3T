# One rules editor, attached at every level

Decided 29 Nov 2026 (user): every policy item in Security uses the same view and the
same editor — the org Policies view (Rules · Changes · Settings · Files, the sentence
rule editor with Check + 7-day replay + YAML/Cedar) — attached at a level:

| Level | Owner key (`/security/orgs/:key/…`) | Files | Who changes them |
|---|---|---|---|
| Platform | `platform` (read only) | the compiled baseline | nobody (ships with releases) |
| Org | org slug | org_policy_files rows `org = <slug>` | org admins, org security admins, InfoSec |
| Personal space | the user's handle (handles share one space with org slugs) | org_policy_files rows `org = <handle>` | the owner, InfoSec |
| Project | its owner's key, view filtered to the project; new rules default to `applies_to.projects: [ns]` | the owner's files | as its owner |
| Agent | `agent:<id>` | its own policy (`policies/profile.yaml`, agent policy table) + inherited files (read only, `inherited_from`) | `may_change_policy` |

Rules only restrict (baseline permits; files forbid/ask/only/log). Raw project Cedar
resources are retired: the one on vc-dev (qa-operator-support/no-flow-deletes, forbid
only) becomes an owner file. No compatibility shims (vc-dev only).

## Tasks

| # | Task | Status |
|---|---|---|
| PL-1 | Server: personal spaces as policy owners (exists, may_manage, projects, replay by projects, loader) | done (29 Nov, local; not rolled) |
| PL-2 | Server: `agent:<id>` key on files/file/validate/replay (+ enforced/shadow refuse: always on) | done (29 Nov, local; inherited files at `inherited/<ancestor>.yaml`) |
| PL-3 | Server: changes/settings endpoints answer for personal + agent keys (no 404) | done (29 Nov, local; also retention GET) |
| PL-4 | Profile rename moves the handle's policy rows | done (29 Nov: registry op `move_policy_owner`, profile flow 1.2.0; rewrites `applies_to.projects`) |
| PL-5 | UI: PolicyView (Rules/Changes/Settings/Files) extracted from OrgSecurity, props: key, project?, agent? | done (29 Nov, 785a3f1) |
| PL-6 | UI: org, project, agent, baseline items all open PolicyView; Cedar "New policy" → New rule at the level | done (29 Nov, 785a3f1) |
| PL-7 | Migrate qa-operator-support/no-flow-deletes to a file; remove raw Cedar authoring from the UI | done (29 Nov: qa-operator/policies/no-flow-deletes.yaml on vc-dev, Cedar resource deleted) |
| PL-8 | Build, roll flowr to vc-dev, screenshot every level × tab at 844/1440/1920 | done (29 Nov: flowr ee-pl2 on vc-dev; screenshots every level × tab) |
