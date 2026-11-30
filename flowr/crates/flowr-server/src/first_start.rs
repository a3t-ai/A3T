//! A3T installs itself on first start (`A3T_INSTALL_DIR`, the repo's
//! `a3t/backend/flows`): one container, nothing to run by hand.
//!
//! In order: the platform database resource (`a3t/db_a3t_platform`, embedded,
//! at `A3T_DB_PATH`); the model keys given as `OPENROUTER_API_KEY` /
//! `ANTHROPIC_API_KEY`, as the secrets `a3t/sec_a3t_openrouter` /
//! `a3t/sec_a3t_anthropic`; the ADB server at `A3T_ADB_URL` as `a3t/db_a3t_adb`
//! (agent memory; these three are checked at every start); every flow of the directory (a version already
//! there is kept); then the installers, as the SuperAdmin; last the SuperAdmin's
//! sign-in: `A3T_ADMIN_EMAIL` and `A3T_ADMIN_PASSWORD`, or a generated password
//! written once to the log. A finished install is recorded with the flows' digest,
//! so a restart with the same flows does nothing and a newer image installs again.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

use flowr_ce::flowr_storage::StorageBackend;
use flowr_ce::flowr_types::{ExecutionRequest, ExecutionStatus, Resource, WorkflowRecord};

const MARK: &str = "_a3t_install";
const ADMIN_ID: &str = "usr-superadmin";
/// Namespaces of the directory, in load order.
const NAMESPACES: &[&str] = &["system", "a3t", "system-gateway"];
/// Loaded first: every other flow extends or calls them.
const FIRST: &[&str] = &["system/flow_system_base.yaml", "system/flow_system_error_handler.yaml"];
/// The installers, in order (each is safe to run again).
const INSTALLERS: &[&str] = &[
    "flow_system_install",
    "flow_system_agent_control_install",
    "flow_system_agent_engine_install",
    "flow_system_projects_install",
    "flow_system_agents_install",
];

fn files(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = FIRST.iter().map(|f| f.to_string()).filter(|f| dir.join(f).is_file()).collect();
    for ns in NAMESPACES {
        let Ok(rd) = std::fs::read_dir(dir.join(ns)) else { continue };
        let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".yaml")).map(|n| format!("{ns}/{n}")).filter(|f| !out.contains(f)).collect();
        names.sort();
        out.extend(names);
    }
    out
}

fn digest(dir: &Path, files: &[String]) -> String {
    let mut h = Sha256::new();
    for f in files {
        h.update(f.as_bytes());
        h.update(std::fs::read(dir.join(f)).unwrap_or_default());
    }
    format!("{:x}", h.finalize())
}

/// The SuperAdmin, as sign-in makes it (canonical roles; the install is the
/// platform itself, so its second factor is taken as given).
fn admin() -> flowr_policy::Principal {
    let session = flowr_policy::SessionFacts {
        second_factor: true,
        auth_time: Some(chrono::Utc::now().timestamp()),
        ..Default::default()
    };
    flowr_policy::Principal::Human {
        user_id: ADMIN_ID.to_string(),
        roles: flowr_policy::roles::canonicalize("superadmin"),
        memory_branch: None,
        impersonated_by: None,
        session: Some(Box::new(session)),
    }
}

async fn ensure_resource(storage: &dyn StorageBackend, ns: &str, name: &str, type_ref: &str, config: Value) {
    if storage.resources().get(ns, name).await.is_ok() {
        return;
    }
    let config = flowr_mcp_core::vault::seal_for(type_ref, config);
    match storage.resources().create(Resource::new(name.to_string(), type_ref.to_string(), config).with_namespace(ns)).await {
        Ok(_) => info!(resource = %format!("{ns}/{name}"), "first start: resource made"),
        Err(e) => warn!(resource = %format!("{ns}/{name}"), error = %e, "first start: resource not made"),
    }
}

async fn load_flows(storage: &dyn StorageBackend, dir: &Path, files: &[String]) -> (usize, usize, Vec<String>) {
    let (mut added, mut kept, mut failed) = (0, 0, Vec::new());
    for f in files {
        let yaml = match std::fs::read_to_string(dir.join(f)) {
            Ok(y) => y,
            Err(e) => { failed.push(format!("{f}: {e}")); continue; }
        };
        let rec = match WorkflowRecord::from_yaml_owned(&yaml, Some(ADMIN_ID.to_string())) {
            Ok(r) => r,
            Err(e) => { failed.push(format!("{f}: {e}")); continue; }
        };
        let (ns, name, version) = (rec.metadata.namespace.clone(), rec.metadata.name.clone(), rec.metadata.version.clone());
        if storage.workflows().get_version(&ns, &name, &version).await.is_ok() {
            kept += 1;
            continue;
        }
        match storage.workflows().register(rec).await {
            Ok(_) => added += 1,
            Err(e) => failed.push(format!("{f}: {e}")),
        }
    }
    (added, kept, failed)
}

async fn run(storage: &Arc<dyn StorageBackend>, name: &str) -> Result<Value, String> {
    let req = ExecutionRequest::new("system", name).with_input(json!({})).with_principal(admin());
    let state = flowr_ce::execute_workflow(storage.clone(), &reqwest::Client::new(), req).await.map_err(|e| e.to_string())?;
    match state.status {
        ExecutionStatus::Completed => Ok(state.output.unwrap_or(Value::Null)),
        _ => Err(state.error.unwrap_or_else(|| format!("{:?}", state.status))),
    }
}

/// The SuperAdmin's sign-in: the given email and password, or a generated one
/// (logged once). The schema installer made the row.
async fn set_admin(storage: &dyn StorageBackend, db_path: &str) -> Result<(String, Option<String>), String> {
    let email = std::env::var("A3T_ADMIN_EMAIL").ok().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).unwrap_or_else(|| "admin@localhost".to_string());
    // Trimmed: a password from a secret file usually ends with a newline.
    let given = std::env::var("A3T_ADMIN_PASSWORD").ok().map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    let password = given.clone().unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..20].to_string());
    let db = flowr_ce::platform_db::open_platform_db(storage, Some(flowr_ce::handlers::call_lancedb::platform_db_resource()), db_path).await;
    let mut v = Map::new();
    v.insert("email".into(), json!(email));
    v.insert("password_hash".into(), json!(crate::auth::hash_password(&password)));
    db.update("users", &format!("id = '{ADMIN_ID}'"), &v).await?;
    Ok((email, if given.is_some() { None } else { Some(password) }))
}

async fn install(storage: Arc<dyn StorageBackend>, dir: PathBuf, db_path: String) {
    let list = files(&dir);
    if list.is_empty() {
        warn!(dir = %dir.display(), "A3T_INSTALL_DIR has no flows; nothing installed");
        return;
    }
    // What the environment gives (each start: a key or an ADB added later is picked up).
    ensure_resource(storage.as_ref(), "a3t", "db_a3t_platform", "lancedb",
        json!({ "db_path": db_path, "description": "A3T platform database" })).await;
    for (env, name) in [("OPENROUTER_API_KEY", "sec_a3t_openrouter"), ("ANTHROPIC_API_KEY", "sec_a3t_anthropic")] {
        if let Some(key) = std::env::var(env).ok().filter(|k| !k.is_empty()) {
            ensure_resource(storage.as_ref(), "a3t", name, "secret", json!({ "value": key })).await;
        }
    }

    // The default model, once there is a key (the agents installer makes it too).
    if storage.resources().get("a3t", "llm_a3t_default").await.is_err() {
        match flowr_ce::handlers::call_registry::default_llm(storage.as_ref(), &admin()).await {
            Ok(v) => info!(llm = %v, "first start: default model"),
            Err(e) => warn!("no model yet: {e}"),
        }
    }

    // Agent memory, the decision log and knowledge: an ADB server (A3T_ADB_URL).
    if let Some(url) = std::env::var("A3T_ADB_URL").ok().filter(|u| !u.is_empty()) {
        let mut c = json!({ "url": url });
        if let Some(f) = std::env::var("A3T_ADB_FLIGHT_URL").ok().filter(|f| !f.is_empty()) {
            c["flight_url"] = json!(f);
        }
        ensure_resource(storage.as_ref(), "a3t", "db_a3t_adb", "adb", c).await;
    } else if storage.resources().get("a3t", "db_a3t_adb").await.is_err() {
        warn!("no ADB (A3T_ADB_URL): agents run without memory and the decision log waits; see the README");
    }

    let sum = digest(&dir, &list);
    let done = storage.state().get(MARK).await.ok().flatten();
    if done.as_ref().and_then(|v| v.get("digest")).and_then(|d| d.as_str()) == Some(sum.as_str()) {
        info!("A3T is installed (these flows)");
        return;
    }
    let first = done.is_none();
    info!(flows = list.len(), first, "installing A3T");

    let (added, kept, failed) = load_flows(storage.as_ref(), &dir, &list).await;
    info!(added, kept, failed = failed.len(), "first start: flows loaded");
    for f in &failed {
        warn!(flow = %f, "first start: flow not loaded");
    }

    let mut problems = failed.len();
    for name in INSTALLERS {
        match run(&storage, name).await {
            Ok(out) if out.get("ok") == Some(&json!(false)) || out.get("failed").and_then(|f| f.as_array()).is_some_and(|f| !f.is_empty()) => {
                problems += 1;
                warn!(installer = name, output = %out.to_string().chars().take(400).collect::<String>(), "first start: installer reported a problem");
            }
            Ok(out) => {
                let out = out.to_string();
                info!(installer = name, output = %out.chars().take(300).collect::<String>(), "first start: installed");
            }
            Err(e) => { problems += 1; warn!(installer = name, error = %e, "first start: installer failed"); }
        }
    }

    if first {
        match set_admin(storage.as_ref(), &db_path).await {
            Ok((email, Some(pw))) => info!("A3T is ready. Sign in as {email} with the password {pw} (shown once; set A3T_ADMIN_PASSWORD to choose it)"),
            Ok((email, None)) => info!("A3T is ready. Sign in as {email} with A3T_ADMIN_PASSWORD"),
            Err(e) => { problems += 1; warn!(error = %e, "first start: the admin's sign-in was not set"); }
        }
    }
    if problems == 0 {
        let _ = storage.state().set(MARK, json!({ "digest": sum, "at": chrono::Utc::now().to_rfc3339() }), None).await;
    } else {
        warn!(problems, "A3T install had problems (see above); it runs again at the next start");
    }
}

/// A self-contained install (`A3T_INSTALL_DIR`) makes its own keys the first time
/// and keeps them in the data directory: the token signing secret
/// (`FLOWR_JWT_SECRET`) and the key that seals stored secrets (`FLOWR_SECRETS_KEY`).
/// One given in the environment wins. Call before the config reads them.
pub fn own_keys(data_dir: &str) {
    if std::env::var("A3T_INSTALL_DIR").map(|d| d.is_empty()).unwrap_or(true) {
        return;
    }
    let dir = PathBuf::from(data_dir);
    let _ = std::fs::create_dir_all(&dir);
    let random32 = || {
        let mut b = Vec::with_capacity(32);
        b.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        b.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        b
    };
    for (env, file, make) in [
        ("FLOWR_JWT_SECRET", ".jwt-secret", 0u8),
        ("FLOWR_SECRETS_KEY", ".secrets-key", 1u8),
    ] {
        if std::env::var(env).map(|v| !v.trim().is_empty()).unwrap_or(false) {
            continue;
        }
        let path = dir.join(file);
        let value = match std::fs::read_to_string(&path) {
            Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
            _ => {
                use base64::Engine;
                let b = random32();
                let v = if make == 0 { b.iter().map(|x| format!("{x:02x}")).collect::<String>() } else { base64::engine::general_purpose::STANDARD.encode(&b) };
                if let Err(e) = write_private(&path, &v) {
                    warn!(file = %path.display(), error = %e, "could not keep a generated key; it changes at the next start");
                } else {
                    info!(file = %path.display(), "first start: {env} generated");
                }
                v
            }
        };
        std::env::set_var(env, value);
    }
}

fn write_private(path: &Path, v: &str) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    o.mode(0o600);
    o.open(path)?.write_all(v.as_bytes())
}

/// Install A3T in the background when `A3T_INSTALL_DIR` is set.
pub fn spawn(storage: Arc<dyn StorageBackend>, db_path: String) {
    let Some(dir) = std::env::var("A3T_INSTALL_DIR").ok().filter(|d| !d.is_empty()).map(PathBuf::from) else { return };
    tokio::spawn(install(storage, dir, db_path));
}

#[cfg(test)]
mod tests {
    #[test]
    fn base_flows_first_then_by_namespace() {
        let d = std::env::temp_dir().join(format!("a3t-install-{}", std::process::id()));
        for f in ["system/flow_system_base.yaml", "system/flow_system_error_handler.yaml", "system/b.yaml", "a3t/a.yaml", "system/notes.md"] {
            let p = d.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, f).unwrap();
        }
        let l = super::files(&d);
        assert_eq!(l, vec!["system/flow_system_base.yaml", "system/flow_system_error_handler.yaml", "system/b.yaml", "a3t/a.yaml"]);
        assert_ne!(super::digest(&d, &l), super::digest(&d, &l[..2]));
        std::fs::remove_dir_all(&d).ok();
    }
}
