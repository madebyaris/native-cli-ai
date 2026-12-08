use nca_common::tool::{ToolCall, ToolDefinition, ToolResult};

use super::ToolExecutor;

pub struct RunValidationTool {
    workspace_root: std::path::PathBuf,
}

impl RunValidationTool {
    pub fn new(workspace_root: std::path::PathBuf) -> Self {
        Self { workspace_root }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for RunValidationTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "run_validation".into(),
            description: format!(
                "Run a safe build, test, or lint command inside the workspace. Allowed commands \
                 start with one of: {}. For any other command use execute_bash.",
                ALLOWED_VALIDATION_PREFIXES.join(", ")
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_secs": { "type": "integer" }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let command = call.input["command"].as_str().unwrap_or("").trim();
        let cwd = call.input["cwd"].as_str().unwrap_or(".");
        let timeout_secs = call.input["timeout_secs"].as_u64().unwrap_or(120);

        if !is_safe_validation_command(command) {
            return ToolResult {
                call_id: call.id.clone(),
                success: false,
                output: String::new(),
                error: Some(format!(
                    "command is not an allowed validation command; allowed commands start with one of: {}. Use execute_bash for other commands.",
                    ALLOWED_VALIDATION_PREFIXES.join(", ")
                )),
            };
        }

        let full_cwd = self.workspace_root.join(cwd);
        let canonical_cwd = match full_cwd.canonicalize() {
            Ok(path) if path.starts_with(&self.workspace_root) => path,
            _ => {
                return ToolResult {
                    call_id: call.id.clone(),
                    success: false,
                    output: String::new(),
                    error: Some("cwd is outside the workspace".into()),
                };
            }
        };

        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-lc")
            .arg(command)
            .current_dir(&canonical_cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let output =
            tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), cmd.output()).await;

        let output = match output {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                return ToolResult {
                    call_id: call.id.clone(),
                    success: false,
                    output: String::new(),
                    error: Some(format!("failed to run validation command: {err}")),
                };
            }
            Err(_) => {
                return ToolResult {
                    call_id: call.id.clone(),
                    success: false,
                    output: String::new(),
                    error: Some(format!(
                        "validation command timed out after {timeout_secs}s"
                    )),
                };
            }
        };

        let mut text = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.stderr.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&String::from_utf8_lossy(&output.stderr));
        }

        ToolResult {
            call_id: call.id.clone(),
            success: output.status.success(),
            output: text,
            error: None,
        }
    }
}

/// Command prefixes `run_validation` accepts. Shown to the model in the tool description and
/// in the error for a refused command, so it can pick one instead of guessing.
pub const ALLOWED_VALIDATION_PREFIXES: &[&str] = &[
    "cargo build",
    "cargo test",
    "cargo check",
    "cargo clippy",
    "cargo fmt --check",
    "npm run build",
    "npm run test",
    "npm run lint",
    "pnpm build",
    "pnpm test",
    "pnpm lint",
    "yarn build",
    "yarn test",
    "yarn lint",
    "next build",
    "pytest",
    "python -m pytest",
    "python3 -m pytest",
    "python -m unittest",
    "python3 -m unittest",
    "go test",
];

fn is_safe_validation_command(command: &str) -> bool {
    ALLOWED_VALIDATION_PREFIXES
        .iter()
        .any(|prefix| command.starts_with(prefix))
}

#[cfg(test)]
mod allowlist_tests {
    use super::*;

    #[test]
    fn python_test_runners_are_allowed_and_arbitrary_commands_are_not() {
        assert!(is_safe_validation_command("python3 -m unittest -v"));
        assert!(is_safe_validation_command("python -m pytest -q"));
        assert!(is_safe_validation_command("cargo test -p nca-core"));
        assert!(!is_safe_validation_command("rm -rf ."));
        assert!(!is_safe_validation_command("python3 -c 'print(1)'"));
    }
}
