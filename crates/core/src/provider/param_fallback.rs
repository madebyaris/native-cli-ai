//! Automatic 400 parameter fallback (`reasoning_effort` -> `top_p` -> `temperature`).

use serde_json::Value;

/// Priority order when dropping unsupported optional sampling/reasoning parameters.
pub const FALLBACK_PARAM_ORDER: &[&str] = &["reasoning_effort", "top_p", "temperature"];

/// Decide which optional parameter should be dropped from `request_body` after a 400 error.
///
/// Returns `None` when the error is unrelated to optional parameters (such as an invalid model,
/// wrong endpoint, or missing messages) or when no candidate parameter remains in `request_body`.
pub fn select_param_to_drop(error_body: &str, request_body: &Value) -> Option<&'static str> {
    let obj = request_body.as_object()?;

    let parsed = serde_json::from_str::<Value>(error_body).ok();
    let error_code = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    // Never treat model/endpoint/billing errors as parameter mismatches.
    if error_code == "unsupported_model" || error_code == "insufficient_credits" {
        return None;
    }

    let error_param = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|e| e.get("param"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    // 1. Exact `error.param` match.
    for &candidate in FALLBACK_PARAM_ORDER {
        if error_param == candidate && obj.contains_key(candidate) {
            return Some(candidate);
        }
    }

    let lower = error_body.to_ascii_lowercase();

    // 2. Explicit parameter name mentioned in the error message.
    if (lower.contains("reasoning_effort") || lower.contains("reasoning effort"))
        && obj.contains_key("reasoning_effort")
    {
        return Some("reasoning_effort");
    }
    if lower.contains("top_p") && obj.contains_key("top_p") {
        return Some("top_p");
    }
    if lower.contains("temperature") && obj.contains_key("temperature") {
        return Some("temperature");
    }

    // 3. Generic unsupported/unknown parameter error: drop in fallback priority order.
    let mentions_param_problem = lower.contains("unsupported parameter")
        || lower.contains("unknown parameter")
        || lower.contains("unrecognized request argument")
        || lower.contains("extra_forbidden")
        || lower.contains("invalid parameter")
        || lower.contains("additional properties are not allowed");

    if mentions_param_problem {
        for &candidate in FALLBACK_PARAM_ORDER {
            if obj.contains_key(candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

/// Remove `param` from `request_body` if present. Returns `true` if removed.
pub fn drop_param(request_body: &mut Value, param: &str) -> bool {
    request_body
        .as_object_mut()
        .and_then(|obj| obj.remove(param))
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selects_named_rejected_parameter_first() {
        let body = json!({
            "model": "test",
            "reasoning_effort": "low",
            "top_p": 0.9,
            "temperature": 0.7
        });

        let err = r#"{"error":{"message":"Unsupported parameter: top_p","param":"top_p"}}"#;
        assert_eq!(select_param_to_drop(err, &body), Some("top_p"));

        let err2 = r#"{"error":{"message":"reasoning_effort is not supported by this model"}}"#;
        assert_eq!(select_param_to_drop(err2, &body), Some("reasoning_effort"));
    }

    #[test]
    fn falls_back_in_deterministic_order_for_generic_param_errors() {
        let mut body = json!({
            "model": "test",
            "reasoning_effort": "low",
            "top_p": 0.9,
            "temperature": 0.7
        });
        let err = r#"{"error":{"message":"unknown parameter in request"}}"#;

        assert_eq!(select_param_to_drop(err, &body), Some("reasoning_effort"));
        assert!(drop_param(&mut body, "reasoning_effort"));
        assert_eq!(select_param_to_drop(err, &body), Some("top_p"));
        assert!(drop_param(&mut body, "top_p"));
        assert_eq!(select_param_to_drop(err, &body), Some("temperature"));
        assert!(drop_param(&mut body, "temperature"));
        assert_eq!(select_param_to_drop(err, &body), None);
    }

    #[test]
    fn ignores_unsupported_model_errors() {
        let body = json!({
            "model": "bad-model",
            "temperature": 0.7
        });
        let err = r#"{"error":{"code":"unsupported_model","message":"Model is not supported"}}"#;
        assert_eq!(select_param_to_drop(err, &body), None);
    }
}
