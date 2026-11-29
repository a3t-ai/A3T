//! `call: a3t:expect` — does an agent's answer meet a test case's expectation?
//!
//! The check of an agent test case (a3t/flow_a3t_agent_tests): the flow runs the
//! agent, then this step says pass or fail, and why. Kinds:
//!
//! - `exact`: the answer, trimmed, is `value`, trimmed.
//! - `contains`: the answer holds `value` (a string, or every string of a list),
//!   case-insensitively.
//! - `json_schema`: the answer's JSON (the turn's parsed `output` when it has one,
//!   else the JSON in the answer's text) is valid against `schema`.
//! - `rubric`: an LLM judge read the answer against the rubric; `verdict` is what it
//!   said, `{"pass": bool, "why": "…"}` (the flow calls the judge, this reads it).
//!
//! `with: { answer, output?, expect: {kind, value?, schema?}, verdict? }`.
//! Output: `{ pass, why, kind }`. Nothing is read or written: it is a pure check.

use async_trait::async_trait;
use serde_json::{json, Value};

use swf_parser::{NamedTask, Task};
use swf_runtime::context::ExecutionContext;
use swf_runtime::error::{Result, RuntimeError};
use swf_runtime::traits::{TaskHandler, TaskResult};

pub struct ExpectHandler;

#[async_trait]
impl TaskHandler for ExpectHandler {
    fn task_type(&self) -> &str {
        "call:a3t:expect"
    }

    async fn execute(&self, task: &NamedTask, _input: Value, _ctx: &mut ExecutionContext) -> Result<TaskResult> {
        let with = match &task.task {
            Task::Call(c) => c.with.clone().unwrap_or(json!({})),
            _ => return Err(RuntimeError::task_failed(&task.name, "expected call task")),
        };
        let answer = match with.get("answer") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(v) => v.to_string(),
        };
        let output = with.get("output").filter(|v| !v.is_null());
        let expect = with.get("expect").cloned().unwrap_or(Value::Null);
        let verdict = with.get("verdict").and_then(|v| v.as_str());
        let (pass, why) = check(&expect, &answer, output, verdict);
        Ok(TaskResult::new(json!({ "pass": pass, "why": why, "kind": kind_of(&expect) })))
    }
}

fn kind_of(expect: &Value) -> String {
    expect.get("kind").and_then(|v| v.as_str()).unwrap_or("contains").to_string()
}

/// Pass or fail, and why, for one case.
pub fn check(expect: &Value, answer: &str, output: Option<&Value>, verdict: Option<&str>) -> (bool, String) {
    match kind_of(expect).as_str() {
        "exact" => {
            let want = expect.get("value").and_then(|v| v.as_str()).unwrap_or_default();
            if answer.trim() == want.trim() {
                (true, "the answer is exactly the expected text".into())
            } else {
                (false, format!("expected exactly {:?}, got {:?}", clip(want.trim()), clip(answer.trim())))
            }
        }
        "contains" => {
            let wants: Vec<String> = match expect.get("value") {
                Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).map(str::to_string).collect(),
                Some(Value::String(s)) => vec![s.clone()],
                _ => Vec::new(),
            };
            let wants: Vec<&String> = wants.iter().filter(|w| !w.trim().is_empty()).collect();
            if wants.is_empty() {
                return (false, "the case names no text to look for".into());
            }
            let hay = answer.to_lowercase();
            let missing: Vec<&str> = wants.iter().filter(|w| !hay.contains(&w.trim().to_lowercase())).map(|w| w.as_str()).collect();
            if missing.is_empty() {
                (true, format!("the answer contains {}", wants.iter().map(|w| format!("{w:?}")).collect::<Vec<_>>().join(", ")))
            } else {
                (false, format!("the answer does not contain {}", missing.iter().map(|w| format!("{w:?}")).collect::<Vec<_>>().join(", ")))
            }
        }
        "json_schema" => {
            let schema = match expect.get("schema") {
                Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                    Ok(v) => v,
                    Err(e) => return (false, format!("the case's schema is not JSON: {e}")),
                },
                Some(v) if v.is_object() || v.is_boolean() => v.clone(),
                _ => return (false, "the case has no schema".into()),
            };
            let validator = match jsonschema::validator_for(&schema) {
                Ok(v) => v,
                Err(e) => return (false, format!("the case's schema is not valid JSON Schema: {e}")),
            };
            let value = match output.cloned().or_else(|| extract_json(answer)) {
                Some(v) => v,
                None => return (false, "the answer has no JSON in it".into()),
            };
            let errors: Vec<String> = validator.iter_errors(&value).map(|e| {
                let at = e.instance_path.to_string();
                if at.is_empty() { e.to_string() } else { format!("{at}: {e}") }
            }).collect();
            if errors.is_empty() {
                (true, "the answer's JSON matches the schema".into())
            } else {
                (false, format!("the answer's JSON does not match the schema: {}", errors.join("; ")))
            }
        }
        "rubric" => {
            let Some(v) = verdict.and_then(extract_json) else {
                return (false, "the judge gave no verdict".into());
            };
            let why = v.get("why").and_then(|w| w.as_str()).unwrap_or("").trim().to_string();
            match v.get("pass").and_then(|p| p.as_bool()) {
                Some(true) => (true, if why.is_empty() { "the judge passed it".into() } else { why }),
                Some(false) => (false, if why.is_empty() { "the judge failed it".into() } else { why }),
                None => (false, "the judge's verdict has no pass: true or false".into()),
            }
        }
        other => (false, format!("unknown check {other:?}: use exact, contains, json_schema or rubric")),
    }
}

/// The JSON value an answer gives (the same reader as an agent's output schema).
pub use super::output_schema::extract_json;

fn clip(s: &str) -> String {
    if s.chars().count() > 120 { format!("{}…", s.chars().take(120).collect::<String>()) } else { s.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_ignores_surrounding_space_only() {
        let e = json!({"kind": "exact", "value": "ORD-1042 shipped"});
        assert!(check(&e, "  ORD-1042 shipped\n", None, None).0);
        assert!(!check(&e, "ORD-1042 shipped.", None, None).0);
    }

    #[test]
    fn contains_is_case_insensitive_and_needs_every_item() {
        let e = json!({"kind": "contains", "value": ["refund", "5 days"]});
        assert!(check(&e, "Your REFUND arrives in 5 days.", None, None).0);
        let (ok, why) = check(&e, "Your refund is on its way.", None, None);
        assert!(!ok);
        assert!(why.contains("5 days"), "{why}");
        assert!(!check(&json!({"kind": "contains", "value": ""}), "anything", None, None).0, "nothing to look for is not a pass");
    }

    #[test]
    fn json_schema_reads_the_json_out_of_prose() {
        let e = json!({"kind": "json_schema", "schema": {"type": "object", "required": ["status"], "properties": {"status": {"enum": ["open", "closed"]}}}});
        assert!(check(&e, "Here you go:\n```json\n{\"status\": \"open\"}\n```", None, None).0);
        assert!(check(&e, "Sure! {\"status\": \"closed\", \"note\": \"a } in a string\"} hope that helps", None, None).0);
        let (ok, why) = check(&e, "{\"status\": \"lost\"}", None, None);
        assert!(!ok);
        assert!(why.contains("/status"), "{why}");
        assert_eq!(check(&e, "no json here", None, None), (false, "the answer has no JSON in it".to_string()));
    }

    #[test]
    fn json_schema_prefers_the_turns_parsed_output() {
        let e = json!({"kind": "json_schema", "schema": "{\"type\":\"object\",\"required\":[\"id\"]}"});
        assert!(check(&e, "prose without json", Some(&json!({"id": 1})), None).0);
        assert!(!check(&json!({"kind": "json_schema", "schema": {"type": 12}}), "{}", None, None).0, "a bad schema fails the case, said so");
    }

    #[test]
    fn rubric_reads_the_judges_verdict() {
        let e = json!({"kind": "rubric", "value": "Polite and names the order"});
        assert_eq!(check(&e, "x", None, Some("{\"pass\": true, \"why\": \"polite, names ORD-1042\"}")), (true, "polite, names ORD-1042".into()));
        assert!(!check(&e, "x", None, Some("Verdict: {\"pass\": false, \"why\": \"rude\"}")).0);
        assert!(!check(&e, "x", None, Some("I think it passes")).0);
        assert!(!check(&e, "x", None, None).0);
    }

    #[test]
    fn unknown_kinds_fail() {
        assert!(!check(&json!({"kind": "regex"}), "x", None, None).0);
    }
}
