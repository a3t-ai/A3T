//! Names for user ids: what the console shows instead of a raw id ("on behalf
//! of Ann Lee", "by ann@acme.io"). One reader, used by every answer that names
//! people (the decision log) and by `GET /people/names` (people.rs), so a name
//! is resolved the same way everywhere.
//!
//! A person's name and email come from their profile (everyone signed in has
//! one, flow_a3t_profile), else from what the project and org rows record about
//! them (people who sign in through an org's own IdP may have no profile yet).

use std::collections::{BTreeMap, BTreeSet};

use flowr_storage::StorageBackend;
use serde_json::{json, Value};

use crate::handlers::call_lancedb::{query_platform_table, sql_quote};

/// The most ids one call resolves.
pub const MAX: usize = 500;

/// The human a principal id names: a user id as it is; an agent's (`agent:…`)
/// or a service's: none.
pub fn is_person_id(id: &str) -> bool {
    !id.is_empty() && !id.contains(':') && id.len() <= 128
}

/// `{ id: { name, email, handle } }` for the ids known (unknown ids are left out).
pub async fn names(storage: &dyn StorageBackend, ids: &BTreeSet<String>) -> BTreeMap<String, Value> {
    let ids: Vec<&String> = ids.iter().filter(|i| is_person_id(i)).take(MAX).collect();
    let mut out = BTreeMap::new();
    if ids.is_empty() {
        return out;
    }
    let list = ids.iter().map(|i| sql_quote(i)).collect::<Vec<_>>().join(", ");
    let s = |r: &Value, k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    for r in query_platform_table(storage, "profiles", Some(format!("user_id IN ({list})")), ids.len() * 2).await.unwrap_or_default() {
        let id = s(&r, "user_id");
        if !id.is_empty() {
            out.insert(id, json!({ "name": s(&r, "name"), "email": s(&r, "email"), "handle": s(&r, "handle") }));
        }
    }
    if let Some(snap) = crate::access::current_snapshot().await {
        for id in ids {
            let Some((email, name)) = snap.contact(id) else { continue };
            let e = out.entry(id.clone()).or_insert_with(|| json!({ "name": "", "email": "", "handle": "" }));
            for (k, v) in [("name", name), ("email", email)] {
                if e[k].as_str().unwrap_or_default().is_empty() && !v.is_empty() {
                    e[k] = json!(v);
                }
            }
        }
    }
    out.retain(|_, v| ["name", "email", "handle"].iter().any(|k| !v[*k].as_str().unwrap_or_default().is_empty()));
    out
}

/// The people a decision names: who decided or was decided about, who an agent
/// acted for, its owner, and a SuperAdmin acting as someone.
pub fn ids_in_decisions(records: &[Value]) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for r in records {
        for k in ["principal_id", "on_behalf_of", "agent_owner", "impersonated_by"] {
            if let Some(id) = r.get(k).and_then(|v| v.as_str()).filter(|i| is_person_id(i)) {
                ids.insert(id.to_string());
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_people_are_resolved() {
        assert!(is_person_id("ad734189-3c7e-4841-a935-0de24fe5a23f"));
        assert!(!is_person_id("agent:agent_acme_web_ops:s-1"));
        assert!(!is_person_id(""));
        let ids = ids_in_decisions(&[json!({ "principal_id": "agent:a:s", "on_behalf_of": "u1", "agent_owner": "u2", "impersonated_by": null })]);
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), ["u1", "u2"]);
    }
}
