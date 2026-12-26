use std::sync::Arc;

use nca_common::tool::{ToolCall, ToolDefinition, ToolResult};
use tokio::io::AsyncReadExt;

use super::ledger::{self, FileLedger};
use super::{MAX_TOOL_OUTPUT_CHARS, ToolExecutor};

/// Lines returned per call when `end_line` is omitted.
const DEFAULT_WINDOW_LINES: usize = 2000;
/// Room kept under the output cap for the paging header.
const HEADER_RESERVE_CHARS: usize = 200;

pub struct ReadFileTool {
    workspace_root: std::path::PathBuf,
    ledger: Arc<FileLedger>,
}

impl ReadFileTool {
    pub fn new(workspace_root: std::path::PathBuf) -> Self {
        let ledger = Arc::new(FileLedger::new(workspace_root.clone()));
        Self::with_ledger(workspace_root, ledger)
    }

    pub fn with_ledger(workspace_root: std::path::PathBuf, ledger: Arc<FileLedger>) -> Self {
        Self {
            workspace_root,
            ledger,
        }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read_file".into(),
            description: "Read a file from the workspace. Returns at most 2000 lines per call; \
                use start_line and end_line to read a range or to page through a larger file. \
                When only part of the file is returned, the first line of the output is a header \
                like [showing lines 1-2000 of 5000. Pass start_line to continue.]"
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file, relative to workspace root"
                    },
                    "start_line": {
                        "type": "integer",
                        "description": "First line to return, 1-based and inclusive. Defaults to 1."
                    },
                    "end_line": {
                        "type": "integer",
                        "description": "Last line to return, inclusive. Defaults to start_line + 1999, capped at the end of the file."
                    }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let path = call.input["path"].as_str().unwrap_or("");
        let (start_line, end_line) = match parse_line_range(&call.input) {
            Ok(range) => range,
            Err(message) => return failure(call, message),
        };

        let workspace_root = self
            .workspace_root
            .canonicalize()
            .unwrap_or_else(|_| self.workspace_root.clone());
        let full_path = self.workspace_root.join(path);

        // Verify the path stays inside the workspace
        let canonical = match full_path.canonicalize() {
            Ok(canonical) if canonical.starts_with(&workspace_root) => canonical,
            // Compare against the same (uncanonicalised) root `full_path` was built from.
            Err(_) if lexically_within(&full_path, &self.workspace_root) => {
                return failure(call, format!("File not found: {path}"));
            }
            _ => return failure(call, "Path is outside the workspace"),
        };

        match read_file_window(&canonical, start_line, end_line).await {
            Ok((output, hash)) => {
                // The whole file counts as read, even when only a range is returned.
                self.ledger.record_hash(&canonical, hash);
                ToolResult {
                    call_id: call.id.clone(),
                    success: true,
                    output,
                    error: None,
                }
            }
            Err(ReadFileError::Io(e)) => failure(call, format!("Failed to read file: {e}")),
            Err(ReadFileError::Window(message)) => failure(call, format!("{path}: {message}")),
        }
    }
}

fn failure(call: &ToolCall, error: impl Into<String>) -> ToolResult {
    ToolResult {
        call_id: call.id.clone(),
        success: false,
        output: String::new(),
        error: Some(error.into()),
    }
}

/// Parse optional `start_line` (default 1) and `end_line`.
fn parse_line_range(input: &serde_json::Value) -> Result<(usize, Option<usize>), String> {
    let start_line = optional_line(input, "start_line")?.unwrap_or(1);
    let end_line = optional_line(input, "end_line")?;
    if let Some(end_line) = end_line
        && end_line < start_line
    {
        return Err(format!(
            "end_line ({end_line}) must not be before start_line ({start_line})"
        ));
    }
    Ok((start_line, end_line))
}

/// A positive line number given as an integer, a whole-number float, or a numeric string.
fn optional_line(input: &serde_json::Value, key: &str) -> Result<Option<usize>, String> {
    let value = &input[key];
    if value.is_null() {
        return Ok(None);
    }
    let parsed = value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|n| n.fract() == 0.0 && *n >= 1.0)
                .map(|n| n as u64)
        })
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
    match parsed {
        Some(line) if line >= 1 => Ok(Some(usize::try_from(line).unwrap_or(usize::MAX))),
        _ => Err(format!(
            "{key} must be a positive integer (lines are numbered from 1)"
        )),
    }
}

enum ReadFileError {
    Io(String),
    Window(String),
}

/// Stream the file, hash every byte for the edit ledger, and keep only the requested window.
async fn read_file_window(
    path: &std::path::Path,
    start_line: usize,
    end_line: Option<usize>,
) -> Result<(String, u64), ReadFileError> {
    use std::hash::Hasher;

    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| ReadFileError::Io(e.to_string()))?;
    let mut hasher = ledger::hasher();
    let mut buf = vec![0_u8; 8192];
    let mut pending = Vec::new();
    let mut scan = WindowScan::new(start_line, end_line);
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| ReadFileError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.write(&buf[..n]);
        pending.extend_from_slice(&buf[..n]);
        match std::str::from_utf8(&pending) {
            Ok(text) => {
                scan.push_text(text);
                pending.clear();
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    let text = std::str::from_utf8(&pending[..valid])
                        .map_err(|e| ReadFileError::Io(e.to_string()))?;
                    scan.push_text(text);
                    pending.drain(..valid);
                }
                if error.error_len().is_some() {
                    return Err(ReadFileError::Io(
                        "stream did not contain valid UTF-8".into(),
                    ));
                }
            }
        }
    }
    if !pending.is_empty() {
        return Err(ReadFileError::Io(
            "stream did not contain valid UTF-8".into(),
        ));
    }
    let output = scan.finish().map_err(ReadFileError::Window)?;
    Ok((output, hasher.finish()))
}

struct WindowScan {
    start_line: usize,
    max_lines: usize,
    budget: usize,
    total: usize,
    shown: usize,
    chars: usize,
    window: String,
    carry: String,
    saw_bytes: bool,
    pending_discarded_line: bool,
    carry_truncated: bool,
    carry_chars: usize,
}

impl WindowScan {
    fn new(start_line: usize, end_line: Option<usize>) -> Self {
        Self {
            start_line,
            max_lines: end_line.map_or(DEFAULT_WINDOW_LINES, |end| {
                end.saturating_sub(start_line).saturating_add(1)
            }),
            budget: MAX_TOOL_OUTPUT_CHARS - HEADER_RESERVE_CHARS,
            total: 0,
            shown: 0,
            chars: 0,
            window: String::new(),
            carry: String::new(),
            saw_bytes: false,
            pending_discarded_line: false,
            carry_truncated: false,
            carry_chars: 0,
        }
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.saw_bytes = true;
        let mut rest = text;
        while let Some(idx) = rest.find('\n') {
            let piece = &rest[..=idx];
            rest = &rest[idx + 1..];
            if self.keep_upcoming_line() {
                self.push_carry(piece);
                let line = std::mem::take(&mut self.carry);
                self.carry_chars = 0;
                self.push_line(&line);
            } else {
                self.carry.clear();
                self.carry_chars = 0;
                self.pending_discarded_line = false;
                self.total += 1;
            }
        }
        if !rest.is_empty() {
            if self.keep_upcoming_line() {
                self.push_carry(rest);
            } else {
                // Count the unfinished line later, but do not retain discarded bytes.
                self.carry.clear();
                self.carry_chars = 0;
                self.pending_discarded_line = true;
            }
        }
    }

    fn keep_upcoming_line(&self) -> bool {
        let next = self.total + 1;
        next >= self.start_line && self.shown < self.max_lines
    }

    fn push_carry(&mut self, rest: &str) {
        // A single line with no newline must not grow without bound. Keep enough
        // characters for the output cap, then drop the rest of that line.
        if self.carry_truncated {
            return;
        }
        let cap = MAX_TOOL_OUTPUT_CHARS.saturating_mul(4);
        if self.carry_chars >= cap {
            self.carry_truncated = true;
            return;
        }
        let room = cap - self.carry_chars;
        for (taken, (idx, _)) in rest.char_indices().enumerate() {
            if taken == room {
                self.carry.push_str(&rest[..idx]);
                self.carry_chars = cap;
                self.carry_truncated = true;
                return;
            }
        }
        self.carry_chars += rest.chars().count();
        self.carry.push_str(rest);
    }

    fn push_line(&mut self, line: &str) {
        self.total += 1;
        if self.total < self.start_line || self.shown >= self.max_lines {
            return;
        }
        let line_chars = line.chars().count();
        if self.shown > 0 && self.chars + line_chars > self.budget {
            self.max_lines = self.shown;
            return;
        }
        self.window.push_str(line);
        if self.carry_truncated {
            if !self.window.ends_with('\n') {
                self.window.push('\n');
            }
            self.window
                .push_str("[line truncated. Pass start_line to continue.]\n");
            self.carry_truncated = false;
        }
        self.chars += line_chars;
        self.shown += 1;
    }

    fn finish(mut self) -> Result<String, String> {
        if !self.carry.is_empty() {
            let last = std::mem::take(&mut self.carry);
            self.carry_chars = 0;
            self.push_line(&last);
        } else if self.pending_discarded_line {
            self.total += 1;
        } else if !self.saw_bytes {
            self.total = 0;
        }
        let total = if self.saw_bytes { self.total } else { 0 };
        if total == 0 && self.start_line == 1 {
            return Ok(String::new());
        }
        if self.start_line > total {
            return Err(format!(
                "start_line {} is past the end of the file, which has {total} lines",
                self.start_line
            ));
        }
        let last_line = self.start_line + self.shown.saturating_sub(1);
        if self.start_line == 1 && last_line == total {
            return Ok(self.window);
        }
        Ok(format!(
            "[showing lines {}-{last_line} of {total}. Pass start_line to continue.]\n{}",
            self.start_line, self.window
        ))
    }
}

/// Number of lines, counting a final line that lacks a trailing newline.
#[cfg(test)]
fn count_lines(content: &str) -> usize {
    let newlines = content.bytes().filter(|&byte| byte == b'\n').count();
    newlines + usize::from(!content.is_empty() && !content.ends_with('\n'))
}

/// True when `path` stays inside `root` after resolving `.` and `..` lexically. Used to tell a
/// missing file inside the workspace apart from a path that escapes it.
fn lexically_within(path: &std::path::Path, root: &std::path::Path) -> bool {
    use std::path::{Component, PathBuf};
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_call(input: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "call-1".into(),
            name: "read_file".into(),
            input,
        }
    }

    fn numbered_lines(count: usize) -> String {
        (1..=count).map(|n| format!("line {n}\n")).collect()
    }

    async fn read(dir: &tempfile::TempDir, input: serde_json::Value) -> ToolResult {
        ReadFileTool::new(dir.path().to_path_buf())
            .execute(&make_call(input))
            .await
    }

    #[tokio::test]
    async fn small_file_is_returned_whole_without_a_header() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let result = read(&dir, serde_json::json!({ "path": "a.txt" })).await;

        assert!(result.success, "{result:?}");
        assert_eq!(result.output, "one\ntwo\nthree\n");
    }

    #[tokio::test]
    async fn whole_file_is_unchanged_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let content = "crlf\r\nno newline at the end";
        std::fs::write(dir.path().join("a.txt"), content).unwrap();

        let result = read(&dir, serde_json::json!({ "path": "a.txt" })).await;

        assert_eq!(result.output, content);
    }

    #[tokio::test]
    async fn empty_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();

        let result = read(&dir, serde_json::json!({ "path": "empty.txt" })).await;

        assert!(result.success, "{result:?}");
        assert_eq!(result.output, "");
    }

    #[tokio::test]
    async fn ranged_read_returns_the_lines_with_a_header() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();

        let result = read(
            &dir,
            serde_json::json!({ "path": "a.txt", "start_line": 2, "end_line": 3 }),
        )
        .await;

        assert!(result.success, "{result:?}");
        assert_eq!(
            result.output,
            "[showing lines 2-3 of 5. Pass start_line to continue.]\ntwo\nthree\n"
        );
    }

    #[tokio::test]
    async fn start_line_alone_reads_to_the_end_of_a_small_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree").unwrap();

        let result = read(
            &dir,
            serde_json::json!({ "path": "a.txt", "start_line": 2 }),
        )
        .await;

        assert_eq!(
            result.output,
            "[showing lines 2-3 of 3. Pass start_line to continue.]\ntwo\nthree"
        );
    }

    #[tokio::test]
    async fn end_line_past_the_end_is_clamped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();

        let result = read(
            &dir,
            serde_json::json!({ "path": "a.txt", "end_line": 500 }),
        )
        .await;

        assert_eq!(result.output, "one\ntwo\n");
    }

    #[tokio::test]
    async fn long_file_is_windowed_to_2000_lines_with_a_header() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.txt"), numbered_lines(5000)).unwrap();

        let first = read(&dir, serde_json::json!({ "path": "big.txt" })).await;

        assert!(first.success, "{first:?}");
        let (header, body) = first.output.split_once('\n').unwrap();
        assert_eq!(
            header,
            "[showing lines 1-2000 of 5000. Pass start_line to continue.]"
        );
        assert_eq!(body.lines().count(), 2000);
        assert!(body.starts_with("line 1\n"));
        assert!(body.ends_with("line 2000\n"));

        let next = read(
            &dir,
            serde_json::json!({ "path": "big.txt", "start_line": 2001 }),
        )
        .await;
        let (header, body) = next.output.split_once('\n').unwrap();
        assert_eq!(
            header,
            "[showing lines 2001-4000 of 5000. Pass start_line to continue.]"
        );
        assert!(body.starts_with("line 2001\n"));
    }

    #[tokio::test]
    async fn window_stops_before_the_output_cap() {
        let dir = tempfile::tempdir().unwrap();
        // 1000 lines of 100 chars each is far over the 30k cap.
        let content: String = (1..=1000).map(|n| format!("{n:0>99}\n")).collect();
        std::fs::write(dir.path().join("wide.txt"), content).unwrap();

        let result = read(&dir, serde_json::json!({ "path": "wide.txt" })).await;

        assert!(result.success, "{result:?}");
        assert!(result.output.chars().count() < MAX_TOOL_OUTPUT_CHARS);
        let (header, body) = result.output.split_once('\n').unwrap();
        let shown = body.lines().count();
        assert!(shown < 1000 && shown > 200, "shown {shown}");
        assert_eq!(
            header,
            format!("[showing lines 1-{shown} of 1000. Pass start_line to continue.]")
        );
    }

    #[tokio::test]
    async fn one_oversized_line_is_still_returned() {
        let dir = tempfile::tempdir().unwrap();
        let content = format!("{}\nsecond\n", "x".repeat(MAX_TOOL_OUTPUT_CHARS * 2));
        std::fs::write(dir.path().join("long.txt"), content).unwrap();

        let result = read(&dir, serde_json::json!({ "path": "long.txt" })).await;

        assert!(result.success, "{result:?}");
        assert!(
            result
                .output
                .starts_with("[showing lines 1-1 of 2. Pass start_line to continue.]\nxxx")
        );
    }

    #[tokio::test]
    async fn single_line_without_newline_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let content = "y".repeat(MAX_TOOL_OUTPUT_CHARS * 8);
        std::fs::write(dir.path().join("one-line.txt"), &content).unwrap();

        let result = read(&dir, serde_json::json!({ "path": "one-line.txt" })).await;

        assert!(result.success, "{result:?}");
        assert!(result.output.starts_with('y'));
        assert!(
            result
                .output
                .contains("[line truncated. Pass start_line to continue.]")
        );
        assert!(result.output.chars().count() <= MAX_TOOL_OUTPUT_CHARS * 4 + 80);
    }

    #[tokio::test]
    async fn start_line_past_the_end_reports_the_line_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let result = read(
            &dir,
            serde_json::json!({ "path": "a.txt", "start_line": 4 }),
        )
        .await;

        assert!(!result.success);
        let error = result.error.unwrap();
        assert!(error.contains("start_line 4"), "{error}");
        assert!(error.contains("has 3 lines"), "{error}");
    }

    #[tokio::test]
    async fn start_line_past_the_end_of_an_empty_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();

        let result = read(
            &dir,
            serde_json::json!({ "path": "empty.txt", "start_line": 2 }),
        )
        .await;

        assert!(!result.success);
        assert!(result.error.unwrap().contains("has 0 lines"));
    }

    #[tokio::test]
    async fn invalid_ranges_are_rejected_with_guidance() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();

        for input in [
            serde_json::json!({ "path": "a.txt", "start_line": 0 }),
            serde_json::json!({ "path": "a.txt", "start_line": -3 }),
            serde_json::json!({ "path": "a.txt", "end_line": "soon" }),
            serde_json::json!({ "path": "a.txt", "start_line": 2, "end_line": 1 }),
        ] {
            let result = read(&dir, input.clone()).await;
            assert!(!result.success, "{input}");
            assert!(result.error.unwrap().contains("_line"), "{input}");
        }
    }

    #[tokio::test]
    async fn numeric_strings_and_whole_floats_are_accepted_as_line_numbers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();

        for (start, end) in [
            (serde_json::json!("2"), serde_json::json!("2")),
            (serde_json::json!(2.0), serde_json::json!(2.0)),
        ] {
            let result = read(
                &dir,
                serde_json::json!({ "path": "a.txt", "start_line": start, "end_line": end }),
            )
            .await;

            assert!(result.success, "{result:?}");
            assert!(result.output.ends_with("\ntwo\n"), "{result:?}");
        }
    }

    #[tokio::test]
    async fn missing_file_inside_the_workspace_is_not_reported_as_outside() {
        let dir = tempfile::tempdir().unwrap();

        let result = read(&dir, serde_json::json!({ "path": "nonexistent.txt" })).await;

        assert!(!result.success);
        assert_eq!(result.error.unwrap(), "File not found: nonexistent.txt");
    }

    #[tokio::test]
    async fn paths_outside_the_workspace_are_rejected() {
        let dir = tempfile::tempdir().unwrap();

        let result = read(&dir, serde_json::json!({ "path": "../elsewhere.txt" })).await;

        assert!(!result.success);
        assert_eq!(result.error.unwrap(), "Path is outside the workspace");
    }

    #[tokio::test]
    async fn successful_reads_record_the_whole_file_in_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let ledger = Arc::new(FileLedger::new(dir.path().to_path_buf()));
        let tool = ReadFileTool::with_ledger(dir.path().to_path_buf(), ledger.clone());

        let rejected = tool
            .execute(&make_call(
                serde_json::json!({ "path": "a.txt", "start_line": 9 }),
            ))
            .await;
        assert!(!rejected.success);
        assert!(ledger.check_edit(&path, "one\ntwo\nthree\n").is_err());

        let ranged = tool
            .execute(&make_call(
                serde_json::json!({ "path": "a.txt", "start_line": 2, "end_line": 2 }),
            ))
            .await;
        assert!(ranged.success, "{ranged:?}");
        assert!(ledger.check_edit(&path, "one\ntwo\nthree\n").is_ok());
    }

    #[test]
    fn definition_describes_the_paging_parameters() {
        let definition = ReadFileTool::new(std::path::PathBuf::from(".")).definition();

        assert_eq!(definition.name, "read_file");
        assert!(definition.description.contains("start_line"));
        assert!(definition.description.contains("end_line"));
        assert!(
            definition
                .description
                .contains("[showing lines 1-2000 of 5000. Pass start_line to continue.]")
        );
        let properties = &definition.parameters["properties"];
        assert_eq!(properties["start_line"]["type"], "integer");
        assert_eq!(properties["end_line"]["type"], "integer");
        assert_eq!(
            definition.parameters["required"],
            serde_json::json!(["path"])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_root_reached_through_a_symlink_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("a.txt"), "hello\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let result = ReadFileTool::new(link)
            .execute(&make_call(serde_json::json!({ "path": "a.txt" })))
            .await;

        assert!(result.success, "{result:?}");
        assert_eq!(result.output, "hello\n");
    }

    #[test]
    fn count_lines_matches_editor_numbering() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("\n"), 1);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("a\r\nb\r\n"), 2);
    }
}
