use nca_common::tool::{ToolCall, ToolDefinition, ToolResult};

use super::ToolExecutor;

/// Executes shell commands inside the workspace.
pub struct BashTool {
    workspace_root: std::path::PathBuf,
}

impl BashTool {
    pub fn new(workspace_root: std::path::PathBuf) -> Self {
        Self { workspace_root }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "execute_bash".into(),
            description: "Execute a shell command in the workspace".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The shell command to execute"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Timeout in seconds (default: 120)"
                    }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let command = call.input["command"].as_str().unwrap_or("");
        let timeout_secs = call.input["timeout_secs"].as_u64().unwrap_or(120);

        super::shell::run_tool(&call.id, command, &self.workspace_root, timeout_secs).await
    }

    fn stops_on_cancel(&self) -> bool {
        true
    }
}
