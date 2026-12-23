use nca_common::tool::ToolResult;
use nca_core::tools::shell;
use std::path::{Path, PathBuf};

/// Runs shell commands in the workspace with a time limit.
pub struct PtyManager {
    workspace_root: PathBuf,
}

impl PtyManager {
    pub fn new(workspace_root: impl AsRef<Path>) -> Self {
        Self {
            workspace_root: workspace_root.as_ref().to_path_buf(),
        }
    }

    /// Run a command and return its result. Dropping the future kills the command.
    pub async fn exec(&self, call_id: &str, command: &str, timeout_secs: u64) -> ToolResult {
        shell::run_tool(call_id, command, &self.workspace_root, timeout_secs).await
    }
}
