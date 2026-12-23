//! Pre-standard `_session/steering` extension used by ACP clients to inject a
//! message into a running turn.

use agent_client_protocol::{JsonRpcRequest, JsonRpcResponse};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_session/steering", response = SteerResponse)]
#[serde(rename_all = "camelCase")]
pub struct SteerRequest {
    pub session_id: String,
    #[serde(default)]
    pub prompt: Vec<Value>,
    #[serde(default, rename = "_meta")]
    pub meta: Option<Value>,
}

impl SteerRequest {
    pub fn prompt_text(&self) -> String {
        self.prompt
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn idle_requires_prompt(&self) -> bool {
        self.meta
            .as_ref()
            .and_then(|meta| meta.get("steering"))
            .and_then(|steering| steering.get("idleBehavior"))
            .and_then(Value::as_str)
            == Some("promptRequired")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub struct SteerResponse {
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl SteerResponse {
    pub fn injected() -> Self {
        Self {
            outcome: "injected".into(),
            reason: None,
        }
    }

    pub fn started() -> Self {
        Self {
            outcome: "startedNewTurn".into(),
            reason: None,
        }
    }

    pub fn prompt_required() -> Self {
        Self {
            outcome: "promptRequired".into(),
            reason: Some("noRunningTurn".into()),
        }
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        Self {
            outcome: "failed".into(),
            reason: Some(reason.into()),
        }
    }
}
