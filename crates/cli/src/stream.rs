//! Event streaming with beautiful TUI rendering
//!
//! This module provides streaming event rendering with Claude Code-inspired styling.

use crate::render::markdown;
use colored::Colorize;
use nca_common::event::{
    AgentEvent, EndReason, EventEnvelope, InteractiveQuestionPayload, QuestionSelection,
};
use nca_core::cost::{cache_hit_percent, format_cost_usd};
use nca_runtime::ipc::IpcHandle;
use nca_runtime::supervisor;
use nca_tui::ipc_pending::{ApprovalPendingMap, QuestionPendingMap};
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use tokio::sync::oneshot;

type EventEnvelopeFn = Arc<dyn Fn(&EventEnvelope) + Send + Sync>;

/// Blocking stdin prompt for `--no-tui` human stream when `ask_question` runs.
fn prompt_question_stdio(q: &InteractiveQuestionPayload) -> io::Result<QuestionSelection> {
    let mut err = io::stderr();
    writeln!(err)?;
    writeln!(err, "[question] {}", q.prompt)?;
    writeln!(err, "  [0] suggested: {}", q.suggested_answer)?;
    for (i, o) in q.options.iter().enumerate() {
        writeln!(err, "  [{}] ({}) {}", i + 1, o.id, q.option_label(i))?;
    }
    if q.allow_custom {
        writeln!(err, "  [c] custom text")?;
    }
    write!(
        err,
        "Choice (0, 1–{}{}): ",
        q.options.len(),
        if q.allow_custom { ", c" } else { "" }
    )?;
    err.flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let t = line.trim();
    if t == "0" || t.eq_ignore_ascii_case("s") {
        return Ok(QuestionSelection::Suggested);
    }
    if q.allow_custom && (t.eq_ignore_ascii_case("c") || t.eq_ignore_ascii_case("custom")) {
        write!(err, "Custom answer> ")?;
        err.flush()?;
        let mut custom = String::new();
        io::stdin().read_line(&mut custom)?;
        let custom = custom.trim().to_string();
        if custom.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty custom answer",
            ));
        }
        return Ok(QuestionSelection::Custom { text: custom });
    }
    if let Ok(n) = t.parse::<usize>()
        && n >= 1
        && n <= q.options.len()
    {
        return Ok(QuestionSelection::Option {
            option_id: q.options[n - 1].id.clone(),
        });
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid choice; use 0, 1–n, or c",
    ))
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum StreamMode {
    Off,
    Human,
    Ndjson,
}

/// Real-time streaming stats
#[derive(Clone)]
struct StreamStats {
    input_tokens: Arc<AtomicU64>,
    cached_input_tokens: Arc<AtomicU64>,
    output_tokens: Arc<AtomicU64>,
    /// `f64` bits, so sub-cent estimates keep their value.
    estimated_cost: Arc<AtomicU64>,
    /// True while a transient "writing…" line is on screen.
    status_visible: Arc<AtomicBool>,
    #[allow(dead_code)]
    start_time: Instant,
}

impl StreamStats {
    fn new() -> Self {
        Self {
            input_tokens: Arc::new(AtomicU64::new(0)),
            cached_input_tokens: Arc::new(AtomicU64::new(0)),
            output_tokens: Arc::new(AtomicU64::new(0)),
            estimated_cost: Arc::new(AtomicU64::new(0f64.to_bits())),
            status_visible: Arc::new(AtomicBool::new(false)),
            start_time: Instant::now(),
        }
    }

    fn update_cost(&self, input: u64, cached_input: u64, output: u64, cost_usd: f64) {
        self.input_tokens.store(input, Ordering::Relaxed);
        self.cached_input_tokens
            .store(cached_input, Ordering::Relaxed);
        self.output_tokens.store(output, Ordering::Relaxed);
        self.estimated_cost
            .store(cost_usd.to_bits(), Ordering::Relaxed);
    }

    fn cached_input_tokens(&self) -> u64 {
        self.cached_input_tokens.load(Ordering::Relaxed)
    }

    /// Counts one streamed token and returns the new total.
    fn record_output_token(&self) -> u64 {
        self.output_tokens.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn input_tokens(&self) -> u64 {
        self.input_tokens.load(Ordering::Relaxed)
    }

    fn output_tokens(&self) -> u64 {
        self.output_tokens.load(Ordering::Relaxed)
    }

    fn estimated_cost_usd(&self) -> f64 {
        f64::from_bits(self.estimated_cost.load(Ordering::Relaxed))
    }

    #[allow(dead_code)]
    fn elapsed_secs(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }
}

impl Default for StreamStats {
    fn default() -> Self {
        Self::new()
    }
}

struct IpcRebroadcast {
    event_tx: tokio::sync::broadcast::Sender<String>,
}

/// Spawns the stream task: event fanout (disk + IPC + rendering) and command consumer.
pub fn spawn_stream_task(
    rx: tokio::sync::mpsc::Receiver<AgentEvent>,
    mode: StreamMode,
    log_path: std::path::PathBuf,
    ipc_handle: Option<IpcHandle>,
    approval_pending: Option<ApprovalPendingMap>,
    question_pending: Option<QuestionPendingMap>,
    cancel_tx: Option<oneshot::Sender<()>>,
) -> tokio::task::JoinHandle<()> {
    let qp = question_pending.clone();
    let (event_tx_ipc, command_rx) = match ipc_handle {
        Some(h) => {
            let (etx, crx) = h.into_parts();
            (Some(etx), Some(crx))
        }
        None => (None, None),
    };

    if let Some(crx) = command_rx {
        supervisor::spawn_command_consumer(crx, approval_pending, question_pending, cancel_tx);
    }

    spawn_event_fanout_task(rx, mode, log_path, event_tx_ipc, qp)
}

pub fn spawn_event_fanout_task(
    rx: tokio::sync::mpsc::Receiver<AgentEvent>,
    mode: StreamMode,
    log_path: std::path::PathBuf,
    event_tx_ipc: Option<tokio::sync::broadcast::Sender<String>>,
    question_pending: Option<QuestionPendingMap>,
) -> tokio::task::JoinHandle<()> {
    let stats = StreamStats::new();

    let on_event: Option<EventEnvelopeFn> = match mode {
        StreamMode::Off => None,
        StreamMode::Ndjson => Some(Arc::new(|envelope: &EventEnvelope| {
            if let Ok(line) = serde_json::to_string(envelope) {
                println!("{line}");
            }
        })),
        StreamMode::Human => {
            let stats = stats.clone();
            Some(Arc::new(move |envelope: &EventEnvelope| {
                render_event(&envelope.event, &stats);
            }))
        }
    };

    let ipc_handle_rebuilt = event_tx_ipc.map(|tx| IpcRebroadcast { event_tx: tx });

    tokio::spawn(async move {
        use nca_common::event::EventEnvelope;
        use tokio::fs::OpenOptions;
        use tokio::io::AsyncWriteExt;

        let mut log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .await
            .ok();

        let mut event_id: u64 = 0;
        let mut rx = rx;
        let qp = question_pending;
        while let Some(event) = rx.recv().await {
            event_id += 1;
            let envelope = EventEnvelope::new(event_id, event.clone());

            // Encode once; the same line goes to IPC and the log.
            let line = serde_json::to_string(&envelope).ok();
            if let (Some(ipc), Some(line)) = (ipc_handle_rebuilt.as_ref(), line.as_ref()) {
                let _ = ipc.event_tx.send(line.clone());
            }
            if let (Some(file), Some(line)) = (log_file.as_mut(), line.as_ref()) {
                let mut record = String::with_capacity(line.len() + 1);
                record.push_str(line);
                record.push('\n');
                let _ = file.write_all(record.as_bytes()).await;
            }

            if let Some(ref cb) = on_event {
                cb(&envelope);
            }

            if let AgentEvent::QuestionRequested { ref question } = event
                && matches!(mode, StreamMode::Human)
                && std::io::stdin().is_terminal()
                && let Some(ref pending) = qp
            {
                let q = question.clone();
                let qid = q.question_id.clone();
                let pending = pending.clone();
                if let Ok(Ok(sel)) =
                    tokio::task::spawn_blocking(move || prompt_question_stdio(&q)).await
                    && let Ok(mut m) = pending.lock()
                    && let Some(tx) = m.remove(&qid)
                {
                    let _ = tx.send(sel);
                }
            }
        }
    })
}

// Claude Code-inspired color theme
mod theme {
    use colored::Color;

    pub const CLEAR_LINE: &str = "\x1B[2K";

    pub const USER_BG: Color = Color::TrueColor {
        r: 0,
        g: 145,
        b: 191,
    };
    pub const ASSISTANT_BG: Color = Color::TrueColor {
        r: 137,
        g: 87,
        b: 220,
    };
    pub const TOOL_BG: Color = Color::TrueColor {
        r: 58,
        g: 170,
        b: 214,
    };

    pub const SUCCESS: Color = Color::TrueColor {
        r: 63,
        g: 185,
        b: 80,
    };
    pub const ERROR: Color = Color::TrueColor {
        r: 248,
        g: 81,
        b: 73,
    };
    pub const WARNING: Color = Color::TrueColor {
        r: 210,
        g: 153,
        b: 34,
    };

    pub const TEXT: Color = Color::TrueColor {
        r: 220,
        g: 220,
        b: 230,
    };
    pub const TEXT_DIM: Color = Color::TrueColor {
        r: 150,
        g: 150,
        b: 160,
    };
}

/// Current terminal width, clamped so long replies stay readable.
fn text_width() -> usize {
    // A pty without a window size reports 0 columns; treat that as unknown.
    let cols = crossterm::terminal::size()
        .map(|(cols, _)| usize::from(cols))
        .ok()
        .filter(|cols| *cols > 0)
        .unwrap_or(100);
    cols.clamp(40, 110)
}

fn stdout_is_tty() -> bool {
    io::stdout().is_terminal()
}

/// Colors and styles only when writing to a terminal that has not opted out via `NO_COLOR`.
fn stdout_is_colored() -> bool {
    stdout_is_tty() && std::env::var_os("NO_COLOR").is_none()
}

/// Remove the transient "writing…" line before printing anything else.
fn clear_status(stats: &StreamStats) {
    if stats.status_visible.swap(false, Ordering::Relaxed) && stdout_is_tty() {
        print!("\r{}", theme::CLEAR_LINE);
        let _ = io::stdout().flush();
    }
}

/// `1234567` -> `1,234,567`.
fn fmt_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Collapse whitespace and cut to `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// The most useful single argument of a tool call, for the call line.
fn tool_summary(input: &serde_json::Value) -> String {
    const KEYS: [&str; 7] = [
        "command",
        "path",
        "file_path",
        "pattern",
        "query",
        "url",
        "prompt",
    ];
    KEYS.iter()
        .find_map(|key| input.get(*key).and_then(serde_json::Value::as_str))
        .map(|text| one_line(text, 80))
        .unwrap_or_default()
}

/// Session ids share a long prefix (`session-<time>-<pid>-<n>`); show the unique tail.
fn short_id(id: &str) -> String {
    let parts: Vec<&str> = id.rsplit('-').take(2).collect();
    parts.into_iter().rev().collect::<Vec<_>>().join("-")
}

fn rule(width: usize) -> String {
    "─".repeat(width)
}

/// Render a single event for the human stream.
fn render_event(event: &AgentEvent, stats: &StreamStats) {
    if !matches!(event, AgentEvent::TokensStreamed { .. }) {
        clear_status(stats);
    }
    match event {
        AgentEvent::SessionStarted { model, .. } => {
            println!("  {}", model.color(theme::TEXT_DIM));
        }
        AgentEvent::TokensStreamed { .. } => {
            let count = stats.record_output_token();
            if stdout_is_tty() && count % 32 == 1 {
                print!(
                    "\r{}  {}",
                    theme::CLEAR_LINE,
                    format!("writing… {} tokens", fmt_count(count)).color(theme::TEXT_DIM)
                );
                let _ = io::stdout().flush();
                stats.status_visible.store(true, Ordering::Relaxed);
            }
        }
        AgentEvent::ToolCallStarted { tool, input, .. } => {
            let summary = tool_summary(input);
            let detail = if summary.is_empty() {
                String::new()
            } else {
                format!("  {}", summary.color(theme::TEXT_DIM))
            };
            println!(
                "  {} {}{detail}",
                "⚡".color(theme::TOOL_BG),
                tool.color(theme::TOOL_BG).bold()
            );
        }
        AgentEvent::ToolCallCompleted { output, .. } => {
            if output.success {
                println!(
                    "    {} {}",
                    "✓".color(theme::SUCCESS),
                    "done".color(theme::TEXT_DIM)
                );
            } else {
                let reason = output.error.as_deref().unwrap_or("failed");
                println!(
                    "    {} {}",
                    "✗".color(theme::ERROR),
                    one_line(reason, 160).color(theme::ERROR)
                );
            }
        }
        AgentEvent::ApprovalRequested {
            tool, description, ..
        } => {
            println!(
                "  {} {} {}",
                "?".color(theme::WARNING).bold(),
                tool.color(theme::WARNING),
                one_line(description, 160).color(theme::TEXT_DIM)
            );
        }
        AgentEvent::ApprovalResolved { approved, .. } => {
            if *approved {
                println!(
                    "    {} {}",
                    "✓".color(theme::SUCCESS),
                    "approved".color(theme::TEXT_DIM)
                );
            } else {
                println!(
                    "    {} {}",
                    "✗".color(theme::ERROR),
                    "denied".color(theme::ERROR)
                );
            }
        }
        AgentEvent::QuestionRequested { question } => {
            println!();
            println!(
                "  {} {}",
                "?".color(theme::WARNING).bold(),
                question.prompt.color(theme::TEXT).bold()
            );
            println!(
                "    {} {}",
                "[0]".color(theme::SUCCESS),
                format!("suggested: {}", question.suggested_answer).color(theme::TEXT_DIM)
            );
            for i in 0..question.options.len() {
                println!(
                    "    {} {}",
                    format!("[{}]", i + 1).color(theme::TOOL_BG),
                    question.option_label(i).color(theme::TEXT)
                );
            }
            if question.allow_custom {
                println!("    {}", "[c] custom text".color(theme::TEXT_DIM));
            }
        }
        AgentEvent::QuestionResolved { selection, .. } => {
            let answer = match selection {
                QuestionSelection::Option { option_id } => format!("option {option_id}"),
                QuestionSelection::Custom { .. } => "custom answer".to_string(),
                QuestionSelection::Suggested => "suggested answer".to_string(),
            };
            println!(
                "    {} {}",
                "✓".color(theme::SUCCESS),
                format!("answered: {answer}").color(theme::TEXT_DIM)
            );
        }
        AgentEvent::TodosUpdated { todos } => {
            let done = todos
                .iter()
                .filter(|t| {
                    matches!(
                        t.status,
                        nca_common::todo::TodoStatus::Completed
                            | nca_common::todo::TodoStatus::Cancelled
                    )
                })
                .count();
            println!(
                "  {} {}",
                "✓".color(theme::SUCCESS),
                format!("todos {done}/{} done", todos.len()).color(theme::TEXT_DIM)
            );
        }
        AgentEvent::ContextWarning { message } => {
            println!(
                "  {} {}",
                "!".color(theme::WARNING),
                message.color(theme::WARNING)
            );
        }
        AgentEvent::ContextCompaction { phase, message, .. } => {
            if phase == "completed" || phase == "dry_run" {
                println!(
                    "  {} {}",
                    "↻".color(theme::TOOL_BG),
                    message.color(theme::TEXT_DIM)
                );
            }
        }
        AgentEvent::CostUpdated {
            input_tokens,
            cached_input_tokens,
            output_tokens,
            estimated_cost_usd,
        } => {
            stats.update_cost(
                *input_tokens,
                *cached_input_tokens,
                *output_tokens,
                *estimated_cost_usd,
            );
        }
        AgentEvent::SessionEnded { reason } => {
            let (label, color) = match reason {
                EndReason::Completed => ("done", theme::SUCCESS),
                EndReason::Cancelled => ("cancelled", theme::WARNING),
                EndReason::Error => ("error", theme::ERROR),
                EndReason::UserExit => ("exited", theme::TEXT_DIM),
            };
            let (input, output) = (stats.input_tokens(), stats.output_tokens());
            let cache = match cache_hit_percent(input, stats.cached_input_tokens()) {
                Some(percent) => format!(" · {percent}% cached"),
                None => String::new(),
            };
            let usage = format!(
                "session {} in · {} out{cache} · {}",
                fmt_count(input),
                fmt_count(output),
                format_cost_usd(stats.estimated_cost_usd(), input + output)
            );
            println!();
            println!(
                "  {} {}  {}",
                "●".color(color),
                label.color(color),
                usage.color(theme::TEXT_DIM)
            );
        }
        AgentEvent::Error { message } => {
            println!();
            println!(
                "  {} {}",
                "✗".color(theme::ERROR),
                message.color(theme::ERROR)
            );
        }
        AgentEvent::ChildSessionSpawned {
            child_session_id,
            task,
            ..
        } => {
            println!(
                "  {} sub-agent {} — {}",
                "⚡".color(theme::TOOL_BG).bold(),
                short_id(child_session_id).as_str().color(theme::TEXT_DIM),
                one_line(task, 100).color(theme::TEXT_DIM)
            );
        }
        AgentEvent::ChildSessionActivity {
            child_session_id,
            phase,
            detail,
        } => {
            println!(
                "  {} {} · {} · {}",
                "↳".color(theme::TOOL_BG),
                short_id(child_session_id).as_str().color(theme::TEXT_DIM),
                phase.color(theme::TEXT_DIM),
                detail.color(theme::TEXT_DIM)
            );
        }
        AgentEvent::ChildSessionCompleted {
            child_session_id,
            status,
            ..
        } => {
            println!(
                "  {} sub-agent {} {}",
                "✓".color(theme::SUCCESS),
                short_id(child_session_id).as_str().color(theme::TEXT_DIM),
                status.color(theme::TEXT_DIM)
            );
        }
        AgentEvent::MessageReceived { role, content } => match role.as_str() {
            "user" => {
                println!();
                let mut lines = content.lines();
                if let Some(first) = lines.next() {
                    println!("  {} {}", "❯".color(theme::USER_BG).bold(), first.bold());
                }
                for line in lines {
                    println!("    {line}");
                }
            }
            "assistant" => {
                if content.trim().is_empty() {
                    return;
                }
                let width = text_width();
                println!();
                println!(
                    "  {} {}",
                    "nca".color(theme::ASSISTANT_BG).bold(),
                    rule(width.saturating_sub(7)).color(theme::TEXT_DIM)
                );
                let body = markdown::render(content, width.saturating_sub(2));
                let body = if stdout_is_colored() {
                    body
                } else {
                    markdown::strip_ansi(&body)
                };
                for line in body.lines() {
                    println!("  {line}");
                }
            }
            other => {
                println!();
                println!(
                    "  {} {}",
                    other.color(theme::WARNING).bold(),
                    content.color(theme::TEXT)
                );
            }
        },
        _ => {}
    }
}

/// Public wrapper for rendering a single event (used by main.rs)
pub fn render_human_event(event: &AgentEvent) {
    let stats = StreamStats::new();
    render_event(event, &stats);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nca_common::event::{InteractiveQuestionPayload, QuestionOption};

    #[test]
    fn render_question_requested_does_not_panic() {
        let ev = AgentEvent::QuestionRequested {
            question: InteractiveQuestionPayload {
                question_id: "q-1".into(),
                call_id: "c".into(),
                prompt: "Test?".into(),
                options: vec![QuestionOption {
                    id: "x".into(),
                    label: "X".into(),
                }],
                allow_custom: true,
                suggested_answer: "X".into(),
            },
        };
        render_human_event(&ev);
    }
}

#[cfg(test)]
mod short_id_tests {
    use super::short_id;

    #[test]
    fn short_id_keeps_the_unique_tail_of_a_session_id() {
        assert_eq!(short_id("session-1796713860902308-99622-4"), "99622-4");
        assert_eq!(short_id("abc"), "abc");
    }
}
