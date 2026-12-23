use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::tool::ToolResult;

/// Real-time busy state indicator for CLI rendering.
/// Reflects the current processing state of the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusyState {
    /// Agent is idle and ready for input.
    Idle,
    /// Agent is thinking/planning (heavy computation, model reasoning).
    Thinking,
    /// Agent is streaming tokens from LLM.
    Streaming,
    /// Agent is executing a tool.
    ToolRunning,
    /// Agent is waiting for user approval on a tool call.
    ApprovalPending,
    /// Error or blocked state.
    Error,
}

impl BusyState {
    /// Human-readable label for this state.
    pub fn label(&self) -> &'static str {
        match self {
            BusyState::Idle => "idle",
            BusyState::Thinking => "thinking",
            BusyState::Streaming => "streaming",
            BusyState::ToolRunning => "tool",
            BusyState::ApprovalPending => "approval",
            BusyState::Error => "error",
        }
    }
}

/// Envelope for events written to disk, with stable id and timestamp for ordering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub ts: Option<DateTime<Utc>>,
    pub event: AgentEvent,
}

impl EventEnvelope {
    pub fn new(id: u64, event: AgentEvent) -> Self {
        Self {
            id,
            ts: Some(Utc::now()),
            event,
        }
    }

    /// Encode `event` as one line of the event log, without cloning it.
    pub fn encode_line(id: u64, event: &AgentEvent) -> serde_json::Result<String> {
        #[derive(Serialize)]
        struct Borrowed<'a> {
            id: u64,
            ts: Option<DateTime<Utc>>,
            event: &'a AgentEvent,
        }
        serde_json::to_string(&Borrowed {
            id,
            ts: Some(Utc::now()),
            event,
        })
    }
}

/// Events emitted by the agent runtime, broadcast over IPC to the CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AgentEvent {
    SessionStarted {
        session_id: String,
        workspace: PathBuf,
        model: String,
    },
    MessageReceived {
        role: String,
        content: String,
    },
    TokensStreamed {
        delta: String,
    },
    /// Incremental model reasoning / thinking text. Streamed as it arrives.
    ReasoningStreamed {
        delta: String,
    },
    ToolCallStarted {
        call_id: String,
        tool: String,
        input: serde_json::Value,
    },
    ToolCallCompleted {
        call_id: String,
        output: ToolResult,
    },
    ApprovalRequested {
        call_id: String,
        tool: String,
        description: String,
    },
    ApprovalResolved {
        call_id: String,
        approved: bool,
    },
    CostUpdated {
        /// Whole prompt tokens so far, cached parts included.
        input_tokens: u64,
        /// Prompt tokens served from the provider's cache so far. Absent in older logs.
        #[serde(default)]
        cached_input_tokens: u64,
        output_tokens: u64,
        /// USD at each model's price. Zero when no price is known (shown as `n/a`).
        estimated_cost_usd: f64,
        /// Prompt tokens of the latest request alone. Absent in older logs.
        #[serde(default)]
        context_tokens: u64,
    },
    Checkpoint {
        phase: String,
        detail: String,
        turn: u32,
    },
    SessionEnded {
        reason: EndReason,
    },
    Error {
        message: String,
    },
    Response {
        response: AgentResponse,
    },
    ChildSessionSpawned {
        parent_session_id: String,
        child_session_id: String,
        task: String,
        workspace: PathBuf,
        branch: Option<String>,
    },
    ChildSessionCompleted {
        parent_session_id: String,
        child_session_id: String,
        status: String,
    },
    /// Live activity from a child session (tools, checkpoints, nested spawns), for parent UI.
    ChildSessionActivity {
        child_session_id: String,
        /// Short label, e.g. tool name or checkpoint phase.
        phase: String,
        /// One-line detail for the sidebar/transcript.
        detail: String,
    },
    /// User must pick an option, use the suggested answer, or enter custom text.
    /// Emitted when the `ask_question` tool runs; answer via `AgentCommand::AnswerQuestion` or local CLI.
    QuestionRequested {
        question: InteractiveQuestionPayload,
    },
    /// Logged after the user (or orchestrator) answers a question.
    QuestionResolved {
        question_id: String,
        selection: QuestionSelection,
    },
    /// Full replacement of the session todo list (last write wins on replay).
    TodosUpdated {
        todos: Vec<crate::todo::AgentTodo>,
    },
    /// Warning that context is approaching limit.
    ContextWarning {
        message: String,
    },
    /// Context compaction/summarization event.
    ContextCompaction {
        phase: String,
        message: String,
        /// Estimated tokens before compaction (optional for older logs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<usize>,
        /// Estimated tokens after compaction (optional for older logs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<usize>,
        /// Groups retained in the provider request view.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retained_groups: Option<usize>,
        /// Groups dropped or truncated from the provider request view.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dropped_groups: Option<usize>,
    },
    /// Busy state transition (for animated indicator rendering).
    BusyStateChanged {
        state: BusyState,
    },
}

/// One selectable row shown for an interactive question.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

/// Full question payload broadcast on the event bus and shown in the CLI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InteractiveQuestionPayload {
    pub question_id: String,
    pub call_id: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    #[serde(default = "default_allow_custom")]
    pub allow_custom: bool,
    /// Model-provided default; user can accept via suggested / `/auto-answer`.
    pub suggested_answer: String,
}

fn default_allow_custom() -> bool {
    true
}

/// Marker appended to the option the model recommends.
pub const RECOMMENDED_MARKER: &str = "(recommend)";

impl InteractiveQuestionPayload {
    /// Index of the option the model recommends: its `suggested_answer`, matched
    /// case-insensitively against an option id or label. `None` when the suggestion
    /// is free text that is not one of the options.
    pub fn recommended_option_index(&self) -> Option<usize> {
        let suggested = self.suggested_answer.trim();
        if suggested.is_empty() {
            return None;
        }
        self.options.iter().position(|option| {
            option.id.eq_ignore_ascii_case(suggested)
                || option.label.eq_ignore_ascii_case(suggested)
        })
    }

    /// Display label for option `index`, with the recommendation marker when it applies.
    pub fn option_label(&self, index: usize) -> String {
        let Some(option) = self.options.get(index) else {
            return String::new();
        };
        if self.recommended_option_index() == Some(index) {
            format!("{} {RECOMMENDED_MARKER}", option.label)
        } else {
            option.label.clone()
        }
    }
}

/// How the user answered an interactive question.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuestionSelection {
    Option { option_id: String },
    Custom { text: String },
    Suggested,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EndReason {
    UserExit,
    Completed,
    Error,
    Cancelled,
}

/// Commands sent over IPC to the agent runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AgentCommand {
    SendMessage {
        content: String,
    },
    ApproveToolCall {
        call_id: String,
    },
    DenyToolCall {
        call_id: String,
    },
    /// Submit an answer for the pending `ask_question` with matching `question_id`.
    AnswerQuestion {
        question_id: String,
        selection: QuestionSelection,
    },
    Cancel,
    Shutdown,
}

/// Responses to query-style IPC messages, sent back as `AgentEvent::Response`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AgentResponse {
    SessionState {
        session: Box<crate::session::SessionState>,
    },
    SessionList {
        sessions: Vec<crate::session::SessionMeta>,
    },
    Error {
        message: String,
    },
    Ok,
}

#[cfg(test)]
mod interactive_question_serde_tests {
    use super::*;

    #[test]
    fn question_requested_roundtrip() {
        let q = InteractiveQuestionPayload {
            question_id: "q-1".into(),
            call_id: "call_1".into(),
            prompt: "Pick one".into(),
            options: vec![
                QuestionOption {
                    id: "a".into(),
                    label: "Alpha".into(),
                },
                QuestionOption {
                    id: "b".into(),
                    label: "Beta".into(),
                },
            ],
            allow_custom: true,
            suggested_answer: "Alpha".into(),
        };
        let ev = AgentEvent::QuestionRequested {
            question: q.clone(),
        };
        let json = serde_json::to_string(&ev).expect("serialize");
        let back: AgentEvent = serde_json::from_str(&json).expect("deserialize");
        match back {
            AgentEvent::QuestionRequested { question } => assert_eq!(question, q),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn answer_question_command_roundtrip() {
        let cmd = AgentCommand::AnswerQuestion {
            question_id: "q-1".into(),
            selection: QuestionSelection::Suggested,
        };
        let json = serde_json::to_string(&cmd).expect("serialize");
        let back: AgentCommand = serde_json::from_str(&json).expect("deserialize");
        match back {
            AgentCommand::AnswerQuestion {
                question_id,
                selection,
            } => {
                assert_eq!(question_id, "q-1");
                assert!(matches!(selection, QuestionSelection::Suggested));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn todos_updated_roundtrip() {
        let ev = AgentEvent::TodosUpdated {
            todos: vec![crate::todo::AgentTodo {
                id: "1".into(),
                content: "Do thing".into(),
                status: crate::todo::TodoStatus::Pending,
                source: Some(crate::todo::TodoSource::Agent),
            }],
        };
        let json = serde_json::to_string(&ev).expect("serialize");
        let back: AgentEvent = serde_json::from_str(&json).expect("deserialize");
        match back {
            AgentEvent::TodosUpdated { todos } => {
                assert_eq!(todos.len(), 1);
                assert_eq!(todos[0].id, "1");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn old_context_compaction_still_deserializes() {
        let raw = r#"{"type":"ContextCompaction","phase":"completed","message":"done"}"#;
        let back: AgentEvent = serde_json::from_str(raw).expect("deserialize");
        match back {
            AgentEvent::ContextCompaction {
                phase,
                tokens_before,
                retained_groups,
                ..
            } => {
                assert_eq!(phase, "completed");
                assert!(tokens_before.is_none());
                assert!(retained_groups.is_none());
            }
            _ => panic!("wrong variant"),
        }
    }
}

#[cfg(test)]
mod recommendation_tests {
    use super::*;

    fn question(suggested: &str) -> InteractiveQuestionPayload {
        InteractiveQuestionPayload {
            question_id: "q".into(),
            call_id: "c".into(),
            prompt: "Pick".into(),
            options: vec![
                QuestionOption {
                    id: "a".into(),
                    label: "bla bla bla".into(),
                },
                QuestionOption {
                    id: "b".into(),
                    label: "bli bli bli".into(),
                },
                QuestionOption {
                    id: "c".into(),
                    label: "bku bku bku".into(),
                },
            ],
            allow_custom: true,
            suggested_answer: suggested.into(),
        }
    }

    #[test]
    fn recommended_option_matches_id_or_label_case_insensitively() {
        assert_eq!(question("b").recommended_option_index(), Some(1));
        assert_eq!(
            question("  BKU BKU BKU ").recommended_option_index(),
            Some(2)
        );
        assert_eq!(question("A").recommended_option_index(), Some(0));
    }

    #[test]
    fn free_text_suggestion_recommends_no_option() {
        assert_eq!(question("something else").recommended_option_index(), None);
        assert_eq!(question("   ").recommended_option_index(), None);
    }

    #[test]
    fn only_the_recommended_option_gets_the_marker() {
        let q = question("a");
        assert_eq!(q.option_label(0), "bla bla bla (recommend)");
        assert_eq!(q.option_label(1), "bli bli bli");
        assert_eq!(q.option_label(2), "bku bku bku");
        assert_eq!(q.option_label(9), "");
    }
}
