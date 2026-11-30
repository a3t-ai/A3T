//! call:registry — registry operations a flow can't do through other tasks.
//!
//! `versions` / `activate` list a flow's releases and roll back or forward.
//! `template_specs` reads agent templates' code for rows that point at their flow.
//! `copy` publishes or clones a flow, resource or trigger (read the source, write the target).
//! `move_resources` moves some resources (secrets intact) and repoints references to them.
//! `visible` keeps the items the caller may see. `usage` counts what a namespace holds. `move_namespace` moves every flow, resource and trigger
//! from one namespace to another and rewrites the references inside them
//! (`<from>/name` → `<to>/name`, and `document.namespace`). The A3T project
//! flows use it to move a project from a user to an org; *who* may move what is
//! decided there, from `$context._principal` — this handler is only the
//! mechanism. It runs in-process because copying a resource through the API would
//! return its secrets masked.
//!
//! ```yaml
//! call: registry
//! with:
//!   operation: move_namespace
//!   from: sri-orders
//!   to: acme-orders
//!   dry_run: true      # report what would move and who else refers to it
//! ```
//!
//! The target must be empty. Execution history stays under the old name.
//!
//! `default_llm` makes the model agents get when none is chosen,
//! `a3t/llm_a3t_default`, from the key the installation has: `a3t/sec_a3t_openrouter`
//! (OpenRouter, Claude Sonnet) or else `a3t/sec_a3t_anthropic` (the Anthropic API).
//! One already there is left as it is (an admin may have pointed it at another
//! model; A3T EE points it at its Claude wrapper). No key: an error naming both.
//!
//! `seed` fills a project from a template project (only those in [`SEEDS`]): every
//! flow, resource and trigger is copied, with the template's name in both forms
//! (`a3t-onboarding`, `a3t_onboarding`) replaced by the project's, in item names
//! and inside them — `flow_a3t_onboarding_hello` in `ann-demo` becomes
//! `flow_ann_demo_hello`. Items the project already has are left as they are, so
//! seeding again only adds what is missing. The caller needs write access to the
//! target; the template itself is never shown to them (A3T's onboarding uses it).
//!
//! `rename` gives a resource or a trigger its new ID (a3t/NAMING.md) and rewrites
//! every reference to it: flows (a new patch release, made active), other
//! resources' configs, triggers, and platform-table rows with an `id`; rows it
//! can't rewrite are reported. A preview unless `dry_run` is false; `keep_old`
//! leaves the old resource in place (for the platform database, which FlowR
//! itself names: switch the image, then drop the old one). `create: false`
//! only rewrites references to a copy made earlier; `rewrite: false` only makes
//! the copy (so new releases can point at it before the rest moves).
//!
//! ```yaml
//! call: registry
//! with:
//!   operation: rename
//!   kind: resource          # or trigger (namespace not needed; from = its id)
//!   namespace: a3t
//!   from: claude-cli-max
//!   to: llm_a3t_claude_cli_max
//!   dry_run: true
//! ```
//!
//! ```yaml
//! call: registry
//! with:
//!   operation: seed
//!   from: a3t-onboarding
//!   to: ann-demo
//! ```

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::info;

use flowr_storage::StorageBackend;
use flowr_types::{Resource, WorkflowRecord};
use swf_parser::{NamedTask, Task};
use swf_runtime::context::ExecutionContext;
use swf_runtime::error::{Result, RuntimeError};
use swf_runtime::traits::{TaskHandler, TaskResult};

pub struct RegistryHandler;

fn storage(ctx: &ExecutionContext) -> Result<Arc<dyn StorageBackend>> {
    ctx.storage
        .as_ref()
        .and_then(|s| s.downcast_ref::<Arc<dyn StorageBackend>>().cloned())
        .ok_or_else(|| RuntimeError::Internal("Storage not available".to_string()))
}

fn is_slug_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'
}

/// `text` with every `<from>/` reference that starts a name (not the tail of a
/// longer namespace like `my-<from>/`) and every `namespace: <from>` YAML value
/// pointed at `to`. Returns how many it changed.
pub fn rewrite_refs(text: &str, from: &str, to: &str) -> (String, usize) {
    let needle = format!("{from}/");
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut rest = text;
    while let Some(i) = rest.find(&needle) {
        // The character before the match, in the original text.
        let prev = if i > 0 { rest[..i].chars().last() } else { out.chars().last() };
        out.push_str(&rest[..i]);
        if prev.is_some_and(is_slug_char) {
            out.push_str(&needle);
        } else {
            out.push_str(to);
            out.push('/');
            count += 1;
        }
        rest = &rest[i + needle.len()..];
    }
    out.push_str(rest);

    let mut lines = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim_start();
        let value = trimmed.strip_prefix("namespace:").map(|v| v.trim().trim_matches(|c| c == '"' || c == '\''));
        if value == Some(from) {
            let indent = &line[..line.len() - trimmed.len()];
            lines.push(format!("{indent}namespace: {to}"));
            count += 1;
        } else {
            lines.push(line.to_string());
        }
    }
    let mut joined = lines.join("\n");
    if out.ends_with('\n') {
        joined.push('\n');
    }
    (joined, count)
}

fn rewrite_json(v: &Value, from: &str, to: &str) -> Value {
    match v {
        Value::String(s) if s == from => Value::String(to.to_string()),
        Value::String(s) => Value::String(rewrite_refs(s, from, to).0),
        Value::Array(a) => Value::Array(a.iter().map(|x| rewrite_json(x, from, to)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), rewrite_json(x, from, to))).collect()),
        other => other.clone(),
    }
}

fn mentions(text: &str, from: &str) -> bool {
    rewrite_refs(text, from, "\u{0}").1 > 0
}

async fn move_namespace(storage: &dyn StorageBackend, from: &str, to: &str, dry_run: bool) -> std::result::Result<Value, String> {
    if from.is_empty() || to.is_empty() || from == to {
        return Err("`from` and `to` must be two different namespaces".into());
    }
    let flows = storage.workflows().list(from).await.map_err(|e| e.to_string())?;
    let resources = storage.resources().list(from).await.map_err(|e| e.to_string())?;
    let triggers = storage.triggers().list(Some(from)).await.map_err(|e| e.to_string())?;

    if !storage.workflows().list(to).await.map_err(|e| e.to_string())?.is_empty()
        || !storage.resources().list(to).await.map_err(|e| e.to_string())?.is_empty()
        || !storage.triggers().list(Some(to)).await.map_err(|e| e.to_string())?.is_empty()
    {
        return Err(format!("namespace '{to}' is not empty"));
    }
    if let Some(d) = resources.iter().find(|r| r.type_ref == "deployment") {
        return Err(format!("'{from}' has a live deployment ({}); undeploy it first", d.name));
    }

    // Who outside the project refers to it — their references would break.
    let mut external = Vec::new();
    for ns in storage.workflows().namespaces().await.unwrap_or_default() {
        if ns == from { continue; }
        for f in storage.workflows().list(&ns).await.unwrap_or_default() {
            if let Ok(rec) = storage.workflows().get(&ns, &f.name).await {
                if mentions(&rec.raw_yaml, from) { external.push(format!("flow {ns}/{}", f.name)); }
            }
        }
    }
    for ns in storage.resources().namespaces().await.unwrap_or_default() {
        if ns == from { continue; }
        for r in storage.resources().list(&ns).await.unwrap_or_default() {
            if mentions(&r.config.to_string(), from) { external.push(format!("resource {ns}/{}", r.name)); }
        }
    }

    let report = json!({
        "from": from, "to": to, "dry_run": dry_run,
        "flows": flows.iter().map(|f| f.name.clone()).collect::<Vec<_>>(),
        "resources": resources.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
        "triggers": triggers.iter().filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(String::from)).collect::<Vec<_>>(),
        "external_references": external,
    });
    if dry_run {
        return Ok(report);
    }

    // Copy everything first, then remove the originals: a failure part-way
    // leaves a duplicate to clean up, never a loss.
    let mut records: Vec<WorkflowRecord> = Vec::new();
    for f in &flows {
        let rec = storage.workflows().get(from, &f.name).await.map_err(|e| e.to_string())?;
        let (yaml, _) = rewrite_refs(&rec.raw_yaml, from, to);
        let mut moved = WorkflowRecord::from_yaml_owned(&yaml, rec.metadata.owner.clone()).map_err(|e| format!("flow {}: {e}", f.name))?;
        moved.metadata.enabled = rec.metadata.enabled;
        records.push(moved);
    }
    let mut copies: Vec<Resource> = Vec::new();
    for r in &resources {
        let full = storage.resources().get(from, &r.name).await.map_err(|e| e.to_string())?;
        let mut copy = Resource::new(full.name.clone(), full.type_ref.clone(), rewrite_json(&full.config, from, to)).with_namespace(to);
        copy.tags = full.tags.clone();
        copy.description = full.description.clone();
        copies.push(copy);
    }
    for rec in records { storage.workflows().register(rec).await.map_err(|e| e.to_string())?; }
    for copy in copies { storage.resources().create(copy).await.map_err(|e| e.to_string())?; }
    for t in &triggers {
        let id = t.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let moved = rewrite_json(t, from, to);
        storage.triggers().delete(&id).await.map_err(|e| e.to_string())?;
        if let Err(e) = storage.triggers().create(moved).await {
            let _ = storage.triggers().create(t.clone()).await; // put it back
            return Err(format!("trigger {id}: {e}"));
        }
    }
    for f in &flows { storage.workflows().delete(from, &f.name).await.map_err(|e| e.to_string())?; }
    for r in &resources { storage.resources().delete(from, &r.name).await.map_err(|e| e.to_string())?; }

    info!(%from, %to, flows = flows.len(), resources = resources.len(), triggers = triggers.len(), "namespace moved");
    Ok(report)
}

/// Move some resources to another namespace, as stored (secret values never
/// leave the server), and point every other resource's references
/// (`<from>/<name>` values, e.g. an LLM's `api_key_ref`) at the new place.
/// Flows that mention them are reported, not changed.
async fn move_resources(storage: &dyn StorageBackend, from: &str, to: &str, names: &[String], dry_run: bool) -> std::result::Result<Value, String> {
    if from == to || names.is_empty() {
        return Err("give `from`, a different `to`, and `names`".into());
    }
    let mut moving = Vec::new();
    for n in names {
        let r = storage.resources().get(from, n).await.map_err(|_| format!("no resource {from}/{n}"))?;
        if storage.resources().get(to, n).await.is_ok() {
            return Err(format!("{to}/{n} already exists"));
        }
        moving.push(r);
    }
    let refs: Vec<(String, String)> = names.iter().map(|n| (format!("{from}/{n}"), format!("{to}/{n}"))).collect();
    fn swap(v: &Value, refs: &[(String, String)], hits: &mut usize) -> Value {
        match v {
            Value::String(s) => match refs.iter().find(|(a, _)| a == s) {
                Some((_, b)) => { *hits += 1; Value::String(b.clone()) }
                None => v.clone(),
            },
            Value::Array(a) => Value::Array(a.iter().map(|x| swap(x, refs, hits)).collect()),
            Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), swap(x, refs, hits))).collect()),
            other => other.clone(),
        }
    }
    // Who refers to them.
    let mut repoint = Vec::new();
    for ns in storage.resources().namespaces().await.unwrap_or_default() {
        for r in storage.resources().list(&ns).await.unwrap_or_default() {
            let mut hits = 0;
            let config = swap(&r.config, &refs, &mut hits);
            if hits > 0 {
                let ns = if ns == from && names.contains(&r.name) { to.to_string() } else { ns.clone() };
                repoint.push((ns, r.name.clone(), config));
            }
        }
    }
    let mut flows = Vec::new();
    for ns in storage.workflows().namespaces().await.unwrap_or_default() {
        for f in storage.workflows().list(&ns).await.unwrap_or_default() {
            if let Ok(rec) = storage.workflows().get(&ns, &f.name).await {
                if refs.iter().any(|(a, _)| rec.raw_yaml.contains(a.as_str())) {
                    flows.push(format!("{ns}/{}", f.name));
                }
            }
        }
    }
    let report = json!({
        "from": from, "to": to, "dry_run": dry_run, "resources": names,
        "repointed": repoint.iter().map(|(ns, n, _)| format!("{ns}/{n}")).collect::<Vec<_>>(),
        "flows_referring": flows,
    });
    if dry_run {
        return Ok(report);
    }
    for r in &moving {
        let mut copy = Resource::new(r.name.clone(), r.type_ref.clone(), r.config.clone()).with_namespace(to);
        copy.tags = r.tags.clone();
        copy.description = r.description.clone();
        storage.resources().create(copy).await.map_err(|e| e.to_string())?;
    }
    for (ns, n, config) in &repoint {
        storage.resources().update(ns, n, config.clone()).await.map_err(|e| format!("{ns}/{n}: {e}"))?;
    }
    for r in &moving {
        storage.resources().delete(from, &r.name).await.map_err(|e| e.to_string())?;
    }
    info!(%from, %to, moved = names.len(), repointed = repoint.len(), "resources moved");
    Ok(report)
}

/// `document.namespace` set to `to`, nothing else touched (block or flow style).
fn with_namespace(yaml: &str, to: &str) -> Option<String> {
    let mut out = Vec::new();
    let mut done = false;
    let mut in_doc = false;
    for line in yaml.lines() {
        if !done && line.starts_with("document:") {
            if let Some(i) = line.find("namespace:") {
                // flow style: document: {dsl: ..., namespace: x, ...}
                let rest = &line[i + "namespace:".len()..];
                let end = rest.find(|c: char| c == ',' || c == '}').unwrap_or(rest.len());
                out.push(format!("{}namespace: {}{}", &line[..i], to, &rest[end..]));
                done = true;
                continue;
            }
            in_doc = true;
        } else if in_doc && !done && line.trim_start().starts_with("namespace:") && line.starts_with("  ") {
            let indent = &line[..line.len() - line.trim_start().len()];
            out.push(format!("{indent}namespace: {to}"));
            done = true;
            continue;
        } else if !line.starts_with(' ') && !line.is_empty() {
            in_doc = false;
        }
        out.push(line.to_string());
    }
    done.then(|| out.join("\n") + "\n")
}

/// Copy a flow, resource or trigger into another project — publishing into an
/// org's exposed project, or cloning something exposed into your own. The caller
/// must be able to read the source and change the target. A copy of something
/// already there replaces it (re-publishing a release). Secrets stay server-side.
async fn copy_item(storage: &dyn StorageBackend, principal: &flowr_policy::Principal, kind: &str, from: &str, item: &str, to: &str) -> std::result::Result<Value, String> {
    use flowr_policy::namespace::{namespace_guard, NsAccess};
    let g = namespace_guard();
    if g.enforcing() {
        if g.access(principal, from).await < NsAccess::Read {
            return Err(format!("no project '{from}' that you can read"));
        }
        if g.access(principal, to).await < NsAccess::Write {
            return Err(format!("copying into '{to}' needs write access there"));
        }
    }
    match kind {
        "flow" => {
            let rec = storage.workflows().get(from, item).await.map_err(|_| format!("no flow {from}/{item}"))?;
            let yaml = with_namespace(&rec.raw_yaml, to).ok_or("the flow has no document.namespace")?;
            let copy = WorkflowRecord::from_yaml_owned(&yaml, Some(principal.id().to_string())).map_err(|e| e.to_string())?;
            // A release is versioned: earlier ones stay (callers pin them with
            // `version:`), and a version already released is never replaced.
            let version = copy.metadata.version.clone();
            if storage.workflows().get_version(to, item, &version).await.is_ok() {
                return Err(format!("{to}/{item} {version} is already released; give the flow a new version to publish it again"));
            }
            storage.workflows().register(copy).await.map_err(|e| e.to_string())?;
            Ok(json!({ "copied": format!("{to}/{item}"), "kind": "flow", "version": version }))
        }
        "resource" => {
            let r = storage.resources().get(from, item).await.map_err(|_| format!("no resource {from}/{item}"))?;
            if storage.resources().get(to, item).await.is_ok() {
                storage.resources().update(to, item, r.config.clone()).await.map_err(|e| e.to_string())?;
            } else {
                let mut copy = Resource::new(r.name.clone(), r.type_ref.clone(), r.config.clone()).with_namespace(to);
                copy.tags = r.tags.clone();
                copy.description = r.description.clone();
                storage.resources().create(copy).await.map_err(|e| e.to_string())?;
            }
            Ok(json!({ "copied": format!("{to}/{item}"), "kind": "resource" }))
        }
        "trigger" => {
            let t = storage.triggers().get(item).await.ok().flatten().ok_or(format!("no trigger {item}"))?;
            if t.get("namespace").and_then(|v| v.as_str()) != Some(from) {
                return Err(format!("trigger {item} is not in {from}"));
            }
            let mut copy = t.clone();
            if let Some(o) = copy.as_object_mut() {
                o.remove("id");
                o.insert("namespace".into(), json!(to));
            }
            // A webhook path is global: the copy answers under the target's prefix.
            if let Some(path) = copy.pointer("/config/path").and_then(|v| v.as_str()).map(String::from) {
                copy["config"]["path"] = json!(format!("/{to}{}", if path.starts_with('/') { path } else { format!("/{path}") }));
            }
            if let Some(targets) = copy.get_mut("targets").and_then(|v| v.as_array_mut()) {
                for tg in targets {
                    if tg.get("namespace").and_then(|v| v.as_str()) == Some(from) {
                        tg["namespace"] = json!(to);
                    }
                }
            }
            let id = storage.triggers().create(copy).await.map_err(|e| e.to_string())?;
            Ok(json!({ "copied": id, "kind": "trigger" }))
        }
        other => Err(format!("can't copy a {other}; flow, resource or trigger")),
    }
}

/// `text` with every whole reference `old` (a `namespace/name`) written as `new`:
/// `a3t/adb` is replaced, `a3t/adb-2` and `xa3t/adb` are not.
pub fn replace_ref(text: &str, old: &str, new: &str) -> (String, usize) {
    // A name goes on with letters, digits, `_`, `-`; a path with `/` before it.
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut out = String::with_capacity(text.len());
    let (mut rest, mut n) = (text, 0);
    while let Some(i) = rest.find(old) {
        out.push_str(&rest[..i]);
        let before = out.chars().last();
        let after = rest[i + old.len()..].chars().next();
        if before.is_some_and(|c| part(c) || c == '/' || c == '.') || after.is_some_and(part) {
            out.push_str(old);
        } else {
            out.push_str(new);
            n += 1;
        }
        rest = &rest[i + old.len()..];
    }
    out.push_str(rest);
    (out, n)
}

fn replace_ref_json(v: &Value, old: &str, new: &str) -> Value {
    match v {
        Value::String(s) => Value::String(replace_ref(s, old, new).0),
        Value::Array(a) => Value::Array(a.iter().map(|x| replace_ref_json(x, old, new)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), replace_ref_json(x, old, new))).collect()),
        other => other.clone(),
    }
}

/// The next patch release: 1.4.2 → 1.4.3 (anything else gets `.1` added).
fn next_patch(v: &str) -> String {
    let mut parts: Vec<String> = v.split('.').map(String::from).collect();
    match parts.last().and_then(|p| p.parse::<u64>().ok()) {
        Some(n) if parts.len() >= 2 => { *parts.last_mut().unwrap() = (n + 1).to_string(); parts.join(".") }
        _ => format!("{v}.1"),
    }
}

/// Rewrite `old` → `new` everywhere it is referred to (see the module docs).
async fn rewrite_everywhere(storage: &dyn StorageBackend, old: &str, new: &str, dry_run: bool) -> std::result::Result<Value, String> {
    let (mut flows, mut resources, mut triggers, mut rows, mut left) = (vec![], vec![], vec![], vec![], vec![]);
    for ns in storage.workflows().namespaces().await.unwrap_or_default() {
        for f in storage.workflows().list(&ns).await.unwrap_or_default() {
            let Ok(rec) = storage.workflows().get(&ns, &f.name).await else { continue };
            let (yaml, n) = replace_ref(&rec.raw_yaml, old, new);
            if n == 0 { continue; }
            let version = next_patch(&rec.metadata.version);
            flows.push(format!("{ns}/{} {} → {version}", f.name, rec.metadata.version));
            if dry_run { continue; }
            let yaml = yaml.replacen(&format!("version: {}", rec.metadata.version), &format!("version: {version}"), 1)
                .replacen(&format!("version: '{}'", rec.metadata.version), &format!("version: '{version}'"), 1)
                .replacen(&format!("version: \"{}\"", rec.metadata.version), &format!("version: \"{version}\""), 1);
            let mut moved = WorkflowRecord::from_yaml_owned(&yaml, rec.metadata.owner.clone()).map_err(|e| format!("flow {ns}/{}: {e}", f.name))?;
            moved.metadata.enabled = rec.metadata.enabled;
            if moved.metadata.version == rec.metadata.version {
                return Err(format!("flow {ns}/{}: could not raise its version {} (write it as version: x.y.z)", f.name, rec.metadata.version));
            }
            storage.workflows().register(moved).await.map_err(|e| e.to_string())?;
            storage.workflows().set_active_version(&ns, &f.name, &version).await.map_err(|e| e.to_string())?;
        }
    }
    for ns in storage.resources().namespaces().await.unwrap_or_default() {
        for r in storage.resources().list(&ns).await.unwrap_or_default() {
            let Ok(full) = storage.resources().get(&ns, &r.name).await else { continue };
            let config = replace_ref_json(&full.config, old, new);
            if config == full.config { continue; }
            resources.push(format!("{ns}/{}", r.name));
            if !dry_run { storage.resources().update(&ns, &r.name, config).await.map_err(|e| e.to_string())?; }
        }
    }
    for t in storage.triggers().list(None).await.unwrap_or_default() {
        let moved = replace_ref_json(&t, old, new);
        if moved == t { continue; }
        let id = t.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        triggers.push(id.clone());
        if dry_run { continue; }
        storage.triggers().delete(&id).await.map_err(|e| e.to_string())?;
        if let Err(e) = storage.triggers().create(moved).await {
            let _ = storage.triggers().create(t.clone()).await;
            return Err(format!("trigger {id}: {e}"));
        }
    }
    let db = crate::platform_db::open_platform_db(storage, Some(crate::handlers::call_lancedb::platform_db_resource()), crate::handlers::call_lancedb::default_platform_db_path()).await;
    for table in db.list_tables().await.unwrap_or_default() {
        let Ok(batches) = db.query(&table, None, 100_000).await else { continue };
        for row in crate::handlers::call_lancedb::batches_to_json(&batches) {
            let moved = replace_ref_json(&row, old, new);
            if moved == row { continue; }
            let Some(id) = row.get("id").and_then(|v| v.as_str()).map(String::from) else {
                left.push(format!("{table}: a row without id"));
                continue;
            };
            rows.push(format!("{table}/{id}"));
            if dry_run { continue; }
            let mut changed = serde_json::Map::new();
            if let (Some(a), Some(b)) = (row.as_object(), moved.as_object()) {
                for (k, v) in b { if a.get(k) != Some(v) { changed.insert(k.clone(), v.clone()); } }
            }
            db.update(&table, &format!("id = '{}'", id.replace('\'', "''")), &changed).await.map_err(|e| format!("{table}/{id}: {e}"))?;
        }
    }
    Ok(json!({ "flows": flows, "resources": resources, "triggers": triggers, "platform_rows": rows, "not_rewritten": left }))
}

#[allow(clippy::too_many_arguments)]
async fn rename_item(storage: &dyn StorageBackend, principal: &flowr_policy::Principal, kind: &str, ns: &str, from: &str, to: &str, dry_run: bool, keep_old: bool, create: bool, rewrite: bool) -> std::result::Result<Value, String> {
    use flowr_policy::namespace::{namespace_guard, NsAccess};
    if from.is_empty() || to.is_empty() || from == to {
        return Err("give `from` and a different `to`".into());
    }
    let g = namespace_guard();
    match kind {
        "resource" => {
            if g.enforcing() && g.access(principal, ns).await < NsAccess::Write {
                return Err(format!("renaming in '{ns}' needs write access there"));
            }
            let full = storage.resources().get(ns, from).await.map_err(|_| format!("no resource {ns}/{from}"))?;
            let exists = storage.resources().get(ns, to).await.is_ok();
            if create && exists {
                return Err(format!("{ns}/{to} already exists"));
            }
            if !create && !exists {
                return Err(format!("{ns}/{to} does not exist yet (rename with create first)"));
            }
            if !dry_run && create {
                let mut copy = Resource::new(to.to_string(), full.type_ref.clone(), full.config.clone()).with_namespace(ns);
                copy.tags = full.tags.clone();
                copy.description = full.description.clone();
                storage.resources().create(copy).await.map_err(|e| e.to_string())?;
            }
            let report = if rewrite { rewrite_everywhere(storage, &format!("{ns}/{from}"), &format!("{ns}/{to}"), dry_run).await? } else { json!(null) };
            if !dry_run && rewrite && !keep_old {
                storage.resources().delete(ns, from).await.map_err(|e| e.to_string())?;
            }
            if !dry_run { info!(%ns, %from, %to, create, rewrite, keep_old, "resource renamed"); }
            Ok(json!({ "kind": "resource", "from": format!("{ns}/{from}"), "to": format!("{ns}/{to}"), "dry_run": dry_run, "kept_old": keep_old, "references": report }))
        }
        "trigger" => {
            let t = storage.triggers().get(from).await.ok().flatten().ok_or(format!("no trigger {from}"))?;
            let tns = t.get("namespace").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            if g.enforcing() && g.access(principal, &tns).await < NsAccess::Write {
                return Err(format!("renaming a trigger in '{tns}' needs write access there"));
            }
            if storage.triggers().get(to).await.ok().flatten().is_some() {
                return Err(format!("a trigger {to} already exists"));
            }
            if !dry_run {
                let mut moved = t.clone();
                moved["id"] = json!(to);
                moved["name"] = json!(to);
                storage.triggers().delete(from).await.map_err(|e| e.to_string())?;
                if let Err(e) = storage.triggers().create(moved).await {
                    let _ = storage.triggers().create(t.clone()).await;
                    return Err(format!("trigger {from}: {e}"));
                }
                info!(%from, %to, "trigger renamed");
            }
            Ok(json!({ "kind": "trigger", "from": from, "to": to, "namespace": tns, "dry_run": dry_run }))
        }
        other => Err(format!("can't rename a {other}; resource or trigger (flows keep their name; agents are renamed by flow_a3t_agent_control)")),
    }
}

/// Template projects `seed` may copy from.
pub const SEEDS: &[&str] = &["a3t-onboarding"];

/// `text` with the template's name, in its dash and underscore forms, replaced by the target's.
fn seed_rename(text: &str, from: &str, to: &str) -> String {
    text.replace(&from.replace('-', "_"), &to.replace('-', "_")).replace(from, to)
}

fn seed_rename_json(v: &Value, from: &str, to: &str) -> Value {
    match v {
        Value::String(s) => Value::String(seed_rename(s, from, to)),
        Value::Array(a) => Value::Array(a.iter().map(|x| seed_rename_json(x, from, to)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), seed_rename_json(x, from, to))).collect()),
        other => other.clone(),
    }
}

async fn seed_project(storage: &dyn StorageBackend, principal: &flowr_policy::Principal, from: &str, to: &str) -> std::result::Result<Value, String> {
    if !SEEDS.contains(&from) {
        return Err(format!("'{from}' is not a template project"));
    }
    if to.is_empty() || to == from {
        return Err("`to` must be another project".into());
    }
    let g = flowr_policy::namespace::namespace_guard();
    if g.enforcing() && g.access(principal, to).await < flowr_policy::namespace::NsAccess::Write {
        return Err(format!("seeding '{to}' needs write access there"));
    }
    let (mut added, mut kept) = (Vec::new(), Vec::new());
    for f in storage.workflows().list(from).await.map_err(|e| e.to_string())? {
        let name = seed_rename(&f.name, from, to);
        if storage.workflows().get(to, &name).await.is_ok() { kept.push(format!("flow {name}")); continue; }
        let rec = storage.workflows().get(from, &f.name).await.map_err(|e| e.to_string())?;
        let yaml = seed_rename(&rec.raw_yaml, from, to);
        let mut copy = WorkflowRecord::from_yaml_owned(&yaml, Some(principal.id().to_string())).map_err(|e| format!("flow {}: {e}", f.name))?;
        copy.metadata.enabled = rec.metadata.enabled;
        storage.workflows().register(copy).await.map_err(|e| e.to_string())?;
        added.push(format!("flow {name}"));
    }
    for r in storage.resources().list(from).await.map_err(|e| e.to_string())? {
        let name = seed_rename(&r.name, from, to);
        if storage.resources().get(to, &name).await.is_ok() { kept.push(format!("resource {name}")); continue; }
        let full = storage.resources().get(from, &r.name).await.map_err(|e| e.to_string())?;
        let mut copy = Resource::new(name.clone(), full.type_ref.clone(), seed_rename_json(&full.config, from, to)).with_namespace(to);
        copy.tags = full.tags.clone();
        copy.description = full.description.as_deref().map(|d| seed_rename(d, from, to));
        storage.resources().create(copy).await.map_err(|e| e.to_string())?;
        added.push(format!("resource {name}"));
    }
    let have: Vec<String> = storage.triggers().list(Some(to)).await.map_err(|e| e.to_string())?
        .iter().filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(String::from)).collect();
    for t in storage.triggers().list(Some(from)).await.map_err(|e| e.to_string())? {
        let mut copy = seed_rename_json(&t, from, to);
        let name = copy.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if have.contains(&name) { kept.push(format!("trigger {name}")); continue; }
        if let Some(o) = copy.as_object_mut() {
            o.insert("id".into(), json!(name));   // its id is its name (a3t/NAMING.md)
            o.insert("namespace".into(), json!(to));
        }
        // A webhook's signing secret is the project's own, never the template's
        // (every seeded project would otherwise accept the others' calls).
        if copy.pointer("/config/secret").is_some_and(|v| !v.is_null()) {
            copy["config"]["secret"] = json!(format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()));
        }
        storage.triggers().create(copy).await.map_err(|e| e.to_string())?;
        added.push(format!("trigger {name}"));
    }
    info!(%from, %to, added = added.len(), kept = kept.len(), "project seeded");
    Ok(json!({ "from": from, "to": to, "added": added, "kept": kept }))
}

/// The model agents get when none is chosen (A3T's flows and console name it).
pub const DEFAULT_LLM: (&str, &str) = ("a3t", "llm_a3t_default");

/// The keys `default_llm` looks for, in order, and the resource each one makes.
fn default_llm_config(key: &str) -> Value {
    match key {
        "sec_a3t_anthropic" => json!({
            "api_url": "https://api.anthropic.com/v1",
            "model": "claude-sonnet-5-5",
            "api_key_ref": "a3t/sec_a3t_anthropic",
            "max_tokens": 8192, "temperature": 0.7,
        }),
        _ => json!({
            "api_url": "https://openrouter.ai/api/v1",
            "model": "anthropic/claude-sonnet-5.5",
            "api_key_ref": format!("a3t/{key}"),
            "max_tokens": 8192, "temperature": 0.7,
        }),
    }
}
const DEFAULT_LLM_KEYS: &[&str] = &["sec_a3t_openrouter", "sec_a3t_anthropic"];

pub async fn default_llm(storage: &dyn StorageBackend, principal: &flowr_policy::Principal) -> std::result::Result<Value, String> {
    use flowr_policy::namespace::{namespace_guard, NsAccess};
    let (ns, name) = DEFAULT_LLM;
    let g = namespace_guard();
    if g.enforcing() && g.access(principal, ns).await < NsAccess::Write {
        return Err(format!("making {ns}/{name} needs write access to '{ns}'"));
    }
    if let Ok(r) = storage.resources().get(ns, name).await {
        return Ok(json!({ "llm": format!("{ns}/{name}"), "kept": true, "model": r.config.get("model") }));
    }
    for key in DEFAULT_LLM_KEYS {
        if storage.resources().get(ns, key).await.is_ok() {
            let config = default_llm_config(key);
            let mut r = Resource::new(name.to_string(), "openai".to_string(), config.clone()).with_namespace(ns);
            r.description = Some(format!("The model agents get when none is chosen (key {ns}/{key})"));
            storage.resources().create(r).await.map_err(|e| e.to_string())?;
            info!(key, "default model made");
            return Ok(json!({ "llm": format!("{ns}/{name}"), "created": true, "key": format!("{ns}/{key}"), "model": config["model"] }));
        }
    }
    Err(format!("no model key: add the secret {ns}/sec_a3t_openrouter (OpenRouter) or {ns}/sec_a3t_anthropic (Anthropic), then run this again"))
}

#[async_trait]
impl TaskHandler for RegistryHandler {
    fn task_type(&self) -> &str {
        "call:registry"
    }

    async fn execute(&self, task: &NamedTask, _input: Value, ctx: &mut ExecutionContext) -> Result<TaskResult> {
        let with = match &task.task {
            Task::Call(c) => c.with.clone().unwrap_or(json!({})),
            _ => return Err(RuntimeError::task_failed(&task.name, "expected call task")),
        };
        let s = |k: &str| with.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        match s("operation").as_str() {
            "move_namespace" => {
                let dry_run = with.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true);
                let store = storage(ctx)?;
                move_namespace(store.as_ref(), &s("from"), &s("to"), dry_run)
                    .await
                    .map(|v| TaskResult::new(v))
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            // Publish into an exposed project, or clone something exposed.
            "rename" => {
                let store = storage(ctx)?;
                let flag = |k: &str, d: bool| with.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
                rename_item(store.as_ref(), &ctx.principal, &s("kind"), &s("namespace"), &s("from"), &s("to"), flag("dry_run", true), flag("keep_old", false), flag("create", true), flag("rewrite", true))
                    .await
                    .map(TaskResult::new)
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            // A personal space renamed: its policy files move to the new handle and
            // follow its moved projects (`moves`: [{from, to}]). Before the profile row changes.
            "move_policy_owner" => {
                let store = storage(ctx)?;
                let moves: Vec<(String, String)> = with.get("moves").and_then(|v| v.as_array()).map(|a| a.iter()
                    .map(|m| (m.get("from").and_then(|v| v.as_str()).unwrap_or_default().to_string(), m.get("to").and_then(|v| v.as_str()).unwrap_or_default().to_string()))
                    .filter(|(f, t)| !f.is_empty() && !t.is_empty()).collect()).unwrap_or_default();
                let dry_run = with.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true);
                crate::org_policy::move_owner(store.as_ref(), &ctx.principal, &s("from"), &s("to"), &moves, dry_run)
                    .await
                    .map(TaskResult::new)
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            // Reload the policy set everywhere (after a change the gate can't see,
            // such as a new agent that inherits its parent's policy). Harmless to repeat.
            "policies_reload" => {
                if let Some(g) = crate::policy_gate::get() { g.changed().await; }
                Ok(TaskResult::new(json!({ "reloaded": true })))
            }
            // An agent's own policy (a kind: a3t/policy file), saved as through
            // PUT /agents/{id}/policy: who may change it, compiled first, reloaded.
            "agent_policy" => {
                let store = storage(ctx)?;
                let r = crate::agent_space::security::save_policy(store.as_ref(), &ctx.principal, &s("agent_id"), &s("policy"), None).await;
                let (saved, resp) = match r { Ok(x) => (true, x), Err(x) => (false, x) };
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap_or_default();
                let v: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                if saved && status.is_success() {
                    Ok(TaskResult::new(v))
                } else {
                    let why = v.get("error").and_then(|e| e.as_str()).map(String::from).unwrap_or_else(|| status.to_string());
                    Err(RuntimeError::task_failed(&task.name, format!("the agent's policy was not saved: {why}")))
                }
            }
            // Branch an agent (POST /agents/{id}/branches), from a flow.
            "agent_branch" => {
                let store = storage(ctx)?;
                let parent = with.get("parent").and_then(|v| v.as_str());
                match crate::agent_space::branch_agent(store.as_ref(), &ctx.principal, &s("agent_id"), &s("name"), parent).await {
                    Ok(v) => Ok(TaskResult::new(v)),
                    Err(resp) => {
                        let status = resp.status();
                        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap_or_default();
                        let v: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                        let why = v.get("error").and_then(|e| e.as_str()).map(String::from).unwrap_or_else(|| status.to_string());
                        Err(RuntimeError::task_failed(&task.name, format!("the branch was not made: {why}")))
                    }
                }
            }
            // UAT F3: a new agent made from another (a fork or clone) carries its memory:
            // `{from, into, memory: none | knowledge | all}` (agent_space::carry_memory).
            "agent_memory_carry" => {
                let store = storage(ctx)?;
                let carry = crate::agent_space::Carry::parse(&s("memory")).map_err(|e| RuntimeError::task_failed(&task.name, e))?;
                match crate::agent_space::carry_memory(store.as_ref(), &ctx.principal, &s("from"), &s("into"), carry).await {
                    Ok(v) => Ok(TaskResult::new(v)),
                    Err(resp) => {
                        let status = resp.status();
                        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap_or_default();
                        let v: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                        let why = v.get("error").and_then(|e| e.as_str()).map(String::from).unwrap_or_else(|| status.to_string());
                        Err(RuntimeError::task_failed(&task.name, format!("its memory was not carried: {why}")))
                    }
                }
            }
            "default_llm" => {
                let store = storage(ctx)?;
                default_llm(store.as_ref(), &ctx.principal)
                    .await
                    .map(TaskResult::new)
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            "seed" => {
                let store = storage(ctx)?;
                seed_project(store.as_ref(), &ctx.principal, &s("from"), &s("to"))
                    .await
                    .map(TaskResult::new)
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            "copy" => {
                let store = storage(ctx)?;
                let item = { let n = s("name"); if n.is_empty() { s("id") } else { n } };
                copy_item(store.as_ref(), &ctx.principal, &s("kind"), &s("from"), &item, &s("to"))
                    .await
                    .map(TaskResult::new)
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            // What the caller may do in project `namespace` (none | read | run |
            // write) and the org that owns it (null: a personal project), for flows
            // that put something into a project the caller names (an agent made in
            // another project or org).
            "project_access" => {
                let ns = s("namespace");
                let g = flowr_policy::namespace::namespace_guard();
                let access = if g.enforcing() { g.access(&ctx.principal, &ns).await } else { flowr_policy::namespace::NsAccess::Write };
                Ok(TaskResult::new(json!({
                    "namespace": ns, "access": crate::access::access_name(access),
                    "org_id": crate::access::project_org(&ns).await,
                })))
            }
            // A flow's releases, and which one callers without a pin get.
            "versions" => {
                let store = storage(ctx)?;
                let (ns, name) = (s("namespace"), s("name"));
                let g = flowr_policy::namespace::namespace_guard();
                if g.enforcing() && g.access(&ctx.principal, &ns).await < flowr_policy::namespace::NsAccess::Read {
                    return Err(RuntimeError::task_failed(&task.name, format!("no flow {ns}/{name} that you can see")));
                }
                let (versions, active) = store.workflows().versions(&ns, &name).await.map_err(|e| RuntimeError::task_failed(&task.name, e.to_string()))?;
                Ok(TaskResult::new(json!({ "namespace": ns, "name": name, "versions": versions, "active": active })))
            }
            // Roll a flow back (or forward) to one of its releases.
            "activate" => {
                let store = storage(ctx)?;
                let (ns, name, version) = (s("namespace"), s("name"), s("version"));
                let g = flowr_policy::namespace::namespace_guard();
                if g.enforcing() && g.access(&ctx.principal, &ns).await < flowr_policy::namespace::NsAccess::Write {
                    return Err(RuntimeError::task_failed(&task.name, format!("activating a release of {ns}/{name} needs write access there")));
                }
                store.workflows().get_version(&ns, &name, &version).await
                    .map_err(|_| RuntimeError::task_failed(&task.name, format!("{ns}/{name} has no release {version}")))?;
                store.workflows().set_active_version(&ns, &name, &version).await.map_err(|e| RuntimeError::task_failed(&task.name, e.to_string()))?;
                Ok(TaskResult::new(json!({ "namespace": ns, "name": name, "active": version })))
            }
            "move_resources" => {
                let dry_run = with.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true);
                let names: Vec<String> = with.get("names").and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
                let store = storage(ctx)?;
                move_resources(store.as_ref(), &s("from"), &s("to"), &names, dry_run)
                    .await
                    .map(TaskResult::new)
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            // The rows the caller may see: `items` (each with `namespace`, and
            // `name` / `type` / `created_by`), `kind` = agent | flow | resource |
            // trigger. Flows that list platform tables (a3t-agents) filter with it.
            "visible" => {
                use flowr_policy::namespace::ItemKind;
                let kind = match s("kind").as_str() {
                    "flow" => ItemKind::Flow,
                    "resource" => ItemKind::Resource,
                    "trigger" => ItemKind::Trigger,
                    _ => ItemKind::Agent,
                };
                let items = with.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                Ok(TaskResult::new(Value::Array(crate::access::filter_items(&ctx.principal, kind, items).await)))
            }
            // The code of agent templates whose catalogue row points at their flow
            // (`spec_yaml: "<namespace>/<tmpl_name>"`): `{refs: [..]}` →
            // `{specs: {ref: {yaml, version}}}`. A built-in template (in the `a3t`
            // or `system` project) is readable by everyone signed in, as the
            // Templates page promises; any other needs read access to its project.
            // Only `tmpl_*` flows; a ref that is missing or not readable is left out.
            "template_specs" => {
                let store = storage(ctx)?;
                let g = flowr_policy::namespace::namespace_guard();
                let refs = with.get("refs").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                let mut specs = serde_json::Map::new();
                for r in refs.iter().filter_map(|v| v.as_str()).take(200) {
                    let Some((ns, name)) = r.split_once('/') else { continue };
                    if !name.starts_with("tmpl_") || specs.contains_key(r) {
                        continue;
                    }
                    let built_in = matches!(ns, "a3t" | "system");
                    if !built_in && g.enforcing() && g.access(&ctx.principal, ns).await < flowr_policy::namespace::NsAccess::Read {
                        continue;
                    }
                    if let Ok(rec) = store.workflows().get(ns, name).await {
                        let version = serde_yaml::from_str::<Value>(&rec.raw_yaml).ok()
                            .and_then(|d| d.get("document").and_then(|x| x.get("version")).map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
                            .unwrap_or_default();
                        specs.insert(r.to_string(), json!({ "yaml": rec.raw_yaml, "version": version }));
                    }
                }
                Ok(TaskResult::new(json!({ "specs": specs })))
            }
            // How much a namespace holds; the delete-project flow refuses a non-empty one.
            "usage" => {
                let store = storage(ctx)?;
                let ns = s("namespace");
                let flows = store.workflows().list(&ns).await.map(|v| v.len()).unwrap_or(0);
                let resources = store.resources().list(&ns).await.map(|v| v.len()).unwrap_or(0);
                let triggers = store.triggers().list(Some(&ns)).await.map(|v| v.len()).unwrap_or(0);
                Ok(TaskResult::new(json!({ "namespace": ns, "flows": flows, "resources": resources, "triggers": triggers,
                                           "empty": flows + resources + triggers == 0 })))
            }
            // A key for an agent's data plane (agent_keys): `{agent_id, name?}` →
            // `{id, name, prefix, …, key}`, the key shown this once. Needs write
            // access to the agent's project; the key carries the caller's roles.
            "agent_key" => {
                let store = storage(ctx)?;
                let agent_id = s("agent_id");
                let rows = crate::handlers::call_lancedb::query_platform_table(store.as_ref(), "agent_configs",
                    Some(format!("id = {}", crate::handlers::call_lancedb::sql_quote(&agent_id))), 1)
                    .await.map_err(|e| RuntimeError::task_failed(&task.name, e))?;
                let agent = rows.into_iter().next()
                    .ok_or_else(|| RuntimeError::task_failed(&task.name, format!("no agent {agent_id:?}")))?;
                let ns = agent.get("namespace").and_then(|v| v.as_str()).filter(|n| !n.is_empty()).unwrap_or("default").to_string();
                let g = flowr_policy::namespace::namespace_guard();
                if g.enforcing() && g.access(&ctx.principal, &ns).await < flowr_policy::namespace::NsAccess::Write {
                    return Err(RuntimeError::task_failed(&task.name, format!("a key for {agent_id} needs write access to {ns}")));
                }
                let k = crate::agent_keys::create(store.as_ref(), &agent, &s("name"), ctx.principal.id(), ctx.principal.roles())
                    .await
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))?;
                flowr_policy::audit::event(&ctx.principal, "key:create", "AgentKey",
                    &format!("{agent_id}/{}", k.get("id").and_then(|v| v.as_str()).unwrap_or_default()), Some(&ns), None, None, None);
                Ok(TaskResult::new(k))
            }
            // An agent's next version, made by a save (`{agent_id, note}`): see
            // crate::agent_space::version_on_save. Needs write access to the agent.
            "agent_version" => {
                let store = storage(ctx)?;
                crate::agent_space::version_on_save(store.as_ref(), &ctx.principal, &s("agent_id"), &s("note"))
                    .await
                    .map(TaskResult::new)
                    .map_err(|e| RuntimeError::task_failed(&task.name, e))
            }
            other => Err(RuntimeError::task_failed(&task.name, format!("unsupported registry operation: {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn rename_replaces_whole_references_only() {
        let (t, n) = super::replace_ref("_resource: a3t/adb\nother: a3t/adb-2 x/a3t/adb za3t/adb a3t/adb.", "a3t/adb", "a3t/db_a3t_adb");
        assert_eq!(n, 2, "{t}");
        assert!(t.contains("_resource: a3t/db_a3t_adb\n") && t.contains("a3t/adb-2") && t.contains("za3t/adb") && t.ends_with("a3t/db_a3t_adb."));
        assert_eq!(super::next_patch("1.4.2"), "1.4.3");
        assert_eq!(super::next_patch("2"), "2.1");
    }

    #[test]
    fn seed_renames_both_forms_of_the_template() {
        let yaml = "document:\n  namespace: a3t-onboarding\n  name: flow_a3t_onboarding_hello\ndo:\n- call:\n    run:\n      workflow: { namespace: a3t-onboarding, name: flow_a3t_onboarding_broken }\n";
        let out = super::seed_rename(yaml, "a3t-onboarding", "ann-lee-demo");
        assert!(out.contains("namespace: ann-lee-demo"));
        assert!(out.contains("name: flow_ann_lee_demo_hello"));
        assert!(out.contains("name: flow_ann_lee_demo_broken"));
        assert!(!out.contains("onboarding"));
        let t = serde_json::json!({ "name": "trg_a3t_onboarding_daily", "targets": [{ "namespace": "a3t-onboarding", "name": "flow_a3t_onboarding_hello" }] });
        let r = super::seed_rename_json(&t, "a3t-onboarding", "ann-demo");
        assert_eq!(r["name"], "trg_ann_demo_daily");
        assert_eq!(r["targets"][0]["namespace"], "ann-demo");
        assert_eq!(r["targets"][0]["name"], "flow_ann_demo_hello");
    }
    #[test]
    fn the_default_model_follows_the_key() {
        let o = super::default_llm_config("sec_a3t_openrouter");
        assert_eq!(o["api_url"], "https://openrouter.ai/api/v1");
        assert_eq!(o["api_key_ref"], "a3t/sec_a3t_openrouter");
        let a = super::default_llm_config("sec_a3t_anthropic");
        assert_eq!(a["api_url"], "https://api.anthropic.com/v1");
        assert_eq!(a["api_key_ref"], "a3t/sec_a3t_anthropic");
        assert_eq!(super::DEFAULT_LLM_KEYS[0], "sec_a3t_openrouter", "OpenRouter first");
    }
    use super::rewrite_refs;

    #[test]
    fn references_to_the_namespace_move_and_others_stay() {
        let yaml = "document:\n  namespace: sri-orders\n  name: x\ndo:\n- a:\n    with:\n      _resource: sri-orders/db\n      other: my-sri-orders/db\n      llm: a3t/qwen\n";
        let (out, n) = rewrite_refs(yaml, "sri-orders", "acme-orders");
        assert_eq!(n, 2);
        assert!(out.contains("  namespace: acme-orders\n"));
        assert!(out.contains("_resource: acme-orders/db"));
        assert!(out.contains("other: my-sri-orders/db"), "{out}");
        assert!(out.contains("llm: a3t/qwen"));
    }

    #[test]
    fn a_reference_at_the_start_of_a_string_moves() {
        assert_eq!(rewrite_refs("sri-orders/db", "sri-orders", "acme-orders"), ("acme-orders/db".to_string(), 1));
    }
}
