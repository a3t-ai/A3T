//! An agent's output schema: its answers are one JSON value, checked.
//!
//! An agent with `output_schema` (a JSON Schema, its Output setting) is told to
//! answer with JSON only. Its reply is then read as JSON — all of it, else a
//! fenced block, else a `{…}`/`[…]` in the prose — and checked against the schema.
//! A reply that doesn't match goes back to the model with the errors; the answer
//! the caller gets is the JSON alone (call_agent.rs).
//!
//! `extract_json` is also what an agent test case's `json_schema` check reads an
//! answer with (call_expect.rs).

use serde_json::Value;

/// Every JSON value a reply offers, in the order they are tried: the whole reply,
/// each fenced block, then each top-level `{…}` or `[…]` in the text that parses.
pub fn json_candidates(text: &str) -> Vec<Value> {
    let t = text.trim();
    let mut out: Vec<Value> = Vec::new();
    if t.is_empty() {
        return out;
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return vec![v];
    }
    // Fenced blocks: ```json … ``` (or no language).
    let mut rest = t;
    while let Some(i) = rest.find("```") {
        let after = &rest[i + 3..];
        let body_start = after.find('\n').map(|n| n + 1).unwrap_or(0);
        let Some(end) = after[body_start..].find("```") else { break };
        if let Ok(v) = serde_json::from_str::<Value>(after[body_start..body_start + end].trim()) {
            out.push(v);
        }
        rest = &after[body_start + end + 3..];
    }
    // Balanced objects and arrays in the prose (strings and escapes respected).
    let bytes = t.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let b = bytes[start];
        if b != b'{' && b != b'[' {
            start += 1;
            continue;
        }
        let (mut depth, mut in_str, mut esc, mut end) = (0i32, false, false, None);
        for (j, &c) in bytes.iter().enumerate().skip(start) {
            if in_str {
                match (esc, c) {
                    (true, _) => esc = false,
                    (false, b'\\') => esc = true,
                    (false, b'"') => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        match end.and_then(|j| serde_json::from_str::<Value>(&t[start..=j]).ok().map(|v| (j, v))) {
            Some((j, v)) => {
                if !out.contains(&v) {
                    out.push(v);
                }
                start = j + 1;
            }
            None => start += 1,
        }
    }
    out
}

/// The JSON value a reply gives (the first of [`json_candidates`]).
pub fn extract_json(text: &str) -> Option<Value> {
    json_candidates(text).into_iter().next()
}

/// The schema, ready to check with; an error says why it is not a JSON Schema.
pub fn compile(schema: &Value) -> Result<jsonschema::Validator, String> {
    jsonschema::validator_for(schema).map_err(|e| format!("the output schema is not valid JSON Schema: {e}"))
}

/// Why `value` doesn't match: one line per error, with where it is.
pub fn errors(validator: &jsonschema::Validator, value: &Value) -> Vec<String> {
    validator
        .iter_errors(value)
        .map(|e| {
            let at = e.instance_path.to_string();
            if at.is_empty() { e.to_string() } else { format!("{at}: {e}") }
        })
        .collect()
}

/// The reply's JSON that matches the schema: the first candidate that does. If
/// none does, why (the first candidate's errors, or that there is no JSON at all).
pub fn check(validator: &jsonschema::Validator, reply: &str) -> Result<Value, Vec<String>> {
    let candidates = json_candidates(reply);
    if candidates.is_empty() {
        return Err(vec!["the reply has no JSON value in it".to_string()]);
    }
    let mut first_errors: Option<Vec<String>> = None;
    for c in candidates {
        let errs = errors(validator, &c);
        if errs.is_empty() {
            return Ok(c);
        }
        first_errors.get_or_insert(errs);
    }
    Err(first_errors.unwrap_or_default())
}

/// What the model is told, after the agent's own instructions.
pub fn instruction(schema: &Value) -> String {
    let pretty = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    format!(
        "\n\n## Output\nAnswer with exactly one JSON value that matches the JSON Schema below, and nothing else: \
         no prose before or after it, no code fences, no second JSON value. If you cannot answer, still answer \
         with JSON that matches the schema.\n\n{pretty}"
    )
}

/// What a reply that didn't match is answered with.
pub fn retry_message(errors: &[String]) -> String {
    format!(
        "Your reply did not match the required output schema:\n- {}\n\nReply again with only the corrected JSON value: \
         no prose, no code fences.",
        errors.join("\n- ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn order_schema() -> jsonschema::Validator {
        compile(&json!({
            "type": "object",
            "required": ["order_id", "status"],
            "properties": { "order_id": {"type": "string"}, "status": {"enum": ["shipped", "pending", "unknown"]} },
            "additionalProperties": false
        }))
        .unwrap()
    }

    #[test]
    fn a_bare_json_reply_is_taken_as_it_is() {
        let v = check(&order_schema(), "  {\"order_id\": \"ORD-1042\", \"status\": \"shipped\"}\n").unwrap();
        assert_eq!(v, json!({"order_id": "ORD-1042", "status": "shipped"}));
    }

    #[test]
    fn prose_around_json_is_dropped_and_only_the_json_is_kept() {
        // What UAT saw: prose first, then two JSON blocks worded differently.
        let reply = "Sure! Here is the order status:\n```json\n{\"order_id\": \"ORD-1042\", \"state\": \"shipped\"}\n```\nOr, more precisely: {\"order_id\": \"ORD-1042\", \"status\": \"shipped\"} — hope that helps.";
        let v = check(&order_schema(), reply).unwrap();
        assert_eq!(v, json!({"order_id": "ORD-1042", "status": "shipped"}), "the first candidate that matches wins");
    }

    #[test]
    fn a_reply_without_json_or_with_the_wrong_shape_says_why() {
        assert_eq!(check(&order_schema(), "Your order shipped yesterday.").unwrap_err(), vec!["the reply has no JSON value in it".to_string()]);
        let errs = check(&order_schema(), "{\"order_id\": 1042, \"status\": \"lost\"}").unwrap_err();
        assert!(errs.iter().any(|e| e.starts_with("/order_id")), "{errs:?}");
        assert!(errs.iter().any(|e| e.starts_with("/status")), "{errs:?}");
    }

    #[test]
    fn braces_inside_strings_do_not_confuse_the_reader() {
        let c = json_candidates("note: {\"text\": \"a } and a { inside\", \"n\": [1, {\"x\": \"]\"}]} done");
        assert_eq!(c, vec![json!({"text": "a } and a { inside", "n": [1, {"x": "]"}]})]);
    }

    #[test]
    fn a_bad_schema_is_refused() {
        assert!(compile(&json!({"type": 12})).is_err());
    }

    #[test]
    fn the_retry_names_every_error() {
        let m = retry_message(&["/status: \"lost\" is not one of [\"shipped\"]".into(), "/order_id: 1042 is not of type \"string\"".into()]);
        assert!(m.contains("/status") && m.contains("/order_id") && m.contains("only the corrected JSON"));
    }
}
