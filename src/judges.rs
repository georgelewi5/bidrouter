use crate::ChatRequest;
use serde_json::Value;

pub trait Judge: Send + Sync {
    fn judge(&self, request: &ChatRequest, response: &Value) -> Option<bool>;
}

pub struct JsonValid;

impl Judge for JsonValid {
    fn judge(&self, request: &ChatRequest, response: &Value) -> Option<bool> {
        if !matches!(
            request["response_format"]["type"].as_str(),
            Some("json_object" | "json_schema")
        ) {
            return None;
        }
        Some(response["choices"].as_array().is_some_and(|choices| {
            !choices.is_empty()
                && choices.iter().all(|choice| {
                    choice["message"]["content"]
                        .as_str()
                        .is_some_and(|content| serde_json::from_str::<Value>(content).is_ok())
                })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_judges_explicit_json_requests() {
        let request = json!({"response_format":{"type":"json_schema"}});
        assert_eq!(
            JsonValid.judge(&request, &json!({"choices":[{"message":{"content":"{}"}}]})),
            Some(true)
        );
        assert_eq!(
            JsonValid.judge(
                &request,
                &json!({"choices":[{"message":{"content":"not json"}}]})
            ),
            Some(false)
        );
        assert_eq!(JsonValid.judge(&json!({}), &json!({})), None);
    }
}
