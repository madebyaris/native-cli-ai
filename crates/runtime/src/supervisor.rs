use crate::context_manager::{ContextManager, ContextManagerConfig, ContextStats};
use crate::ipc::{IpcHandle, IpcServer};
use crate::last_session::LastSessionStore;
use crate::memory_store::{MemoryNote, MemoryState, MemoryStore};
use crate::model_limits::ModelLimits;
use crate::model_limits_api;
use crate::pty::PtyManager;
use crate::session_store::SessionStore;
use chrono::Utc;
use nca_common::config::{
    NcaConfig, PermissionMode, resolve_last_session_path, resolve_memory_path, resolve_sessions_dir,
};
use nca_common::event::{AgentCommand, AgentEvent, EndReason, EventEnvelope, QuestionSelection};
use nca_common::session::{
    OrchestrationContext, SessionMeta, SessionSnapshot, SessionState, SessionStatus,
};
use nca_common::todo::AgentTodo;
use nca_core::agent::AgentLoop;
use nca_core::approval::{ApprovalHandler, ApprovalPolicy, ApprovalVerdict};
use nca_core::harness::{HarnessMemoryNote, HarnessSnapshot, build_system_prompt};
use nca_core::hooks::{HookEventKind, HookRunner};
use nca_core::provider::ProviderError;
use nca_core::provider::factory::build_provider;
use nca_core::skills::SkillCatalog;
use nca_core::tools::AskQuestionTool;
use nca_core::tools::InvokeSkillTool;
use nca_core::tools::RecentSkillHints;
use nca_core::tools::ToolRegistry;
use nca_core::tools::UpdateTodosTool;
use nca_core::tools::mcp::load_mcp_tools;
use nca_core::tools::spawn_subagent::{SpawnRequest, SpawnSubagentTool};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch};

pub type ApprovalPendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalVerdict>>>>;
pub type QuestionPendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<QuestionSelection>>>>;
type EventFanoutCallback = Box<dyn Fn(&EventEnvelope) + Send>;

/// How long a turn with a large prompt waits for the background
/// context-window lookup before proceeding with the built-in window.
const LARGE_PROMPT_LIMITS_WAIT: Duration = Duration::from_secs(2);

/// The parent state a sub-agent starts from.
#[derive(Debug, Clone, Default)]
pub struct ParentContext {
    pub session_id: String,
    pub summary: String,
}

/// Reusable runtime supervisor that owns session lifecycle, IPC, event fanout,
/// and command handling.
pub struct Supervisor {
    pub session_id: String,
    /// What a sub-agent spawned now would inherit; follows turns and `/new`.
    parent_tx: watch::Sender<ParentContext>,
    pub workspace_root: PathBuf,
    /// Root for project memory and the session store (see `SupervisorConfig::state_root`).
    pub state_root: PathBuf,
    pub model: String,
    pub created_at: chrono::DateTime<Utc>,
    status: SessionStatus,
    pid: Option<u32>,
    socket_path: Option<PathBuf>,
    agent: AgentLoop,
    session_store: SessionStore,
    ipc_handle: Option<IpcHandle>,
    event_rx: Option<mpsc::Receiver<AgentEvent>>,
    approval_pending: Option<ApprovalPendingMap>,
    question_pending: Option<QuestionPendingMap>,
    spawn_rx: Option<mpsc::Receiver<SpawnRequest>>,
    worktree_path: Option<PathBuf>,
    branch: Option<String>,
    base_branch: Option<String>,
    parent_session_id: Option<String>,
    child_session_ids: Vec<String>,
    inherited_summary: Option<String>,
    spawn_reason: Option<String>,
    session_summary: Option<String>,
    title: Option<String>,
    orchestration: Option<OrchestrationContext>,
    /// Authoritative session todo list (shared with `update_todos` tool).
    todos: Arc<Mutex<Vec<AgentTodo>>>,
    config: NcaConfig,
    hooks: Option<HookRunner>,
    context_manager: ContextManager,
    /// Live context-window lookup started at creation; applied when the
    /// next turn starts, so session creation never waits on the network.
    limits_join: Option<tokio::task::JoinHandle<ModelLimits>>,
    last_summary_at_tokens: usize,
}

/// Configuration for creating a new supervised session.
pub struct SupervisorConfig {
    pub config: NcaConfig,
    pub workspace_root: PathBuf,
    /// Root that owns shared state: project memory and the session store. Defaults to
    /// `workspace_root`. A sub-agent running in its own worktree sets this to the parent's
    /// workspace, so it sees the same project memory and is listed with the same sessions.
    pub state_root: Option<PathBuf>,
    pub safe_mode: bool,
    pub interactive_approvals: bool,
    pub session_id: Option<String>,
    pub approval_handler: Option<Arc<dyn ApprovalHandler>>,
    pub orchestration_context: Option<OrchestrationContext>,
    /// Open the per-session Unix socket. Disable for in-process front ends
    /// (ACP) that already own the transport; it saves a socket file and a
    /// listener task per session.
    pub enable_ipc: bool,
}

/// A handle returned to callers for interacting with a running supervisor.
/// The supervisor itself runs in a background task; this handle provides
/// the control surface.
pub struct SupervisorHandle {
    pub session_id: String,
    pub workspace_root: PathBuf,
    pub model: String,
    pub socket_path: Option<PathBuf>,
    pub event_log_path: PathBuf,
    event_rx: Option<mpsc::Receiver<AgentEvent>>,
    ipc_handle: Option<IpcHandle>,
    approval_pending: Option<ApprovalPendingMap>,
    question_pending: Option<QuestionPendingMap>,
    spawn_rx: Option<mpsc::Receiver<SpawnRequest>>,
}

impl SupervisorHandle {
    pub fn take_event_rx(&mut self) -> Option<mpsc::Receiver<AgentEvent>> {
        self.event_rx.take()
    }

    pub fn take_ipc_handle(&mut self) -> Option<IpcHandle> {
        self.ipc_handle.take()
    }

    pub fn take_approval_pending(&mut self) -> Option<ApprovalPendingMap> {
        self.approval_pending.take()
    }

    pub fn take_question_pending(&mut self) -> Option<QuestionPendingMap> {
        self.question_pending.take()
    }

    pub fn take_spawn_rx(&mut self) -> Option<mpsc::Receiver<SpawnRequest>> {
        self.spawn_rx.take()
    }
}

impl Supervisor {
    /// Create a new supervised session. This sets up the agent loop, IPC server,
    /// event channels, and persists initial session metadata.
    pub async fn create(cfg: SupervisorConfig) -> Result<Self, ProviderError> {
        Self::create_inner(cfg, true, true).await
    }

    /// Shared constructor. `persist_initial` is false when resuming: the loaded
    /// state must not be overwritten by the empty startup state.
    /// `prepare_prompt` is false on resume so context limits and the system
    /// prompt are built once after the saved messages are restored.
    async fn create_inner(
        cfg: SupervisorConfig,
        persist_initial: bool,
        prepare_prompt: bool,
    ) -> Result<Self, ProviderError> {
        let workspace_root = cfg
            .workspace_root
            .canonicalize()
            .map_err(|e| ProviderError::Configuration(format!("invalid workspace root: {e}")))?;

        let mut config = cfg.config;
        if cfg.safe_mode {
            config.permissions.deny.push("execute_bash".into());
        }

        let provider = build_provider(&config)?;
        let mut tools = if cfg.safe_mode {
            ToolRegistry::with_default_readonly_tools(workspace_root.clone(), config.web.clone())
        } else {
            ToolRegistry::with_default_full_tools(
                workspace_root.clone(),
                config.web.clone(),
                config.recording.clone(),
            )
        };
        if !config.mcp.servers.is_empty() && (!cfg.safe_mode || config.mcp.expose_in_safe_mode) {
            // Discovery may block on a child process or HTTP, so it runs off the async runtime.
            let mcp_servers = config.mcp.servers.clone();
            let mcp_root = workspace_root.clone();
            match tokio::task::spawn_blocking(move || load_mcp_tools(&mcp_root, &mcp_servers)).await
            {
                Ok(Ok(mcp_tools)) => {
                    for tool in mcp_tools {
                        tools.register(tool);
                    }
                }
                Ok(Err(error)) => tracing::warn!("failed to load MCP tools: {}", error),
                Err(error) => tracing::warn!("failed to load MCP tools: {}", error),
            }
        }

        let pty = Arc::new(PtyManager::new(&workspace_root));
        tools.register(Box::new(crate::bash_tool::RuntimeBashTool::new(pty)));

        let (spawn_tx, spawn_rx) = mpsc::channel::<SpawnRequest>(16);
        let recent_skills = RecentSkillHints::default();
        if !cfg.safe_mode {
            tools.register(Box::new(SpawnSubagentTool::new(
                spawn_tx,
                recent_skills.clone(),
            )));
        }

        let approval_pending: Option<ApprovalPendingMap>;
        let approval = if cfg.interactive_approvals {
            match cfg.approval_handler {
                Some(handler) => {
                    approval_pending = None;
                    ApprovalPolicy::new(config.permissions.clone()).with_handler(handler)
                }
                None => {
                    let ipc_handler = IpcApprovalHandler::new();
                    approval_pending = Some(ipc_handler.pending());
                    ApprovalPolicy::new(config.permissions.clone())
                        .with_handler(ipc_handler as Arc<dyn ApprovalHandler>)
                }
            }
        } else {
            approval_pending = None;
            ApprovalPolicy::new(config.permissions.clone())
                .fail_on_ask()
                .with_handler(Arc::new(AutoDenyHandler) as Arc<dyn ApprovalHandler>)
        };

        let (event_tx, event_rx) = mpsc::channel(256);
        let question_pending = Arc::new(Mutex::new(HashMap::new()));
        let todos: Arc<Mutex<Vec<AgentTodo>>> = Arc::new(Mutex::new(Vec::new()));
        tools.register(Box::new(AskQuestionTool::new(
            event_tx.clone(),
            question_pending.clone(),
        )));
        tools.register(Box::new(UpdateTodosTool::new(
            event_tx.clone(),
            todos.clone(),
        )));
        tools.register(Box::new(InvokeSkillTool::new(
            workspace_root.clone(),
            config.harness.skill_directories.clone(),
            recent_skills,
        )));
        let session_id = cfg.session_id.unwrap_or_else(generate_session_id);
        let state_root = match cfg.state_root {
            Some(root) => root.canonicalize().unwrap_or(root),
            None => workspace_root.clone(),
        };
        let session_store = SessionStore::new(resolve_sessions_dir(&config, &state_root));

        let (ipc_handle, socket_path) = if cfg.enable_ipc {
            let ipc_server = IpcServer::new(&session_id);
            let socket_path = ipc_server.socket_path();
            let handle = ipc_server
                .start()
                .await
                .map_err(|e| ProviderError::Other(e.to_string()))?;
            (Some(handle), Some(socket_path))
        } else {
            (None, None)
        };

        let _ = event_tx.try_send(AgentEvent::SessionStarted {
            session_id: session_id.clone(),
            workspace: workspace_root.clone(),
            model: config.model.default_model.clone(),
        });

        let created_at = Utc::now();
        let hook_runner = {
            let runner = HookRunner::new(config.hooks.clone());
            runner.has_any().then_some(runner)
        };
        let mut agent = AgentLoop::new(
            provider,
            tools,
            approval,
            config.model.default_model.clone(),
            event_tx.clone(),
            config.session.max_turns_per_run,
            config.session.max_tool_calls_per_turn,
            config.session.checkpoint_interval,
            hook_runner.clone(),
        );
        agent.set_smart_compaction_mode(config.memory.context.smart_compaction_mode);
        agent.set_reserved_output_tokens(config.model.max_tokens as usize);
        agent.set_price_overrides(config.pricing.clone());
        agent.set_provider_kind(config.provider.default);

        let (context_manager, limits_join) = if prepare_prompt {
            Self::make_context_manager_initial(&config, &config.model.default_model)
        } else {
            // Resume rebuilds the manager after the saved model and messages are restored.
            (
                ContextManager::new(
                    ContextManagerConfig::default(),
                    config.model.default_model.clone(),
                ),
                None,
            )
        };
        // Hard-cap the provider request view at the resolved model window.
        agent.set_request_token_budget(Some(context_manager.config().context_window_target));

        let mut sup = Self {
            parent_tx: watch::Sender::new(ParentContext {
                session_id: session_id.clone(),
                summary: String::new(),
            }),
            session_id,
            workspace_root,
            state_root,
            model: config.model.default_model.clone(),
            created_at,
            status: SessionStatus::Running,
            pid: Some(std::process::id()),
            socket_path,
            agent,
            session_store,
            ipc_handle,
            event_rx: Some(event_rx),
            approval_pending,
            question_pending: Some(question_pending),
            spawn_rx: Some(spawn_rx),
            worktree_path: None,
            branch: None,
            base_branch: None,
            parent_session_id: None,
            child_session_ids: Vec::new(),
            inherited_summary: None,
            spawn_reason: None,
            session_summary: None,
            title: None,
            orchestration: cfg.orchestration_context,
            todos,
            config,
            hooks: hook_runner,
            context_manager,
            limits_join,
            last_summary_at_tokens: 0,
        };
        if prepare_prompt {
            sup.refresh_system_prompt();
        }
        if persist_initial {
            sup.save().await.map_err(ProviderError::Other)?;
        }
        sup.update_last_session()
            .await
            .map_err(ProviderError::Other)?;
        sup.run_session_hook(HookEventKind::SessionStart, json!(sup.snapshot()))
            .await;
        Ok(sup)
    }

    /// Resume an existing session by loading its state and creating a fresh
    /// IPC server + agent loop.
    pub async fn resume(
        config: NcaConfig,
        workspace_root: &Path,
        safe_mode: bool,
        interactive_approvals: bool,
        session_id: &str,
        approval_handler: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<Self, ProviderError> {
        Self::resume_with_ipc(
            config,
            workspace_root,
            safe_mode,
            interactive_approvals,
            session_id,
            approval_handler,
            true,
        )
        .await
    }

    /// [`resume`](Self::resume) with an explicit IPC switch for in-process front ends.
    #[allow(clippy::too_many_arguments)]
    pub async fn resume_with_ipc(
        config: NcaConfig,
        workspace_root: &Path,
        safe_mode: bool,
        interactive_approvals: bool,
        session_id: &str,
        approval_handler: Option<Arc<dyn ApprovalHandler>>,
        enable_ipc: bool,
    ) -> Result<Self, ProviderError> {
        let store = SessionStore::new(resolve_sessions_dir(&config, workspace_root));
        // Load first: creating the supervisor with the same id would otherwise
        // persist an empty session over the history we are about to resume.
        let loaded = store
            .load(session_id)
            .await
            .map_err(|e| ProviderError::Other(e.to_string()))?;

        // Build the provider for the model the session was last using.
        let mut config = config;
        config.apply_model_override(&loaded.meta.model);

        let mut sup = Self::create_inner(
            SupervisorConfig {
                config: config.clone(),
                workspace_root: workspace_root.to_path_buf(),
                state_root: None,
                safe_mode,
                interactive_approvals,
                session_id: Some(session_id.into()),
                approval_handler,
                orchestration_context: None,
                enable_ipc,
            },
            false,
            false,
        )
        .await?;

        sup.session_id = loaded.meta.id.clone();
        sup.workspace_root = loaded.meta.workspace.clone();
        sup.model = loaded.meta.model.clone();
        sup.agent.model = loaded.meta.model.clone();
        sup.created_at = loaded.meta.created_at;
        sup.status = loaded.meta.status;
        sup.pid = Some(std::process::id());
        sup.agent.messages = loaded.messages;
        sup.session_store = store;
        sup.worktree_path = loaded.meta.worktree_path;
        sup.branch = loaded.meta.branch;
        sup.base_branch = loaded.meta.base_branch;
        sup.parent_session_id = loaded.meta.parent_session_id;
        sup.child_session_ids = loaded.meta.child_session_ids;
        sup.inherited_summary = loaded.meta.inherited_summary;
        sup.spawn_reason = loaded.meta.spawn_reason;
        sup.session_summary = loaded.meta.session_summary;
        sup.title = loaded.meta.title;
        sup.orchestration = loaded.meta.orchestration;
        if let Ok(mut guard) = sup.todos.lock() {
            *guard = loaded.todos;
        }
        let (context_manager, limits_join) =
            Self::make_context_manager_initial(&sup.config, &sup.model);
        sup.context_manager = context_manager;
        sup.limits_join = limits_join;
        let window = sup.context_manager.config().context_window_target;
        sup.agent.set_request_token_budget(Some(window));
        sup.refresh_system_prompt();
        sup.publish_parent_context(None);
        Ok(sup)
    }

    /// Extract a handle for the caller. The handle provides event_rx, ipc_handle,
    /// approval_pending, and spawn_rx for wiring into stream/command tasks.
    pub fn take_handle(&mut self) -> SupervisorHandle {
        SupervisorHandle {
            session_id: self.session_id.clone(),
            workspace_root: self.workspace_root.clone(),
            model: self.model.clone(),
            socket_path: self.socket_path.clone(),
            event_log_path: self.event_log_path(),
            event_rx: self.event_rx.take(),
            ipc_handle: self.ipc_handle.take(),
            approval_pending: self.approval_pending.take(),
            question_pending: self.question_pending.take(),
            spawn_rx: self.spawn_rx.take(),
        }
    }

    pub fn event_log_path(&self) -> PathBuf {
        self.session_store
            .sessions_dir()
            .join(format!("{}.events.jsonl", self.session_id))
    }

    pub async fn run_turn(&mut self, prompt: &str) -> Result<String, ProviderError> {
        self.run_turn_with_images(prompt, &[]).await
    }

    /// Like [`run_turn`], but attaches on-disk images (paths relative to workspace) for vision models.
    pub async fn run_turn_with_images(
        &mut self,
        prompt: &str,
        attachments: &[nca_common::message::ImageAttachment],
    ) -> Result<String, ProviderError> {
        if !attachments.is_empty()
            && !nca_common::model_caps::model_accepts_native_images(
                self.config.provider.default,
                self.model.as_str(),
            )
        {
            return Err(ProviderError::Configuration(format!(
                "native images are not supported for provider {} with model `{}` (pick a vision-capable model or remove image attachments)",
                self.config.provider.default.display_name(),
                self.model
            )));
        }

        self.publish_parent_context(Some(prompt));

        // Refresh dynamic harness (env / todos / memory) before every turn.
        self.refresh_system_prompt();

        // Pick up the provider's real context window if the background
        // lookup has landed; a large prompt may wait briefly for it.
        self.apply_pending_model_limits(prompt).await;

        // Check context before running turn
        self.maybe_compact_context().await;

        let output = self
            .agent
            .run_turn(prompt, self.workspace_root.as_path(), attachments)
            .await?;

        // Check context after turn
        self.check_and_summarize_context().await;

        self.refresh_session_summary();
        self.save().await.map_err(ProviderError::Other)?;
        self.update_last_session()
            .await
            .map_err(ProviderError::Other)?;
        Ok(output)
    }

    /// Get current context statistics with model info.
    pub fn context_stats(&self) -> ContextStats {
        self.context_manager.stats(&self.agent.messages)
    }

    /// Force the same summarization the automatic threshold would trigger.
    /// Used by the ACP `/compact` command and by hosts that expose a manual
    /// compaction button.
    pub async fn compact_context(&mut self) -> Result<(), String> {
        self.perform_auto_summarize().await
    }

    /// Context manager for a new or resumed session, without waiting on the
    /// network: the disk-cached or built-in window is used at once. When the
    /// provider has not answered yet, the lookup runs in the background and
    /// is applied at the next turn (`apply_pending_model_limits`).
    fn make_context_manager_initial(
        config: &NcaConfig,
        model: &str,
    ) -> (ContextManager, Option<tokio::task::JoinHandle<ModelLimits>>) {
        let (model_limits, needs_lookup) = model_limits_api::initial_model_limits(config, model);
        let context_window = if config.memory.context.auto_detect_context_window {
            tracing::info!(
                "Context window target for {}: {} tokens",
                model,
                model_limits.context_window
            );
            model_limits.context_window
        } else {
            config.memory.context.context_window_target
        };

        let limits_join = needs_lookup.then(|| {
            let config = config.clone();
            let model = model.to_string();
            tokio::spawn(
                async move { model_limits_api::resolve_model_limits(&config, &model).await },
            )
        });
        let context_config = ContextManagerConfig {
            context_window_target: context_window,
            max_retained_messages: config.memory.context.max_retained_messages,
            auto_summarize_threshold: config.memory.context.auto_summarize_threshold,
            enable_auto_summarize: config.memory.context.enable_auto_summarize,
            max_message_chars_for_summary: 10000,
        };
        (
            ContextManager::new(context_config, model.to_string()),
            limits_join,
        )
    }

    /// Apply the background context-window lookup when it has landed. A
    /// prompt that is large next to the current (built-in) window waits
    /// briefly for the lookup, so the prompt is not fitted against a wrong
    /// window; ordinary prompts never wait.
    async fn apply_pending_model_limits(&mut self, prompt: &str) {
        let Some(mut join) = self.limits_join.take() else {
            return;
        };
        if join.is_finished() {
            match join.await {
                Ok(limits) => self.apply_model_limits(limits),
                Err(error) => {
                    tracing::warn!(error = %error, "context-window lookup task failed");
                }
            }
            return;
        }
        if !prompt_is_large_for_window(prompt, self.context_manager.config().context_window_target)
        {
            self.limits_join = Some(join);
            return;
        }
        match tokio::time::timeout(LARGE_PROMPT_LIMITS_WAIT, &mut join).await {
            Ok(Ok(limits)) => self.apply_model_limits(limits),
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "context-window lookup task failed");
            }
            Err(_) => {
                tracing::debug!(
                    "context-window lookup still in flight; keeping the current window for this turn"
                );
                self.limits_join = Some(join);
            }
        }
    }

    /// Point the context manager and the agent token budget at a resolved window.
    fn apply_model_limits(&mut self, limits: ModelLimits) {
        if !self.config.memory.context.auto_detect_context_window || limits.context_window == 0 {
            return;
        }
        let mut config = self.context_manager.config().clone();
        config.context_window_target = limits.context_window;
        self.context_manager = ContextManager::new(config, self.model.clone());
        self.agent
            .set_request_token_budget(Some(limits.context_window));
        tracing::info!(
            model = %self.model,
            context_window = limits.context_window,
            "context window updated from the provider lookup"
        );
    }

    /// Check if context needs attention or summarization.
    async fn maybe_compact_context(&mut self) {
        if !self.context_manager.config().enable_auto_summarize {
            return;
        }

        let stats = self.context_manager.stats(&self.agent.messages);
        if stats.needs_attention
            && let Some(tx) = self.agent.event_sender()
        {
            let _ = tx
                .send(AgentEvent::ContextWarning {
                    message: format!(
                        "Context window at {}% ({} tokens). Consider summarizing.",
                        stats.usage_percent, stats.estimated_tokens
                    ),
                })
                .await;
        }
    }

    /// Check if context should be summarized and trigger if needed.
    async fn check_and_summarize_context(&mut self) {
        if !self.context_manager.config().enable_auto_summarize {
            return;
        }

        let stats = self.context_manager.stats(&self.agent.messages);

        // Don't summarize if we just summarized
        if self.last_summary_at_tokens > 0 && stats.estimated_tokens < self.last_summary_at_tokens {
            // Context was reduced, reset the flag
            self.last_summary_at_tokens = 0;
        }

        if stats.should_summarize && self.last_summary_at_tokens == 0 {
            // Emit event that summarization is starting
            if let Some(tx) = self.agent.event_sender() {
                let _ = tx
                    .send(AgentEvent::ContextCompaction {
                        phase: "starting".to_string(),
                        message: format!(
                            "Auto-summarizing context ({}% full, {} tokens)",
                            stats.usage_percent, stats.estimated_tokens
                        ),
                        tokens_before: Some(stats.estimated_tokens),
                        tokens_after: None,
                        retained_groups: None,
                        dropped_groups: None,
                    })
                    .await;
            }

            // Trigger summarization
            if let Err(e) = self.perform_auto_summarize().await {
                tracing::error!("Auto-summarize failed: {}", e);
                // Reset so we can try again
                self.last_summary_at_tokens = 0;
            }
        }
    }

    /// Perform the actual auto-summarization.
    async fn perform_auto_summarize(&mut self) -> Result<(), String> {
        let messages_to_summarize = self
            .context_manager
            .get_messages_to_summarize(&self.agent.messages);

        if messages_to_summarize.is_empty() {
            // Nothing to summarize, use sliding window instead
            let compacted = self
                .context_manager
                .get_sliding_window(&self.agent.messages, None);
            self.agent.messages = compacted;
            return Ok(());
        }

        // Build the summarisation request: instruction plus the conversation itself.
        let summary_request = self.context_manager.summary_request(&messages_to_summarize);

        // Try to use the AI to summarize. If the provider supports a quick call,
        // we can use it. Otherwise, fall back to extractive summarization.
        match self.summarize_with_ai(&summary_request).await {
            Ok(summary) => {
                // Apply the summary
                self.agent.messages = self
                    .context_manager
                    .apply_summary(&self.agent.messages, &summary);
                self.last_summary_at_tokens = self
                    .context_manager
                    .stats(&self.agent.messages)
                    .estimated_tokens;

                if let Some(tx) = self.agent.event_sender() {
                    let _ = tx
                        .send(AgentEvent::ContextCompaction {
                            phase: "completed".to_string(),
                            message: format!(
                                "Context summarized. Reduced from {} to ~{} tokens.",
                                messages_to_summarize.len() * 100, // rough estimate
                                self.last_summary_at_tokens
                            ),
                            tokens_before: None,
                            tokens_after: Some(self.last_summary_at_tokens),
                            retained_groups: None,
                            dropped_groups: None,
                        })
                        .await;
                }
            }
            Err(e) => {
                // Fallback: just use sliding window
                tracing::warn!("AI summarization failed, using sliding window: {}", e);
                let compacted = self
                    .context_manager
                    .get_sliding_window(&self.agent.messages, None);
                self.agent.messages = compacted;
                self.last_summary_at_tokens = self
                    .context_manager
                    .stats(&self.agent.messages)
                    .estimated_tokens;
            }
        }

        Ok(())
    }

    /// Use AI to generate a summary from a role-typed request.
    async fn summarize_with_ai(
        &self,
        messages: &[nca_common::message::Message],
    ) -> Result<String, String> {
        let mut stream = self
            .agent
            .provider
            .chat(messages, &[], &self.model, self.workspace_root.as_path())
            .await
            .map_err(|e| e.to_string())?;

        // Collect the response
        let mut summary = String::new();
        while let Some(chunk) = stream.recv().await {
            match chunk {
                nca_core::provider::StreamChunk::TextDelta(delta) => {
                    summary.push_str(&delta);
                }
                nca_core::provider::StreamChunk::Done => break,
                _ => {}
            }
        }

        let summary = summary.trim().to_string();
        if summary.is_empty() {
            // Never replace real history with nothing. The caller falls back to
            // the sliding window, which keeps the most recent messages.
            return Err("provider returned an empty summary".to_string());
        }
        Ok(summary)
    }

    pub async fn finish(&mut self, reason: EndReason) {
        self.status = match reason {
            EndReason::Completed | EndReason::UserExit => SessionStatus::Completed,
            EndReason::Error => SessionStatus::Error,
            EndReason::Cancelled => SessionStatus::Cancelled,
        };
        if let Some(tx) = self.agent.event_sender() {
            let _ = tx
                .send(AgentEvent::SessionEnded {
                    reason: reason.clone(),
                })
                .await;
        }
        self.refresh_session_summary();
        if self.config.memory.auto_compact_on_finish
            && let Some(digest) = self.memory_digest()
        {
            let _ = self
                .append_memory_note("session-summary", Some(digest))
                .await;
        }
        self.run_session_hook(
            HookEventKind::SessionEnd,
            json!({
                "reason": format!("{reason:?}"),
                "session": self.snapshot(),
            }),
        )
        .await;
        let _ = self.save().await;
        // Always update last session on finish so stale pointers are avoided.
        let _ = self.update_last_session().await;
    }

    pub async fn save(&self) -> Result<(), String> {
        let mut session = self.current_session_state(Utc::now(), self.agent.messages.clone());
        // Children record themselves on this session's file while it runs. Saving our
        // in-memory list would drop them, so keep whatever is already on disk too.
        if let Ok(existing) = self.session_store.child_session_ids(&self.session_id).await {
            for child in existing {
                if !session.meta.child_session_ids.contains(&child) {
                    session.meta.child_session_ids.push(child);
                }
            }
        }
        self.session_store
            .save(&session)
            .await
            .map_err(|e| e.to_string())
    }

    /// Mark this session as the last active session for the workspace.
    /// Called on create, resume, run_turn, and finish to keep the pointer fresh.
    pub async fn update_last_session(&self) -> Result<(), String> {
        let store = LastSessionStore::new(resolve_last_session_path(
            &self.config,
            &self.workspace_root,
        ));
        store
            .save(&self.session_id)
            .await
            .map_err(|e| e.to_string())
    }

    fn current_session_state(
        &self,
        updated_at: chrono::DateTime<Utc>,
        messages: Vec<nca_common::message::Message>,
    ) -> SessionState {
        SessionState {
            meta: SessionMeta {
                id: self.session_id.clone(),
                created_at: self.created_at,
                updated_at,
                workspace: self.workspace_root.clone(),
                model: self.model.clone(),
                status: self.status.clone(),
                pid: self.pid,
                socket_path: self.socket_path.clone(),
                worktree_path: self.worktree_path.clone(),
                branch: self.branch.clone(),
                base_branch: self.base_branch.clone(),
                parent_session_id: self.parent_session_id.clone(),
                child_session_ids: self.child_session_ids.clone(),
                inherited_summary: self.inherited_summary.clone(),
                spawn_reason: self.spawn_reason.clone(),
                session_summary: self.session_summary.clone(),
                title: self.title.clone(),
                orchestration: self.orchestration.clone(),
            },
            messages,
            total_input_tokens: self.agent.cost_tracker.input_tokens,
            total_output_tokens: self.agent.cost_tracker.output_tokens,
            estimated_cost_usd: self.agent.cost_tracker.estimated_cost_usd(),
            todos: self.todos.lock().map(|g| g.clone()).unwrap_or_default(),
        }
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        // A snapshot carries no messages, so do not copy the conversation for it.
        self.current_session_state(Utc::now(), Vec::new())
            .snapshot()
    }

    /// Current session todos (clone for UI seeding).
    pub fn todos(&self) -> Vec<AgentTodo> {
        self.todos.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Digest saved by `/compact` and `/new`; `None` when there is nothing to remember.
    pub fn memory_digest(&self) -> Option<String> {
        build_memory_digest(&self.agent.messages)
    }

    /// Name for the session, set by `/rename`. Blank names clear the title.
    pub fn set_title(&mut self, title: &str) {
        let trimmed = title.trim();
        self.title = (!trimmed.is_empty()).then(|| trimmed.to_string());
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn set_session_summary(&mut self, summary: Option<String>) {
        self.session_summary = summary.filter(|summary| !summary.trim().is_empty());
    }

    pub async fn append_memory_note(
        &self,
        kind: &str,
        content: Option<String>,
    ) -> Result<(), String> {
        let content = content
            .map(|content| content.trim().to_string())
            .filter(|content| !content.is_empty())
            .ok_or_else(|| "memory note content is empty".to_string())?;
        let store = MemoryStore::new(self.memory_store_path());
        let note = MemoryNote {
            id: format!("{}-{}", kind, Utc::now().timestamp_millis()),
            created_at: Utc::now(),
            kind: kind.to_string(),
            title: Some(self.session_id.clone()),
            content,
        };
        store
            .append_note(note, self.config.memory.max_notes)
            .await
            .map(|_| ())
    }

    pub fn memory_store_path(&self) -> PathBuf {
        resolve_memory_path(&self.config, &self.state_root)
    }

    /// End the current session and carry on in a new one. The old one stays resumable.
    pub async fn start_new_session(&mut self) -> Result<(), String> {
        self.finish(EndReason::Completed).await;
        // The old session no longer runs here: release its process id and socket so
        // `attach` and `cancel` cannot reach this process through them.
        let endpoint = self.socket_path.take();
        self.pid = None;
        self.save().await?;
        self.reset_for_new_session();
        self.pid = Some(std::process::id());
        self.socket_path =
            endpoint.map(|endpoint| crate::ipc::readdress_endpoint(endpoint, &self.session_id));
        self.save().await?;
        self.update_last_session().await?;
        // Event log writers switch files when they see the new id.
        if let Some(tx) = self.agent.event_sender() {
            let _ = tx
                .send(AgentEvent::SessionStarted {
                    session_id: self.session_id.clone(),
                    workspace: self.workspace_root.clone(),
                    model: self.model.clone(),
                })
                .await;
        }
        self.run_session_hook(HookEventKind::SessionStart, json!(self.snapshot()))
            .await;
        Ok(())
    }

    /// Reset for a fresh session: new ID, rebuild system prompt, clear lineage, todos and cost.
    fn reset_for_new_session(&mut self) {
        self.session_id = generate_session_id();
        self.agent.approval.clear_session_allows();
        if let Ok(mut todos) = self.todos.lock() {
            todos.clear();
        }
        self.agent.messages.clear();
        self.child_session_ids.clear();
        self.parent_session_id = None;
        self.inherited_summary = None;
        self.spawn_reason = None;
        self.session_summary = None;
        self.title = None;
        self.agent.cost_tracker = Default::default();
        self.status = SessionStatus::Running;
        self.created_at = Utc::now();
        self.last_summary_at_tokens = 0;
        self.session_store =
            SessionStore::new(resolve_sessions_dir(&self.config, &self.state_root));
        self.refresh_system_prompt();
        self.publish_parent_context(None);
    }

    fn publish_parent_context(&self, prompt: Option<&str>) {
        let mut summary = build_parent_summary(&self.agent.messages);
        if let Some(prompt) = prompt {
            summary.push_str(&build_parent_summary(&[
                nca_common::message::Message::user(prompt),
            ]));
        }
        self.parent_tx.send_replace(ParentContext {
            session_id: self.session_id.clone(),
            summary,
        });
    }

    /// Build a harness snapshot from current workspace, config, memory, and todos.
    pub fn build_harness_snapshot(&self) -> HarnessSnapshot {
        let todos = self
            .todos
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        HarnessSnapshot {
            workspace_root: self.workspace_root.clone(),
            cwd_display: self.workspace_root.display().to_string(),
            git_branch: detect_git_branch(&self.workspace_root),
            model: self.model.clone(),
            permission_mode: permission_mode_label(self.config.permissions.mode),
            agent_profile: None,
            memory_notes: self.load_memory_notes_for_harness(),
            todos,
        }
    }

    /// Rebuild the agent system prompt from the current harness snapshot.
    pub fn refresh_system_prompt(&mut self) {
        let snapshot = self.build_harness_snapshot();
        let prompt = build_system_prompt(&self.config, &snapshot, self.orchestration.as_ref());
        self.agent.set_system_prompt(prompt);
    }

    fn load_memory_notes_for_harness(&self) -> Vec<HarnessMemoryNote> {
        let path = self.memory_store_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        let Ok(state) = serde_json::from_str::<MemoryState>(&raw) else {
            return Vec::new();
        };
        state
            .notes
            .into_iter()
            .filter(|note| !is_transcript_dump(&note.kind, &note.content))
            .map(|note| HarnessMemoryNote {
                kind: note.kind,
                content: note.content,
            })
            .collect()
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn watch_parent_context(&self) -> watch::Receiver<ParentContext> {
        self.parent_tx.subscribe()
    }

    pub fn status(&self) -> &SessionStatus {
        &self.status
    }

    pub fn agent(&self) -> &AgentLoop {
        &self.agent
    }

    pub fn agent_mut(&mut self) -> &mut AgentLoop {
        &mut self.agent
    }

    /// Apply a new [`NcaConfig`] and rebuild the active LLM provider (in-session provider switch).
    pub fn apply_nca_config(&mut self, config: NcaConfig) -> Result<(), ProviderError> {
        let provider = build_provider(&config)?;
        self.config = config;
        self.model = self.config.provider.active_model().to_string();
        let mode = self.config.memory.context.smart_compaction_mode;
        let reserved_output = self.config.model.max_tokens as usize;
        let pricing = self.config.pricing.clone();
        let m = self.model.clone();
        let agent = self.agent_mut();
        agent.model = m;
        agent.set_smart_compaction_mode(mode);
        agent.set_reserved_output_tokens(reserved_output);
        agent.set_price_overrides(pricing);
        agent.replace_provider(provider);
        self.rebuild_context_manager_sync();
        let window = self.context_manager.config().context_window_target;
        self.agent_mut().set_request_token_budget(Some(window));
        // Any pending lookup was for the previous model; start a fresh
        // background lookup for this one instead of waiting on the network.
        self.limits_join = None;
        if self.config.memory.context.auto_detect_context_window {
            let (_, needs_lookup) =
                model_limits_api::initial_model_limits(&self.config, &self.model);
            if needs_lookup {
                let config = self.config.clone();
                let model = self.model.clone();
                self.limits_join = Some(tokio::spawn(async move {
                    model_limits_api::resolve_model_limits(&config, &model).await
                }));
            }
        }
        self.refresh_system_prompt();
        Ok(())
    }

    /// Rebuild context_manager from current config (sync, uses configured window target).
    fn rebuild_context_manager_sync(&mut self) {
        let ctx = &self.config.memory.context;
        let window = if ctx.context_window_target > 0 {
            ctx.context_window_target
        } else {
            // Match `make_context_manager_initial`: the model table, not a fixed 128k,
            // so a 1M-token model is not silently capped and a 32k model is
            // not silently overflowed.
            crate::model_limits::detect_context_window(&self.model)
        };
        let context_config = ContextManagerConfig {
            context_window_target: window,
            max_retained_messages: ctx.max_retained_messages,
            auto_summarize_threshold: ctx.auto_summarize_threshold,
            enable_auto_summarize: ctx.enable_auto_summarize,
            max_message_chars_for_summary: 10000,
        };
        self.context_manager = ContextManager::new(context_config, self.model.clone());
    }

    /// Switch the session permission mode (ACP mode picker, `/mode`).
    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.config.permissions.mode = mode;
        self.agent.approval.set_mode(mode);
    }

    pub fn permission_mode(&self) -> PermissionMode {
        self.agent.approval.mode()
    }

    pub fn request_cancel(&self) {
        self.agent.request_cancel();
    }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        self.agent.cancel_handle()
    }

    pub fn set_worktree_info(
        &mut self,
        worktree_path: PathBuf,
        branch: String,
        base_branch: String,
    ) {
        self.worktree_path = Some(worktree_path);
        self.branch = Some(branch);
        self.base_branch = Some(base_branch);
    }

    pub fn set_parent(
        &mut self,
        parent_id: String,
        summary: Option<String>,
        reason: Option<String>,
    ) {
        self.parent_session_id = Some(parent_id);
        self.inherited_summary = summary;
        self.spawn_reason = reason;
    }

    pub fn add_child(&mut self, child_id: String) {
        if !self.child_session_ids.contains(&child_id) {
            self.child_session_ids.push(child_id);
        }
    }

    pub fn event_tx(&self) -> Option<tokio::sync::mpsc::Sender<AgentEvent>> {
        self.agent.event_sender()
    }

    pub fn session_store(&self) -> &SessionStore {
        &self.session_store
    }

    fn refresh_session_summary(&mut self) {
        self.set_session_summary(Some(self.display_summary()));
    }

    /// Short plain-text summary for listings and memory notes: the latest assistant reply.
    pub fn display_summary(&self) -> String {
        let latest = self
            .agent
            .messages
            .iter()
            .rev()
            .find(|m| m.role == nca_common::message::Role::Assistant)
            .map(|m| m.content.event_preview())
            .unwrap_or_default();
        let flat = latest.split_whitespace().collect::<Vec<_>>().join(" ");
        if flat.chars().count() <= 300 {
            flat
        } else {
            let mut cut: String = flat.chars().take(299).collect();
            cut.push('…');
            cut
        }
    }

    async fn run_session_hook(&self, event: HookEventKind, payload: serde_json::Value) {
        if let Some(hooks) = &self.hooks {
            hooks.run_best_effort(event, None, &payload).await;
        }
    }
}

/// Whether `prompt` is large next to `window`, estimated at ~4 chars per
/// token (matching `ContextManager::estimate_tokens`). Only such prompts
/// may wait for the background context-window lookup.
fn prompt_is_large_for_window(prompt: &str, window: usize) -> bool {
    window > 0 && prompt.len() / 4 > window / 2
}

fn truncate_child_detail(s: &str, max_chars: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max_chars {
        t.to_string()
    } else {
        format!(
            "{}…",
            t.chars()
                .take(max_chars.saturating_sub(1))
                .collect::<String>()
        )
    }
}

fn tool_input_one_line(input: &serde_json::Value) -> String {
    if let Some(s) = input.as_str() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
            return tool_input_one_line(&v);
        }
        return truncate_child_detail(s, 120);
    }
    if let Some(cmd) = input.get("command").and_then(|v| v.as_str()) {
        return truncate_child_detail(cmd, 120);
    }
    if let Some(p) = input
        .get("path")
        .or_else(|| input.get("file_path"))
        .and_then(|v| v.as_str())
    {
        return truncate_child_detail(p, 120);
    }
    let s = serde_json::to_string(input).unwrap_or_default();
    truncate_child_detail(&s, 120)
}

/// Maps a child session event to a parent-visible activity line (sidebar + transcript).
fn map_child_event_for_parent_broadcast(
    child_session_id: &str,
    event: &AgentEvent,
) -> Option<AgentEvent> {
    match event {
        AgentEvent::ToolCallStarted { tool, input, .. } => Some(AgentEvent::ChildSessionActivity {
            child_session_id: child_session_id.to_string(),
            phase: tool.clone(),
            detail: tool_input_one_line(input),
        }),
        AgentEvent::Checkpoint { phase, detail, .. } => Some(AgentEvent::ChildSessionActivity {
            child_session_id: child_session_id.to_string(),
            phase: phase.clone(),
            detail: truncate_child_detail(detail, 120),
        }),
        AgentEvent::ChildSessionSpawned { task, .. } => Some(AgentEvent::ChildSessionActivity {
            child_session_id: child_session_id.to_string(),
            phase: "nested_subagent".to_string(),
            detail: truncate_child_detail(task, 120),
        }),
        AgentEvent::Error { message } => Some(AgentEvent::ChildSessionActivity {
            child_session_id: child_session_id.to_string(),
            phase: "error".to_string(),
            detail: truncate_child_detail(message, 160),
        }),
        _ => None,
    }
}

/// Spawns the event fanout task: writes events to disk as `EventEnvelope`,
/// broadcasts over IPC, and renders to the provided callback.
pub fn spawn_event_fanout(
    mut event_rx: mpsc::Receiver<AgentEvent>,
    log_path: PathBuf,
    ipc_handle: Option<IpcHandle>,
    on_event: Option<EventFanoutCallback>,
    parent_forward: Option<(String, mpsc::Sender<AgentEvent>)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (event_tx, _command_rx) = match ipc_handle {
            Some(h) => {
                let (etx, crx) = h.into_parts();
                (Some(etx), Some(crx))
            }
            None => (None, None),
        };

        let mut log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .await
            .ok();

        let mut event_id: u64 = 0;
        while let Some(event) = event_rx.recv().await {
            event_id += 1;
            if let Some((ref child_id, ref ptx)) = parent_forward
                && let Some(fwd) = map_child_event_for_parent_broadcast(child_id, &event)
            {
                let _ = ptx.send(fwd).await;
            }
            let envelope = EventEnvelope::new(event_id, event);
            // Encode once; the same line goes to IPC and the log.
            let line = serde_json::to_string(&envelope).ok();
            if let (Some(tx), Some(line)) = (event_tx.as_ref(), line.as_ref()) {
                let _ = tx.send(line.clone());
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
        }
    })
}

/// Spawns a task that consumes IPC commands and resolves approvals/cancellation.
pub fn spawn_command_consumer(
    command_rx: mpsc::UnboundedReceiver<AgentCommand>,
    approval_pending: Option<ApprovalPendingMap>,
    question_pending: Option<QuestionPendingMap>,
    cancel_tx: Option<oneshot::Sender<()>>,
) -> tokio::task::JoinHandle<()> {
    spawn_command_consumer_with_store(
        command_rx,
        approval_pending,
        question_pending,
        cancel_tx,
        None,
        None,
        None,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionControlCommand {
    Cancel,
    Shutdown,
}

/// Extended command consumer with optional event fanout, prompt forwarding, and session control.
pub fn spawn_command_consumer_with_store(
    mut command_rx: mpsc::UnboundedReceiver<AgentCommand>,
    approval_pending: Option<ApprovalPendingMap>,
    question_pending: Option<QuestionPendingMap>,
    cancel_tx: Option<oneshot::Sender<()>>,
    event_tx: Option<mpsc::Sender<AgentEvent>>,
    prompt_tx: Option<mpsc::UnboundedSender<String>>,
    control_tx: Option<mpsc::UnboundedSender<SessionControlCommand>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut cancel = cancel_tx;
        while let Some(cmd) = command_rx.recv().await {
            match cmd {
                AgentCommand::ApproveToolCall { call_id } => {
                    if let Some(ref p) = approval_pending
                        && let Ok(mut m) = p.lock()
                        && let Some(tx) = m.remove(&call_id)
                    {
                        let _ = tx.send(ApprovalVerdict::Approved);
                    }
                }
                AgentCommand::DenyToolCall { call_id } => {
                    if let Some(ref p) = approval_pending
                        && let Ok(mut m) = p.lock()
                        && let Some(tx) = m.remove(&call_id)
                    {
                        let _ = tx.send(ApprovalVerdict::Denied);
                    }
                }
                AgentCommand::Cancel => {
                    if let Some(tx) = cancel.take() {
                        let _ = tx.send(());
                    }
                    if let Some(ref tx) = control_tx {
                        let _ = tx.send(SessionControlCommand::Cancel);
                    } else if let Some(ref tx) = event_tx {
                        let _ = tx
                            .send(AgentEvent::SessionEnded {
                                reason: EndReason::Cancelled,
                            })
                            .await;
                    }
                }
                AgentCommand::Shutdown => {
                    if let Some(tx) = cancel.take() {
                        let _ = tx.send(());
                    }
                    if let Some(ref tx) = control_tx {
                        let _ = tx.send(SessionControlCommand::Shutdown);
                    } else if let Some(ref tx) = event_tx {
                        let _ = tx
                            .send(AgentEvent::SessionEnded {
                                reason: EndReason::UserExit,
                            })
                            .await;
                    }
                    break;
                }
                AgentCommand::SendMessage { content } => {
                    if let Some(ref tx) = prompt_tx {
                        let _ = tx.send(content);
                    } else if let Some(ref tx) = event_tx {
                        let _ = tx
                            .send(AgentEvent::MessageReceived {
                                role: "user".into(),
                                content,
                            })
                            .await;
                    }
                }
                AgentCommand::AnswerQuestion {
                    question_id,
                    selection,
                } => {
                    if let Some(ref qp) = question_pending
                        && let Ok(mut m) = qp.lock()
                        && let Some(tx) = m.remove(&question_id)
                    {
                        let _ = tx.send(selection);
                    }
                }
            }
        }
    })
}

/// IPC-based approval handler that waits for approve/deny commands from
/// connected clients (e.g. CLI over the session socket).
pub struct IpcApprovalHandler {
    pending: ApprovalPendingMap,
}

impl IpcApprovalHandler {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn pending(&self) -> ApprovalPendingMap {
        self.pending.clone()
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for IpcApprovalHandler {
    async fn resolve(
        &self,
        call: &nca_common::tool::ToolCall,
        _description: &str,
    ) -> ApprovalVerdict {
        let (tx, rx) = oneshot::channel();
        {
            let mut m = self.pending.lock().unwrap();
            m.insert(call.id.clone(), tx);
        }
        match tokio::time::timeout(std::time::Duration::from_secs(300), rx).await {
            Ok(Ok(verdict)) => verdict,
            _ => {
                let mut m = self.pending.lock().unwrap();
                m.remove(&call.id);
                ApprovalVerdict::Denied
            }
        }
    }
}

/// Auto-deny handler for non-interactive sessions.
struct AutoDenyHandler;

#[async_trait::async_trait]
impl ApprovalHandler for AutoDenyHandler {
    async fn resolve(
        &self,
        _call: &nca_common::tool::ToolCall,
        _description: &str,
    ) -> ApprovalVerdict {
        ApprovalVerdict::Denied
    }
}

fn generate_session_id() -> String {
    static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    // The pid keeps two processes started in the same microsecond from sharing an id, and
    // with it a socket path and session files.
    format!(
        "session-{}-{}-{counter}",
        Utc::now().timestamp_micros(),
        std::process::id()
    )
}

fn permission_mode_label(mode: PermissionMode) -> String {
    match mode {
        PermissionMode::Default => "default",
        PermissionMode::Plan => "plan",
        PermissionMode::AcceptEdits => "accept-edits",
        PermissionMode::DontAsk => "dont-ask",
        PermissionMode::BypassPermissions => "bypass-permissions",
    }
    .to_string()
}

/// The checked out branch, or `None` outside a repository or on a detached `HEAD`.
///
/// This runs on every turn, so it reads `.git` directly instead of starting `git`.
fn detect_git_branch(workspace: &Path) -> Option<String> {
    let dot_git = workspace
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())?;
    // In a linked worktree or submodule, `.git` is a file that names the real directory.
    let git_dir = if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        dot_git.parent()?.join(text.strip_prefix("gitdir:")?.trim())
    } else {
        dot_git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        // Repositories with the reftable format keep a placeholder in this file.
        .filter(|branch| *branch != ".invalid")
        .map(str::to_string)
}

/// Query the current state of a session from its store.
pub async fn query_session_state(
    session_store: &SessionStore,
    session_id: &str,
) -> Result<SessionState, String> {
    session_store
        .load(session_id)
        .await
        .map_err(|e| e.to_string())
}

/// List all session IDs in a workspace.
pub async fn list_sessions(session_store: &SessionStore) -> Result<Vec<String>, String> {
    session_store.list().await.map_err(|e| e.to_string())
}

/// Clean up stale sessions: sessions marked as Running whose PID is no longer alive
/// and whose socket no longer exists. Marks them as Error.
pub async fn cleanup_stale_sessions(session_store: &SessionStore) {
    let ids = match session_store.list().await {
        Ok(ids) => ids,
        Err(_) => return,
    };

    for id in ids {
        let mut session = match session_store.load(&id).await {
            Ok(s) => s,
            Err(_) => continue,
        };

        if session.meta.status != SessionStatus::Running {
            continue;
        }

        let pid_alive = session.meta.pid.map(is_pid_alive).unwrap_or(false);

        let socket_exists = session
            .meta
            .socket_path
            .as_ref()
            .map(|p| p.exists())
            .unwrap_or(false);

        if !pid_alive && !socket_exists {
            session.meta.status = SessionStatus::Error;
            session.meta.updated_at = Utc::now();
            let _ = session_store.save(&session).await;
        }
    }
}

/// Spawns a background task that consumes spawn requests from the sub-agent tool
/// and runs child sessions. Each child session inherits parent context.
pub fn spawn_subagent_consumer(
    mut spawn_rx: mpsc::Receiver<SpawnRequest>,
    parent: watch::Receiver<ParentContext>,
    workspace_root: PathBuf,
    config: NcaConfig,
    event_tx: Option<tokio::sync::mpsc::Sender<AgentEvent>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let parent_sessions_dir = resolve_sessions_dir(&config, &workspace_root);

        while let Some(req) = spawn_rx.recv().await {
            let ParentContext {
                session_id: parent_session_id,
                summary: parent_summary,
            } = parent.borrow().clone();
            let workspace_root = workspace_root.clone();
            let config = config.clone();
            let event_tx = event_tx.clone();
            let parent_store = SessionStore::new(parent_sessions_dir.clone());
            let resolved_skills = match SkillCatalog::resolve_requested_commands(
                &workspace_root,
                &config.harness.skill_directories,
                &req.skills,
            ) {
                Ok(skills) => skills,
                Err(error) => {
                    if let Some(ref tx) = event_tx {
                        let _ = tx
                            .send(AgentEvent::Error {
                                message: format!("Failed to spawn child session: {error}"),
                            })
                            .await;
                    }
                    let response = nca_core::tools::spawn_subagent::SpawnResponse {
                        child_session_id: String::new(),
                        status: "error".into(),
                        output: error,
                        workspace: workspace_root.display().to_string(),
                        branch: None,
                        worktree_path: None,
                        commit: None,
                    };
                    let _ = req.reply.send(response);
                    continue;
                }
            };

            let child_cfg = ChildSessionConfig {
                parent_session_id: parent_session_id.clone(),
                task: req.task.clone(),
                workspace_root: workspace_root.clone(),
                config,
                parent_summary,
                use_worktree: req.use_worktree,
                focus_files: req.focus_files,
                skills: resolved_skills,
            };

            tokio::spawn(async move {
                let hook_runner = {
                    let runner = HookRunner::new(child_cfg.config.hooks.clone());
                    runner.has_any().then_some(runner)
                };
                if let Some(hooks) = &hook_runner {
                    hooks
                        .run_best_effort(
                            HookEventKind::SubagentStart,
                            None,
                            &json!({
                                "parent_session_id": parent_session_id.clone(),
                                "task": child_cfg.task.clone(),
                                "workspace": child_cfg.workspace_root.clone(),
                            }),
                        )
                        .await;
                }
                let result = spawn_child_session(child_cfg, event_tx.clone()).await;
                match result {
                    Ok(res) => {
                        append_child_to_parent(
                            &parent_store,
                            &parent_session_id,
                            &res.child_session_id,
                        )
                        .await;

                        if let Some(ref tx) = event_tx {
                            let _ = tx
                                .send(AgentEvent::ChildSessionCompleted {
                                    parent_session_id: parent_session_id.clone(),
                                    child_session_id: res.child_session_id.clone(),
                                    status: res.status.clone(),
                                })
                                .await;
                        }
                        if let Some(hooks) = &hook_runner {
                            hooks
                                .run_best_effort(
                                    HookEventKind::SubagentStop,
                                    None,
                                    &json!({
                                        "parent_session_id": parent_session_id.clone(),
                                        "child_session_id": res.child_session_id.clone(),
                                        "status": res.status.clone(),
                                    }),
                                )
                                .await;
                        }
                        let response = nca_core::tools::spawn_subagent::SpawnResponse {
                            child_session_id: res.child_session_id,
                            status: res.status,
                            output: res.output,
                            workspace: res.workspace,
                            branch: res.branch,
                            worktree_path: res.worktree_path,
                            commit: res.commit,
                        };
                        let _ = req.reply.send(response);
                    }
                    Err(e) => {
                        if let Some(hooks) = &hook_runner {
                            hooks
                                .run_best_effort(
                                    HookEventKind::SubagentStop,
                                    None,
                                    &json!({
                                        "parent_session_id": parent_session_id.clone(),
                                        "status": "error",
                                        "error": e.clone(),
                                    }),
                                )
                                .await;
                        }
                        if let Some(ref tx) = event_tx {
                            let _ = tx
                                .send(AgentEvent::Error {
                                    message: format!("Failed to spawn child session: {e}"),
                                })
                                .await;
                        }
                        let response = nca_core::tools::spawn_subagent::SpawnResponse {
                            child_session_id: String::new(),
                            status: "error".into(),
                            output: e,
                            workspace: workspace_root.display().to_string(),
                            branch: None,
                            worktree_path: None,
                            commit: None,
                        };
                        let _ = req.reply.send(response);
                    }
                }
            });
        }
    })
}

/// Append a child session ID to the parent session's metadata on disk.
async fn append_child_to_parent(store: &SessionStore, parent_id: &str, child_id: &str) {
    if let Ok(mut parent) = store.load(parent_id).await
        && !parent
            .meta
            .child_session_ids
            .contains(&child_id.to_string())
    {
        parent.meta.child_session_ids.push(child_id.to_string());
        let _ = store.save(&parent).await;
    }
}

/// The log file a writer should move to for `event`: set once a front end has started another
/// session, so each session's events land in its own file.
pub fn rotated_event_log(current: &Path, event: &AgentEvent) -> Option<PathBuf> {
    let AgentEvent::SessionStarted { session_id, .. } = event else {
        return None;
    };
    let next = current.with_file_name(format!("{session_id}.events.jsonl"));
    (next != current).then_some(next)
}

/// Recent conversation handed to a sub-agent. The system prompt is left out (the child
/// builds its own); summaries of compacted history are kept.
fn build_parent_summary(messages: &[nca_common::message::Message]) -> String {
    use nca_common::message::Role;

    let relevant: Vec<_> = messages
        .iter()
        .filter_map(|msg| {
            let body = msg.content.event_preview();
            let role = match msg.role {
                Role::User => "User",
                Role::Assistant if !body.trim().is_empty() => "Assistant",
                Role::System if body.starts_with("## Conversation Summary") => "Summary",
                _ => return None,
            };
            Some((role, body))
        })
        .collect();

    let mut summary = String::new();
    for (role, body) in &relevant[relevant.len().saturating_sub(10)..] {
        let content = if body.chars().count() > 500 {
            format!("{}...", body.chars().take(500).collect::<String>())
        } else {
            body.clone()
        };
        summary.push_str(&format!("[{role}]: {content}\n\n"));
    }

    summary
}

/// Short note about a conversation for long-term memory: what was asked first and how it
/// last ended. `None` when the user has not said anything yet. Stays within the length the
/// harness keeps per note.
fn build_memory_digest(messages: &[nca_common::message::Message]) -> Option<String> {
    use nca_common::message::Role;

    let flat = |text: String, max: usize| {
        let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if joined.chars().count() <= max {
            joined
        } else {
            let mut cut: String = joined.chars().take(max - 1).collect();
            cut.push('…');
            cut
        }
    };

    let asked = messages.iter().find(|m| m.role == Role::User)?;
    let mut digest = format!("Asked: {}", flat(asked.event_preview(), 150));
    let answered = messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| flat(m.content.event_preview(), 220))
        .find(|text| !text.is_empty());
    if let Some(answer) = answered {
        digest.push_str(&format!(" | Outcome: {answer}"));
    }
    Some(digest)
}

/// Summaries written before digests existed are raw transcripts, often starting with nca's
/// own system prompt. Injecting one back only adds noise, so they are ignored.
fn is_transcript_dump(kind: &str, content: &str) -> bool {
    kind == "session-summary"
        && ["[System]:", "[User]:", "[Assistant]:"]
            .iter()
            .any(|marker| content.starts_with(marker))
}

/// Configuration for spawning a child session.
pub struct ChildSessionConfig {
    pub parent_session_id: String,
    pub task: String,
    pub workspace_root: PathBuf,
    pub config: NcaConfig,
    pub parent_summary: String,
    pub use_worktree: bool,
    pub focus_files: Vec<String>,
    pub skills: Vec<String>,
}

/// Result of a spawned child session.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChildSessionResult {
    pub child_session_id: String,
    pub status: String,
    pub output: String,
    pub workspace: String,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    /// Commit made on the child's branch from its worktree changes, if any.
    pub commit: Option<String>,
}

fn build_subagent_context_prompt(
    parent_summary: &str,
    task: &str,
    focus_files: &[String],
    skills: &[String],
) -> String {
    let mut context_prompt = format!(
        "You are a sub-agent spawned by a parent session to handle a specific task.\n\n\
         ## Parent Context\n{}\n\n\
         ## Your Task\n{}",
        parent_summary, task
    );

    if !skills.is_empty() {
        context_prompt.push_str(
            "\n\n## Recommended Skills\nLoad these with invoke_skill before starting if they apply:\n",
        );
        for skill in skills {
            context_prompt.push_str(&format!("- {skill}\n"));
        }
    }

    if !focus_files.is_empty() {
        context_prompt.push_str("\n\n## Focus Files\n");
        for file in focus_files {
            context_prompt.push_str(&format!("- {file}\n"));
        }
    }

    context_prompt
}

/// Spawn a child session that inherits parent context and runs to completion.
/// Returns the result of the child run. This is a blocking async call.
pub async fn spawn_child_session(
    cfg: ChildSessionConfig,
    event_tx: Option<tokio::sync::mpsc::Sender<AgentEvent>>,
) -> Result<ChildSessionResult, String> {
    // Child sessions are non-interactive and already authorized by the parent
    // approval. Elevate to BypassPermissions so sub-agents can write files,
    // run tools, and spawn their own children without being auto-denied.
    let mut child_config = cfg.config.clone();
    child_config.permissions.mode = nca_common::config::PermissionMode::BypassPermissions;

    // Pick the child id and its worktree before building the supervisor: the tool registry,
    // the PTY, and MCP tools all bind to the workspace root at construction time.
    let child_id = generate_session_id();
    let mut worktree: Option<crate::worktree::WorktreeInfo> = None;
    let mut tools_root = cfg.workspace_root.clone();
    if cfg.use_worktree {
        let wt_mgr = crate::worktree::WorktreeManager::new(&cfg.workspace_root);
        if wt_mgr.is_git_repo() {
            match wt_mgr.create_worktree(&child_id) {
                Ok(info) => {
                    tools_root = info.worktree_path.clone();
                    worktree = Some(info);
                }
                Err(e) => {
                    tracing::warn!("Failed to create worktree for child session: {e}");
                }
            }
        }
    }

    let mut sup = Supervisor::create(SupervisorConfig {
        config: child_config,
        workspace_root: tools_root,
        state_root: Some(cfg.workspace_root.clone()),
        safe_mode: false,
        interactive_approvals: false,
        session_id: Some(child_id.clone()),
        approval_handler: Some(Arc::new(AutoDenyHandler) as Arc<dyn ApprovalHandler>),
        orchestration_context: None,
        enable_ipc: true,
    })
    .await
    .map_err(|e| e.to_string())?;

    if let Some(info) = worktree {
        sup.set_worktree_info(
            info.worktree_path.clone(),
            info.branch_name.clone(),
            info.base_branch.clone(),
        );
    }

    sup.set_parent(
        cfg.parent_session_id.clone(),
        Some(cfg.parent_summary.clone()),
        Some(cfg.task.clone()),
    );

    if let Some(ref tx) = event_tx {
        let _ = tx
            .send(AgentEvent::ChildSessionSpawned {
                parent_session_id: cfg.parent_session_id.clone(),
                child_session_id: child_id.clone(),
                task: cfg.task.clone(),
                workspace: sup.workspace_root.clone(),
                branch: sup.branch.clone(),
            })
            .await;
    }

    let context_prompt = build_subagent_context_prompt(
        &cfg.parent_summary,
        &cfg.task,
        &cfg.focus_files,
        &cfg.skills,
    );

    let mut handle = sup.take_handle();
    let event_rx = handle.take_event_rx();
    let log_path = handle.event_log_path.clone();

    let parent_forward = event_tx.map(|tx| (child_id.clone(), tx));
    let fanout = event_rx.map(|rx| spawn_event_fanout(rx, log_path, None, None, parent_forward));

    let result = sup.run_turn(&context_prompt).await;

    let (status, output) = match result {
        Ok(text) => {
            sup.finish(EndReason::Completed).await;
            ("completed".to_string(), text)
        }
        Err(e) => {
            sup.finish(EndReason::Error).await;
            ("error".to_string(), e.to_string())
        }
    };

    if let Some(f) = fanout {
        f.abort();
    }

    let branch = sup.branch.clone();
    let wt_path = sup.worktree_path.clone().map(|p| p.display().to_string());

    // Checkpoint the child's work on its own branch, so the output is reachable from git
    // instead of living only as uncommitted files in a worktree.
    let commit = match sup.worktree_path.clone() {
        Some(path) => {
            let message = format!(
                "subagent {child_id}: {}",
                cfg.task
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect::<String>()
            );
            match tokio::task::spawn_blocking(move || {
                crate::worktree::commit_worktree_changes(&path, &message)
            })
            .await
            {
                Ok(Ok(commit)) => commit,
                Ok(Err(error)) => {
                    tracing::warn!("sub-agent {child_id}: could not commit its changes: {error}");
                    None
                }
                Err(error) => {
                    tracing::warn!("sub-agent {child_id}: commit task failed: {error}");
                    None
                }
            }
        }
        None => None,
    };

    Ok(ChildSessionResult {
        child_session_id: child_id,
        status,
        output,
        workspace: sup.workspace_root.display().to_string(),
        branch,
        worktree_path: wt_path,
        commit,
    })
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Get the last session ID from the last-session pointer, if it exists and is valid.
/// Falls back to finding the most recently updated session in the sessions directory.
pub async fn get_last_session_id(
    config: &NcaConfig,
    workspace_root: &Path,
) -> anyhow::Result<Option<String>> {
    // First, try the explicit last-session pointer
    let store = LastSessionStore::new(resolve_last_session_path(config, workspace_root));
    match store.load().await {
        Ok(Some(id)) => {
            // Verify the session still exists on disk.
            let session_store = SessionStore::new(resolve_sessions_dir(config, workspace_root));
            match session_store.load(&id).await {
                Ok(_) => return Ok(Some(id)),
                Err(_) => {
                    // Session file missing or corrupted; clear the stale pointer.
                    let _ = store.clear().await;
                }
            }
        }
        Ok(None) => {
            // No pointer file - fall through to scan sessions dir
        }
        Err(e) => {
            tracing::warn!("failed to load last session pointer: {}", e);
            // Fall through to scan sessions dir
        }
    }

    // Fallback: find the most recently updated session in the sessions directory
    let session_store = SessionStore::new(resolve_sessions_dir(config, workspace_root));
    let ids = match session_store.list().await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::debug!("failed to list sessions: {}", e);
            return Ok(None);
        }
    };

    let mut latest: Option<(String, chrono::DateTime<chrono::Utc>)> = None;
    for id in ids {
        match session_store.load(&id).await {
            Ok(session) => {
                let should_replace = latest
                    .as_ref()
                    .map(|(_, updated_at)| session.meta.updated_at > *updated_at)
                    .unwrap_or(true);
                if should_replace {
                    latest = Some((session.meta.id, session.meta.updated_at));
                }
            }
            Err(_) => continue,
        }
    }

    if let Some((id, _)) = latest {
        // Update the last-session pointer for future runs
        let _ = store.save(&id).await;
        Ok(Some(id))
    } else {
        Ok(None)
    }
}

/// `NCA_HOME` is process-wide and tests run in parallel, so every test that resolves a path
/// from it holds this lock.
#[cfg(test)]
static NCA_HOME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use nca_common::event::AgentCommand;
    use nca_common::message::{Message, Role};
    use nca_common::session::{SessionMeta, SessionState, SessionStatus};
    use std::fs;

    fn write_session_for_test(
        workspace: &std::path::Path,
        id: &str,
        updated_at: chrono::DateTime<Utc>,
        model: &str,
        status: SessionStatus,
    ) {
        let config = nca_common::config::NcaConfig::default();
        let sessions_dir = resolve_sessions_dir(&config, workspace);
        std::fs::create_dir_all(&sessions_dir).expect("create sessions dir");

        let session = SessionState {
            meta: SessionMeta {
                id: id.to_string(),
                created_at: updated_at - Duration::minutes(1),
                updated_at,
                workspace: workspace.to_path_buf(),
                model: model.to_string(),
                status,
                pid: None,
                socket_path: None,
                worktree_path: None,
                branch: None,
                base_branch: None,
                parent_session_id: None,
                child_session_ids: Vec::new(),
                inherited_summary: None,
                spawn_reason: None,
                session_summary: None,
                title: None,
                orchestration: None,
            },
            messages: vec![Message::user("hello")],
            total_input_tokens: 0,
            total_output_tokens: 0,
            estimated_cost_usd: 0.0,
            todos: Vec::new(),
        };

        let json = serde_json::to_string_pretty(&session).expect("serialize session");
        fs::write(sessions_dir.join(format!("{id}.json")), json).expect("write session");
    }

    #[test]
    fn summaries_leave_out_the_system_prompt() {
        let messages = vec![
            Message::system("You are nca, a coding agent."),
            Message::system("## Conversation Summary (Earlier Context)\n\nUses Rust."),
            Message::user("what stack do I use?"),
            Message::assistant("Rust and Tokio."),
        ];

        let parent = build_parent_summary(&messages);
        assert!(!parent.contains("You are nca"));
        assert!(parent.starts_with("[Summary]:"));
        assert_eq!(
            build_memory_digest(&messages).as_deref(),
            Some("Asked: what stack do I use? | Outcome: Rust and Tokio.")
        );
        assert_eq!(build_memory_digest(&messages[..2]), None);
        assert!(is_transcript_dump("session-summary", "[User]: hi"));
        assert!(!is_transcript_dump("note", "[User]: keep my note"));
    }

    #[tokio::test]
    async fn new_session_gets_its_own_id_log_and_file() {
        let _env = NCA_HOME_LOCK.lock().await;
        let home = tempfile::tempdir().expect("home");
        unsafe { std::env::set_var("NCA_HOME", home.path()) };
        let temp = tempfile::tempdir().expect("tempdir");
        let mut config = NcaConfig::default();
        config.provider.minimax.api_key = Some("test-key".into());
        let mut sup = Supervisor::create(SupervisorConfig {
            config,
            workspace_root: temp.path().to_path_buf(),
            state_root: None,
            safe_mode: false,
            interactive_approvals: false,
            session_id: None,
            approval_handler: None,
            orchestration_context: None,
            enable_ipc: false,
        })
        .await
        .expect("create");
        let mut events = sup.take_handle().take_event_rx().expect("event channel");
        let watched = sup.watch_parent_context();
        let old_id = sup.session_id().to_string();
        let old_log = sup.event_log_path();
        sup.agent_mut().messages.push(Message::user("first"));
        sup.todos.lock().expect("todos").push(AgentTodo {
            id: "1".into(),
            content: "old work".into(),
            status: Default::default(),
            source: Default::default(),
        });

        sup.publish_parent_context(None);
        assert!(watched.borrow().summary.contains("first"));

        sup.start_new_session().await.expect("new session");

        let new_id = sup.session_id().to_string();
        assert_ne!(new_id, old_id);
        assert_eq!(watched.borrow().session_id, new_id);
        assert_eq!(watched.borrow().summary, "");
        assert!(sup.todos().is_empty());
        let saved = sup.session_store().load(&new_id).await.expect("new file");
        assert!(saved.messages.iter().all(|m| m.role == Role::System));
        assert!(sup.session_store().load(&old_id).await.is_ok());

        // Writers move to the new file when the announcement reaches them, not before.
        let mut log = old_log.clone();
        let mut ended_in_old_log = false;
        while let Ok(event) = events.try_recv() {
            if let Some(next) = rotated_event_log(&log, &event) {
                log = next;
            }
            if matches!(event, AgentEvent::SessionEnded { .. }) {
                ended_in_old_log = log == old_log;
            }
        }
        assert!(ended_in_old_log);
        assert_eq!(log, sup.event_log_path());
    }

    #[tokio::test]
    async fn resume_keeps_one_system_prompt_at_the_front() {
        let _env = NCA_HOME_LOCK.lock().await;
        let home = tempfile::tempdir().expect("home");
        unsafe { std::env::set_var("NCA_HOME", home.path()) };
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path();
        let id = "resume-system-prompt";
        write_session_for_test(
            workspace,
            id,
            Utc::now(),
            "test-model",
            SessionStatus::Completed,
        );

        let mut config = NcaConfig::default();
        config.provider.minimax.api_key = Some("test-key".into());

        let supervisor = Supervisor::resume(config, workspace, false, false, id, None)
            .await
            .expect("resume");
        let messages = &supervisor.agent().messages;

        assert_eq!(messages[0].role, Role::System);
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == Role::System)
                .count(),
            1,
            "resume must replace the harness prompt, not append it"
        );
        assert!(messages.iter().any(|message| {
            message.role == Role::User && message.content.to_summary_text().contains("hello")
        }));
    }

    #[tokio::test]
    async fn get_last_session_id_falls_back_to_most_recent() {
        let _env = NCA_HOME_LOCK.lock().await;
        let home = tempfile::tempdir().expect("home");
        unsafe { std::env::set_var("NCA_HOME", home.path()) };
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path();
        let _ = std::fs::create_dir_all(workspace);
        let now = Utc::now();

        // Write sessions WITHOUT last_session pointer
        write_session_for_test(
            workspace,
            "session-oldest",
            now - Duration::minutes(10),
            "MiniMax-M2.5",
            SessionStatus::Completed,
        );
        write_session_for_test(
            workspace,
            "session-middle",
            now - Duration::minutes(5),
            "MiniMax-M2.5",
            SessionStatus::Completed,
        );
        write_session_for_test(
            workspace,
            "session-newest",
            now,
            "MiniMax-M2.5",
            SessionStatus::Running,
        );

        let config = nca_common::config::NcaConfig::default();
        let session_id = get_last_session_id(&config, workspace)
            .await
            .expect("get_last_session_id should succeed")
            .expect("should find a session");

        // Should find the most recent session
        assert_eq!(session_id, "session-newest");

        // The last_session pointer should now be updated under product home
        let last_session_path = resolve_last_session_path(&config, workspace);
        assert!(
            last_session_path.exists(),
            "last_session should be created at {}",
            last_session_path.display()
        );
        let content = std::fs::read_to_string(&last_session_path).unwrap();
        assert_eq!(content.trim(), "session-newest");
        unsafe { std::env::remove_var("NCA_HOME") };
    }

    #[tokio::test]
    async fn send_message_forwards_prompt_to_session_queue() {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (control_tx, _control_rx) = mpsc::unbounded_channel();

        let task = spawn_command_consumer_with_store(
            cmd_rx,
            None,
            None,
            None,
            None,
            Some(prompt_tx),
            Some(control_tx),
        );

        cmd_tx
            .send(AgentCommand::SendMessage {
                content: "hello from ipc".into(),
            })
            .unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_secs(1), prompt_rx.recv())
            .await
            .expect("prompt should be forwarded")
            .expect("prompt channel should remain open");
        assert_eq!(received, "hello from ipc");

        let _ = cmd_tx.send(AgentCommand::Shutdown);
        task.abort();
    }

    #[tokio::test]
    async fn answer_question_resolves_pending_channel() {
        use nca_common::event::QuestionSelection;

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let pending: Arc<Mutex<HashMap<String, oneshot::Sender<QuestionSelection>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = oneshot::channel();
        pending.lock().unwrap().insert("q-1".into(), tx);

        let task = spawn_command_consumer_with_store(
            cmd_rx,
            None,
            Some(pending.clone()),
            None,
            None,
            None,
            None,
        );

        cmd_tx
            .send(AgentCommand::AnswerQuestion {
                question_id: "q-1".into(),
                selection: QuestionSelection::Suggested,
            })
            .unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_secs(1), rx)
            .await
            .expect("timeout")
            .expect("channel");
        assert!(matches!(got, QuestionSelection::Suggested));

        let _ = cmd_tx.send(AgentCommand::Shutdown);
        task.abort();
    }

    #[tokio::test]
    async fn spawn_subagent_consumer_rejects_unknown_skill_names() {
        let temp = tempfile::tempdir().expect("tempdir");
        let skill_dir = temp.path().join(".nca/skills/review");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: Review\ncommand: review\n---\nReview code.\n",
        )
        .expect("write skill");

        let (spawn_tx, spawn_rx) = mpsc::channel(1);
        let handle = spawn_subagent_consumer(
            spawn_rx,
            watch::channel(ParentContext {
                session_id: "parent-1".into(),
                summary: String::new(),
            })
            .1,
            temp.path().to_path_buf(),
            NcaConfig::default(),
            None,
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        spawn_tx
            .send(SpawnRequest {
                task: "Review code".into(),
                focus_files: vec![],
                skills: vec!["unknown-skill".into()],
                use_worktree: false,
                reply: reply_tx,
            })
            .await
            .expect("send spawn request");

        let response = tokio::time::timeout(std::time::Duration::from_secs(1), reply_rx)
            .await
            .expect("reply timeout")
            .expect("reply channel");

        assert_eq!(response.status, "error");
        assert!(
            response
                .output
                .contains("Unknown skill name(s): unknown-skill")
        );
        assert!(response.output.contains("Available skills:"));
        assert!(response.output.contains("review"));

        handle.abort();
    }

    #[test]
    fn build_subagent_context_prompt_includes_skills_when_present() {
        let prompt = build_subagent_context_prompt(
            "Parent discussed parser cleanup.",
            "Refactor the parser.",
            &[String::from("src/parser.rs")],
            &[String::from("rust-refactor"), String::from("testing")],
        );

        assert!(prompt.contains("## Recommended Skills"));
        assert!(prompt.contains("Load these with invoke_skill before starting if they apply:"));
        assert!(prompt.contains("- rust-refactor"));
        assert!(prompt.contains("- testing"));
        assert!(prompt.contains("## Focus Files"));
    }

    #[test]
    fn build_subagent_context_prompt_omits_skills_section_when_empty() {
        let prompt = build_subagent_context_prompt(
            "Parent discussed parser cleanup.",
            "Refactor the parser.",
            &[],
            &[],
        );

        assert!(!prompt.contains("## Recommended Skills"));
        assert!(!prompt.contains("invoke_skill before starting"));
    }

    /// Serves `GET /v1/models` only once the gate opens; connections accepted
    /// before that hang, like a stalled provider. Returns the base URL, the
    /// gate, and a request counter.
    async fn gated_model_server(
        context_length: u64,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let body =
            format!(r#"{{"data":[{{"id":"test-model","context_length":{context_length}}}]}}"#);
        tokio::spawn({
            let gate = Arc::clone(&gate);
            let requests = Arc::clone(&requests);
            async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let gate = Arc::clone(&gate);
                    let body = body.clone();
                    tokio::spawn(async move {
                        let mut buffer = [0u8; 4096];
                        let _ = socket.read(&mut buffer).await;
                        while !gate.load(Ordering::SeqCst) {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                        let _ = socket
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                )
                                .as_bytes(),
                            )
                            .await;
                    });
                }
            }
        });
        (base, gate, requests)
    }

    fn gated_config(base: &str) -> NcaConfig {
        let mut config = NcaConfig::default();
        config.provider.default = nca_common::config::ProviderKind::Custom;
        config.provider.custom.base_url = base.to_string();
        config.provider.custom.api_key = Some("test-key".into());
        config.provider.custom.model = "test-model".into();
        config.provider.custom.compatibility = nca_common::config::ProviderCompatibility::OpenAi;
        config.model.default_model = "test-model".into();
        config
    }

    async fn gated_supervisor(base: &str, workspace: &std::path::Path) -> Supervisor {
        Supervisor::create(SupervisorConfig {
            config: gated_config(base),
            workspace_root: workspace.to_path_buf(),
            state_root: None,
            safe_mode: false,
            interactive_approvals: false,
            session_id: Some("gated-test".into()),
            approval_handler: None,
            orchestration_context: None,
            enable_ipc: false,
        })
        .await
        .expect("create supervisor")
    }

    #[test]
    fn large_prompt_guard_matches_half_the_window() {
        assert!(!prompt_is_large_for_window("hello", 200_000));
        // ~99,999 tokens is not large next to a 200k window; ~100,001 is.
        assert!(!prompt_is_large_for_window(&"x".repeat(399_999), 200_000));
        assert!(prompt_is_large_for_window(&"x".repeat(400_004), 200_000));
        assert!(!prompt_is_large_for_window("x", 0));
    }

    #[tokio::test]
    async fn create_never_waits_for_a_hung_provider_and_the_next_turn_applies_the_live_window() {
        let _env = NCA_HOME_LOCK.lock().await;
        let home = tempfile::tempdir().expect("home");
        unsafe { std::env::set_var("NCA_HOME", home.path()) };
        let (base, gate, _requests) = gated_model_server(424_242).await;
        let temp = tempfile::tempdir().expect("tempdir");

        // The models endpoint hangs until the gate opens; creation must not.
        let started = std::time::Instant::now();
        let mut sup = gated_supervisor(&base, temp.path()).await;
        assert!(
            started.elapsed() < std::time::Duration::from_millis(250),
            "create waited {:?} on a hung provider",
            started.elapsed()
        );
        // Built-in fallback for an unknown model until the lookup lands.
        assert_eq!(sup.context_stats().context_window, 200_000);
        assert_eq!(sup.agent().request_token_budget(), Some(200_000));

        // An ordinary prompt never waits for the in-flight lookup.
        let started = std::time::Instant::now();
        sup.apply_pending_model_limits("hello").await;
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert_eq!(sup.context_stats().context_window, 200_000);

        gate.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sup.context_stats().context_window != 424_242 {
            sup.apply_pending_model_limits("hello again").await;
            assert!(
                std::time::Instant::now() < deadline,
                "live window was never applied"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(sup.agent().request_token_budget(), Some(424_242));
        unsafe { std::env::remove_var("NCA_HOME") };
    }

    #[tokio::test]
    async fn a_large_first_prompt_waits_for_the_live_window_instead_of_the_fallback() {
        let _env = NCA_HOME_LOCK.lock().await;
        let home = tempfile::tempdir().expect("home");
        unsafe { std::env::set_var("NCA_HOME", home.path()) };
        let (base, gate, _requests) = gated_model_server(424_242).await;
        let temp = tempfile::tempdir().expect("tempdir");
        let mut sup = gated_supervisor(&base, temp.path()).await;
        assert_eq!(sup.context_stats().context_window, 200_000);

        // ~150k tokens next to a 200k fallback window: the lookup is given a
        // brief chance to land before the prompt is fitted.
        let huge = "x".repeat(600_000);
        let opener = Arc::clone(&gate);
        let started = std::time::Instant::now();
        tokio::join!(sup.apply_pending_model_limits(&huge), async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            opener.store(true, Ordering::SeqCst);
        });
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(100),
            "large prompt did not wait for the lookup: {:?}",
            started.elapsed()
        );
        assert_eq!(sup.context_stats().context_window, 424_242);
        assert_eq!(sup.agent().request_token_budget(), Some(424_242));
        unsafe { std::env::remove_var("NCA_HOME") };
    }
}

#[cfg(test)]
mod state_root_tests {
    use super::*;

    /// Default config with a placeholder key, so provider construction succeeds offline.
    fn offline_config() -> NcaConfig {
        let mut config = NcaConfig::default();
        config.provider.minimax.api_key = Some("test-key".into());
        config
    }

    /// A private product home, so these tests neither race the others nor touch the real one.
    async fn isolated_home() -> (tokio::sync::MutexGuard<'static, ()>, tempfile::TempDir) {
        let lock = NCA_HOME_LOCK.lock().await;
        let home = tempfile::tempdir().expect("home");
        unsafe { std::env::set_var("NCA_HOME", home.path()) };
        (lock, home)
    }

    #[tokio::test]
    async fn worktree_child_uses_its_worktree_for_tools_and_the_parent_for_state() {
        let _home = isolated_home().await;
        let parent = tempfile::tempdir().expect("parent dir");
        let worktree = tempfile::tempdir().expect("worktree dir");
        let parent_root = parent.path().canonicalize().expect("canonical parent");
        let worktree_root = worktree.path().canonicalize().expect("canonical worktree");

        let sup = Supervisor::create(SupervisorConfig {
            config: offline_config(),
            workspace_root: worktree_root.clone(),
            state_root: Some(parent_root.clone()),
            safe_mode: false,
            interactive_approvals: false,
            session_id: Some("child-test".into()),
            approval_handler: None,
            orchestration_context: None,
            enable_ipc: false,
        })
        .await
        .expect("create child supervisor");

        // Tools, PTY, and file paths are rooted in the worktree...
        assert_eq!(sup.workspace_root, worktree_root);
        // ...while project memory and the session store belong to the parent workspace.
        assert_eq!(sup.state_root, parent_root);
        assert_eq!(
            sup.memory_store_path(),
            resolve_memory_path(&sup.config, &parent_root)
        );
        assert_ne!(
            sup.memory_store_path(),
            resolve_memory_path(&sup.config, &worktree_root)
        );
    }

    #[tokio::test]
    async fn supervisor_without_state_root_keeps_state_in_its_workspace() {
        let _home = isolated_home().await;
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().canonicalize().expect("canonical root");
        let sup = Supervisor::create(SupervisorConfig {
            config: offline_config(),
            workspace_root: root.clone(),
            state_root: None,
            safe_mode: false,
            interactive_approvals: false,
            session_id: None,
            approval_handler: None,
            orchestration_context: None,
            enable_ipc: false,
        })
        .await
        .expect("create supervisor");
        assert_eq!(sup.state_root, root);
    }

    #[test]
    fn git_branch_is_read_from_a_repository_or_a_linked_worktree() {
        let dir = tempfile::tempdir().expect("dir");
        let repo = dir.path().join("repo");
        let nested = repo.join("src/deep");
        std::fs::create_dir_all(&nested).expect("nested");
        assert_eq!(detect_git_branch(&nested), None);

        let linked_git = repo.join(".git/worktrees/wt");
        std::fs::create_dir_all(&linked_git).expect("git dirs");
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/one\n").expect("HEAD");
        assert_eq!(detect_git_branch(&nested).as_deref(), Some("feat/one"));

        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).expect("worktree");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", linked_git.display()),
        )
        .expect(".git file");
        std::fs::write(linked_git.join("HEAD"), "ref: refs/heads/two\n").expect("HEAD");
        assert_eq!(detect_git_branch(&worktree).as_deref(), Some("two"));

        std::fs::write(linked_git.join("HEAD"), "534f3e2\n").expect("HEAD");
        assert_eq!(detect_git_branch(&worktree), None);
    }

    #[tokio::test]
    async fn save_keeps_child_sessions_recorded_on_disk() {
        let _home = isolated_home().await;
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().canonicalize().expect("canonical root");
        let sup = Supervisor::create(SupervisorConfig {
            config: offline_config(),
            workspace_root: root.clone(),
            state_root: None,
            safe_mode: false,
            interactive_approvals: false,
            session_id: Some("parent-keeps-children".into()),
            approval_handler: None,
            orchestration_context: None,
            enable_ipc: false,
        })
        .await
        .expect("create parent");

        // A child appends itself to the parent's file while the parent is still running.
        let store = SessionStore::new(resolve_sessions_dir(&sup.config, &sup.state_root));
        let mut on_disk = store
            .load("parent-keeps-children")
            .await
            .expect("parent on disk");
        on_disk.meta.child_session_ids.push("child-9".into());
        store.save(&on_disk).await.expect("child append");

        // The parent's own save must not drop that child.
        sup.save().await.expect("parent save");
        let after = store.load("parent-keeps-children").await.expect("reload");
        assert_eq!(after.meta.child_session_ids, vec!["child-9".to_string()]);
    }

    #[tokio::test]
    async fn display_summary_is_plain_text_without_role_markers() {
        let _home = isolated_home().await;
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().canonicalize().expect("canonical root");
        let mut sup = Supervisor::create(SupervisorConfig {
            config: offline_config(),
            workspace_root: root,
            state_root: None,
            safe_mode: false,
            interactive_approvals: false,
            session_id: None,
            approval_handler: None,
            orchestration_context: None,
            enable_ipc: false,
        })
        .await
        .expect("create");
        sup.agent_mut()
            .messages
            .push(nca_common::message::Message::assistant(
                "Done.  All\n\ntests pass.",
            ));
        assert_eq!(sup.display_summary(), "Done. All tests pass.");
    }
}
