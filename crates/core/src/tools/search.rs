use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use nca_common::tool::{ToolCall, ToolDefinition, ToolResult};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use super::ToolExecutor;

const DEFAULT_MAX_RESULTS: usize = 100;
/// Matches counted past the shown ones before the search stops.
const MAX_COUNTED_MATCHES: usize = 10_000;
/// Longest line shown, in characters. Minified files put a whole program on one line.
const MAX_LINE_CHARS: usize = 300;
/// Longest ripgrep error shown, in characters.
const MAX_ERROR_CHARS: usize = 1_000;
/// Characters shown before the match when a long line is cut.
const LINE_LEAD_CHARS: usize = 80;

/// Code search tool that shells out to ripgrep and returns matches grouped by file.
pub struct SearchCodeTool {
    workspace_root: PathBuf,
}

impl SearchCodeTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root }
    }
}

fn relative_search_root(workspace_root: &Path, scope: Option<&str>) -> Result<String, String> {
    let Some(scope) = scope.map(str::trim).filter(|scope| !scope.is_empty()) else {
        return Ok(".".into());
    };

    let canonical_root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let candidate = workspace_root.join(scope);
    let canonical = candidate
        .canonicalize()
        .map_err(|err| format!("Failed to resolve search path '{scope}': {err}"))?;
    if !canonical.starts_with(&canonical_root) {
        return Err("Search path is outside the workspace".into());
    }
    canonical
        .strip_prefix(&canonical_root)
        .map(|path| {
            let rendered = path.display().to_string();
            if rendered.is_empty() {
                ".".into()
            } else {
                rendered
            }
        })
        .map_err(|_| "Failed to render search path relative to workspace".into())
}

fn json_text(value: &Value) -> &str {
    value.get("text").and_then(Value::as_str).unwrap_or("")
}

/// The part of `line` worth showing: all of it, or a window around the byte offset `at`.
fn clip_line(line: &str, at: usize) -> String {
    let line = line.trim_end();
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let before = line
        .char_indices()
        .take_while(|(index, _)| *index < at)
        .count();
    let skip = before.saturating_sub(LINE_LEAD_CHARS);
    let window: String = line.chars().skip(skip).take(MAX_LINE_CHARS).collect();
    let lead = if skip > 0 { "…" } else { "" };
    let tail = if skip + MAX_LINE_CHARS < line.chars().count() {
        "…"
    } else {
        ""
    };
    format!("{lead}{window}{tail}")
}

/// Renders ripgrep's JSON events as compact text.
///
/// Each file is a heading, followed by `line:column: text` for a match and `line- text` for
/// context. Repeating the path and field names per match would cost several times the tokens.
struct Report {
    max_results: usize,
    context: bool,
    context_after: u64,
    last_match: Option<u64>,
    text: String,
    path: String,
    path_shown: bool,
    last_line: Option<u64>,
    shown: usize,
    total: usize,
}

impl Report {
    fn new(max_results: usize, context_before: u64, context_after: u64) -> Self {
        Self {
            max_results,
            context: context_before > 0 || context_after > 0,
            context_after,
            last_match: None,
            text: String::new(),
            path: String::new(),
            path_shown: false,
            last_line: None,
            shown: 0,
            total: 0,
        }
    }

    fn add(&mut self, event: &Value) {
        let data = &event["data"];
        match event["type"].as_str() {
            Some("begin") => {
                let path = json_text(&data["path"]);
                self.path = path.strip_prefix("./").unwrap_or(path).to_string();
                self.path_shown = false;
                self.last_line = None;
                self.last_match = None;
            }
            Some("context") => {
                let line = data["line_number"].as_u64().unwrap_or(0);
                if self.shown >= self.max_results && !self.follows_shown_match(line) {
                    return;
                }
                self.start_line(line);
                let text = clip_line(json_text(&data["lines"]), 0);
                let _ = writeln!(self.text, "{line}- {text}");
            }
            Some("match") => self.add_match(data),
            _ => {}
        }
    }

    /// Whether `line` is trailing context of the last match shown.
    fn follows_shown_match(&self, line: u64) -> bool {
        self.last_match
            .is_some_and(|last| line > last && line - last <= self.context_after)
    }

    fn add_match(&mut self, data: &Value) {
        let starts: Vec<usize> = data["submatches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|submatch| submatch["start"].as_u64())
            .filter_map(|start| usize::try_from(start).ok())
            .collect();
        self.total += starts.len();
        let room = self.max_results.saturating_sub(self.shown);
        let Some(first) = starts.first().filter(|_| room > 0) else {
            return;
        };
        self.shown += starts.len().min(room);
        let line = data["line_number"].as_u64().unwrap_or(0);
        self.start_line(line);
        self.last_match = Some(line);
        let columns = starts
            .iter()
            .take(room)
            .map(|start| (start + 1).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let text = clip_line(json_text(&data["lines"]), *first);
        let _ = writeln!(self.text, "{line}:{columns}: {text}");
    }

    /// Write the file heading before its first line, and mark gaps between context blocks.
    fn start_line(&mut self, line: u64) {
        if !self.path_shown {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str(&self.path);
            self.text.push('\n');
            self.path_shown = true;
        } else if self.last_line.is_some_and(|last| line > last + 1) && self.context {
            self.text.push_str("--\n");
        }
        self.last_line = Some(line);
    }

    fn finish(mut self, stopped: bool) -> String {
        if self.total == 0 {
            return "No matches".into();
        }
        if self.total > self.shown {
            let more = if stopped { "more than " } else { "" };
            let _ = write!(
                self.text,
                "\n[showing {} of {more}{} matches; narrow with path, glob, or a more specific pattern]",
                self.shown, self.total
            );
        }
        self.text.trim_end().to_string()
    }
}

#[async_trait::async_trait]
impl ToolExecutor for SearchCodeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "search_code".into(),
            description:
                "Search code with ripgrep. Matches are grouped by file as `line:column: text`"
                    .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Pattern to search for"
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional file or directory path to search inside, relative to workspace root"
                    },
                    "glob": {
                        "type": "string",
                        "description": "Optional file glob filter (e.g. '*.rs')"
                    },
                    "fixed_strings": {
                        "type": "boolean",
                        "description": "Treat pattern as a literal string instead of a regex"
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Whether matching should be case-sensitive. Defaults to true."
                    },
                    "word": {
                        "type": "boolean",
                        "description": "Require matches to occur on word boundaries"
                    },
                    "context_before": {
                        "type": "integer",
                        "description": "Number of context lines to include before each match"
                    },
                    "context_after": {
                        "type": "integer",
                        "description": "Number of context lines to include after each match"
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "Maximum number of matches to return (default 100)"
                    }
                },
                "required": ["pattern"]
            }),
        }
    }

    fn stops_on_cancel(&self) -> bool {
        true
    }

    async fn execute(&self, call: &ToolCall) -> ToolResult {
        let pattern = call.input["pattern"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        if pattern.is_empty() {
            return ToolResult {
                call_id: call.id.clone(),
                success: false,
                output: String::new(),
                error: Some("pattern must not be empty".into()),
            };
        }

        let scope = call.input["path"].as_str();
        let search_root = match relative_search_root(&self.workspace_root, scope) {
            Ok(path) => path,
            Err(err) => {
                return ToolResult {
                    call_id: call.id.clone(),
                    success: false,
                    output: String::new(),
                    error: Some(err),
                };
            }
        };

        let glob = call.input["glob"].as_str().map(str::to_string);
        let fixed_strings = call.input["fixed_strings"].as_bool().unwrap_or(false);
        let case_sensitive = call.input["case_sensitive"].as_bool().unwrap_or(true);
        let word = call.input["word"].as_bool().unwrap_or(false);
        let context_before = call.input["context_before"].as_u64().unwrap_or(0);
        let context_after = call.input["context_after"].as_u64().unwrap_or(0);
        let max_results = call.input["max_results"]
            .as_u64()
            .map_or(DEFAULT_MAX_RESULTS, |max| {
                usize::try_from(max).unwrap_or(usize::MAX)
            });

        let mut cmd = tokio::process::Command::new("rg");
        cmd.arg("--json")
            .arg("--color=never")
            .current_dir(&self.workspace_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if fixed_strings {
            cmd.arg("--fixed-strings");
        }
        if !case_sensitive {
            cmd.arg("--ignore-case");
        }
        if word {
            cmd.arg("--word-regexp");
        }
        if context_before > 0 {
            cmd.arg("--before-context").arg(context_before.to_string());
        }
        if context_after > 0 {
            cmd.arg("--after-context").arg(context_after.to_string());
        }
        if let Some(glob) = &glob {
            cmd.arg("--glob").arg(glob);
        }

        // `-e` and `--` keep a pattern such as `-> Result` from being read as an option.
        cmd.arg("-e").arg(&pattern).arg("--").arg(&search_root);

        let report = Report::new(max_results, context_before, context_after);
        let (output, error) = match run_search(cmd, report).await {
            Ok(output) => (output, None),
            Err(error) => (String::new(), Some(error)),
        };
        ToolResult {
            call_id: call.id.clone(),
            success: error.is_none(),
            output,
            error,
        }
    }
}

/// Run ripgrep and render its events as they arrive, so a broad search is never held in memory.
async fn run_search(
    mut command: tokio::process::Command,
    mut report: Report,
) -> Result<String, String> {
    let mut child = command
        .spawn()
        .map_err(|err| format!("Failed to run ripgrep: {err}"))?;
    let stdout = child.stdout.take().ok_or("ripgrep has no output pipe")?;
    let mut stderr = child.stderr.take().ok_or("ripgrep has no error pipe")?;

    // Read on its own task: a full error pipe would stop ripgrep from writing matches.
    let errors = tokio::spawn(async move {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text).await;
        text
    });

    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("Failed to read ripgrep output: {err}"))?
    {
        let event: Value = serde_json::from_str(&line)
            .map_err(|err| format!("Failed to parse ripgrep JSON output: {err}"))?;
        report.add(&event);
        if report.total >= report.shown + MAX_COUNTED_MATCHES {
            return Ok(report.finish(true));
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|err| format!("Failed to run ripgrep: {err}"))?;
    let exit_code = status.code().unwrap_or(-1);
    if matches!(exit_code, 0 | 1) {
        return Ok(report.finish(false));
    }
    let errors = errors.await.unwrap_or_default();
    let errors = String::from_utf8_lossy(&errors);
    let detail: String = errors.trim().chars().take(MAX_ERROR_CHARS).collect();
    if report.total == 0 {
        return Err(format!(
            "ripgrep failed with exit code {exit_code}: {detail}"
        ));
    }
    // ripgrep also fails when it could read only some of the files. Those matches are still good.
    Ok(format!(
        "{}\n\n[incomplete: some paths could not be searched: {detail}]",
        report.finish(false)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn search(files: &[(&str, &str)], input: serde_json::Value) -> ToolResult {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, content).expect("write");
        }
        SearchCodeTool::new(dir.path().to_path_buf())
            .execute(&ToolCall {
                id: "call-1".into(),
                name: "search_code".into(),
                input,
            })
            .await
    }

    #[tokio::test]
    async fn matches_are_grouped_by_file_with_line_and_column() {
        let result = search(
            &[(
                "src/lib.rs",
                "fn alpha() {}\nfn beta() { alpha(); alpha(); }\n",
            )],
            serde_json::json!({ "pattern": "alpha", "fixed_strings": true, "glob": "*.rs" }),
        )
        .await;
        assert!(result.success, "{result:?}");
        assert_eq!(
            result.output,
            "src/lib.rs\n1:4: fn alpha() {}\n2:13,22: fn beta() { alpha(); alpha(); }"
        );
    }

    #[tokio::test]
    async fn no_matches_is_a_success() {
        let result = search(
            &[("main.rs", "fn present() {}\n")],
            serde_json::json!({ "pattern": "missing_symbol" }),
        )
        .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.output, "No matches");
    }

    #[tokio::test]
    async fn fixed_strings_match_metacharacters_literally() {
        let result = search(
            &[("main.rs", "foo.bar();\nfooxbar();\n")],
            serde_json::json!({ "pattern": "foo.bar", "fixed_strings": true }),
        )
        .await;
        assert_eq!(result.output, "main.rs\n1:1: foo.bar();");
    }

    #[tokio::test]
    async fn pattern_that_looks_like_an_option_is_searched() {
        let result = search(
            &[("main.rs", "fn a() -> u8 { 1 }\n")],
            serde_json::json!({ "pattern": "-> u8", "fixed_strings": true }),
        )
        .await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.output, "main.rs\n1:8: fn a() -> u8 { 1 }");
    }

    #[tokio::test]
    async fn context_lines_are_marked_and_gaps_are_shown() {
        let result = search(
            &[("a.txt", "one\nhit\nthree\nfour\nfive\nsix\nhit\n")],
            serde_json::json!({ "pattern": "hit", "context_before": 1, "context_after": 1 }),
        )
        .await;
        assert_eq!(
            result.output,
            "a.txt\n1- one\n2:1: hit\n3- three\n--\n6- six\n7:1: hit"
        );
    }

    #[tokio::test]
    async fn the_last_shown_match_keeps_its_trailing_context() {
        let result = search(
            &[("a.txt", "hit\nafter one\nafter two\nfour\nhit\nlast\n")],
            serde_json::json!({ "pattern": "hit", "context_after": 2, "max_results": 1 }),
        )
        .await;
        assert!(
            result
                .output
                .starts_with("a.txt\n1:1: hit\n2- after one\n3- after two\n\n[showing 1 of 2"),
            "{}",
            result.output
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_partly_failed_search_says_it_is_incomplete() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), "hit\n").expect("write");
        // A link to itself cannot be opened by any user, unlike a file without read permission.
        std::os::unix::fs::symlink("loop.txt", dir.path().join("loop.txt")).expect("link");
        let mut command = tokio::process::Command::new("rg");
        command
            .args(["--json", "hit", "a.txt", "loop.txt"])
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = run_search(command, Report::new(10, 0, 0))
            .await
            .expect("matches are kept");
        assert!(output.starts_with("a.txt\n1:1: hit"), "{output}");
        assert!(output.contains("[incomplete"), "{output}");
        assert!(output.contains("loop.txt"), "{output}");
    }

    #[tokio::test]
    async fn results_past_the_limit_are_counted_not_shown() {
        let result = search(
            &[("a.txt", &"hit\n".repeat(30))],
            serde_json::json!({ "pattern": "hit", "max_results": 2 }),
        )
        .await;
        assert_eq!(result.output.matches(": hit").count(), 2);
        assert!(result.output.contains("showing 2 of 30 matches"));
    }

    #[tokio::test]
    async fn long_lines_are_cut_around_the_match() {
        let line = format!("{}needle{}\n", "a".repeat(5_000), "b".repeat(5_000));
        let result = search(
            &[("min.js", &line)],
            serde_json::json!({ "pattern": "needle" }),
        )
        .await;
        assert!(result.output.contains("1:5001: …a"));
        assert!(result.output.contains("needle"));
        assert!(result.output.chars().count() < 400, "{}", result.output);
    }

    #[tokio::test]
    async fn invalid_regex_reports_the_reason() {
        let result = search(&[("a.txt", "x")], serde_json::json!({ "pattern": "(" })).await;
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("regex"));
    }
}
