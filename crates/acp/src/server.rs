//! JSON-RPC method handlers and the session registry.

use crate::history;
use crate::options;
use crate::session::{SessionSlot, TurnError, TurnTask};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{
    AgentCapabilities, AvailableCommandsUpdate, CancelNotification, CurrentModeUpdate,
    DeleteSessionRequest, DeleteSessionResponse, Implementation, InitializeRequest,
    InitializeResponse, ListSessionsRequest, ListSessionsResponse, LoadSessionRequest,
    LoadSessionResponse, McpServer, NewSessionRequest, NewSessionResponse, PromptCapabilities,
    PromptRequest, PromptResponse, SessionCapabilities, SessionConfigOption,
    SessionDeleteCapabilities, SessionId, SessionInfo, SessionListCapabilities,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, StopReason,
};
use agent_client_protocol::{Client, ConnectionTo, Error, Responder};
use nca_common::config::{NcaConfig, PermissionMode};
use nca_common::session::SessionStatus;
use nca_runtime::session_store::SessionStore;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Mutex;

const DEFAULT_MAX_LIVE_SESSIONS: usize = 3;

pub struct AcpOptions {
    pub model: Option<String>,
    pub safe: bool,
    pub permission_mode: Option<PermissionMode>,
}

pub struct AcpServer {
    base_config: NcaConfig,
    model_override: Option<String>,
    permission_override: Option<PermissionMode>,
    safe: bool,
    sessions: Mutex<HashMap<String, Arc<SessionSlot>>>,
    known_sessions: Mutex<HashMap<String, PathBuf>>,
    max_live: usize,
    elicitation: Arc<AtomicBool>,
    supports_compaction: Arc<AtomicBool>,
    migrated_workspaces: Mutex<HashSet<PathBuf>>,
}

impl AcpServer {
    pub fn new(mut config: NcaConfig, options: AcpOptions) -> Self {
        if let Some(model) = options.model.as_deref() {
            config.apply_model_override(model);
        }
        if let Some(mode) = options.permission_mode {
            config.permissions.mode = mode;
        }
        let max_live = std::env::var("NCA_ACP_MAX_LIVE_SESSIONS")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_MAX_LIVE_SESSIONS);
        Self {
            base_config: config,
            model_override: options.model,
            permission_override: options.permission_mode,
            safe: options.safe,
            sessions: Mutex::new(HashMap::new()),
            known_sessions: Mutex::new(HashMap::new()),
            max_live,
            elicitation: Arc::new(AtomicBool::new(false)),
            supports_compaction: Arc::new(AtomicBool::new(false)),
            migrated_workspaces: Mutex::new(HashSet::new()),
        }
    }

    /// Config for one workspace: the workspace's own `.nca/config.toml` layered
    /// over the global file, with the command-line overrides re-applied.
    async fn config_for(&self, cwd: &Path) -> NcaConfig {
        self.config_for_with_servers(cwd, &[]).await
    }

    /// Config for one workspace, plus the MCP servers the ACP client supplied for this
    /// session. A desktop client often ships its own tools (search, browsers, issue
    /// trackers) as MCP servers; ignoring them would leave the agent without capabilities
    /// the user already has open. Servers named in the workspace config win on a clash,
    /// so a local override stays authoritative.
    async fn config_for_with_servers(&self, cwd: &Path, servers: &[McpServer]) -> NcaConfig {
        // session/new and session/load accept any workspace path, so migrate
        // that workspace rather than only the process cwd. Run the copy off the
        // Tokio worker and only once per workspace in this process.
        self.prepare_workspace(cwd).await;
        let mut config = match NcaConfig::load_for_workspace_readonly(cwd) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(error = %error, workspace = %cwd.display(), "workspace config load failed; using startup config");
                self.base_config.clone()
            }
        };
        if let Some(model) = self.model_override.as_deref() {
            config.apply_model_override(model);
        }
        if let Some(mode) = self.permission_override {
            config.permissions.mode = mode;
        }
        for server in servers {
            let Some(converted) = crate::mcp::to_server_config(server) else {
                continue;
            };
            if config
                .mcp
                .servers
                .iter()
                .any(|existing| existing.name == converted.name)
            {
                tracing::info!(
                    server = %converted.name,
                    "client MCP server shadowed by the workspace config"
                );
                continue;
            }
            config.mcp.servers.push(converted);
        }
        config
    }

    pub async fn initialize(
        &self,
        request: InitializeRequest,
        responder: Responder<InitializeResponse>,
    ) -> Result<(), Error> {
        if let Some(client) = request.client_info.as_ref() {
            crate::translate::set_client_name(&client.name);
        }
        let supports_elicitation = request
            .client_capabilities
            .elicitation
            .as_ref()
            .is_some_and(|capabilities| capabilities.supports_form());
        self.elicitation
            .store(supports_elicitation, Ordering::SeqCst);
        let supports_compaction = request
            .client_capabilities
            .session
            .as_ref()
            .and_then(|session| session.compaction.as_ref())
            .is_some();
        self.supports_compaction
            .store(supports_compaction, Ordering::SeqCst);

        // Warm the provider's model catalog while the client sets up, so the
        // first `session/new` can list the provider's models right away.
        let warm = self.base_config.clone();
        tokio::spawn(async move {
            nca_runtime::model_limits_api::fetch_provider_model_ids(&warm).await;
        });

        let capabilities = AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(PromptCapabilities::new().image(true).embedded_context(true))
            .session_capabilities(
                SessionCapabilities::new()
                    .list(Some(SessionListCapabilities::new()))
                    .delete(Some(SessionDeleteCapabilities::new())),
            );

        let response = InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(capabilities)
            .agent_info(Some(
                Implementation::new("nca", env!("CARGO_PKG_VERSION")).title("nca"),
            ));
        responder.respond(response)
    }

    pub async fn new_session(
        &self,
        request: NewSessionRequest,
        responder: Responder<NewSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        match self
            .create_session(request.cwd, cx.clone(), &request.mcp_servers)
            .await
        {
            Ok(slot) => {
                let (_, _, mode) = slot.config_snapshot().await;
                slot.load_model_catalog().await;
                let response = NewSessionResponse::new(slot.id.clone())
                    .modes(options::session_modes(mode))
                    .config_options(slot.config_options().await);
                responder.respond(response)?;
                send_available_commands(&cx, &slot.id);
                slot.refresh_model_catalog();
                Ok(())
            }
            Err(message) => responder.respond_with_internal_error(message),
        }
    }

    pub async fn prompt(
        &self,
        request: PromptRequest,
        responder: Responder<PromptResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Some(slot) = self.session(&request.session_id).await else {
            return responder.respond_with_internal_error("unknown session");
        };
        if slot
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return responder
                .respond_with_internal_error("another prompt is already running on this session");
        }
        slot.touch();
        slot.clear_turn_outcome().await;

        let prompt = request.prompt;
        // Run the turn in its own Tokio task instead of `cx.spawn` (P0.3):
        // nested inside the connection future, every streamed chunk
        // re-polled the whole connection to deliver a few bytes. The handle
        // is kept on the slot so a closing connection can abort the turn
        // (see `abort_all_turn_tasks`); a normal `session/cancel` still
        // goes through the slot's flags so this task can answer the prompt
        // with `Cancelled` instead of vanishing with the responder.
        let task_slot = slot.clone();
        let task = TurnTask::spawn(async move {
            let _busy = BusyGuard(task_slot.clone());
            let result = tokio::select! {
                biased;
                result = task_slot.run_prompt(prompt) => result,
                _ = cx.incoming_closed() => {
                    // The client went away mid-turn. Dropping the turn
                    // future aborts it; the flags stop its provider stream
                    // and any tool the agent loop is waiting on.
                    task_slot.cancel().await;
                    Err(TurnError {
                        message: "connection closed".to_string(),
                        stop_reason: Some(StopReason::Cancelled),
                    })
                }
            };
            // Recorded before `busy` clears, so the EOF path can tell a
            // turn that just finished from one it aborted.
            task_slot
                .record_turn_outcome(turn_outcome_for(&result))
                .await;
            task_slot.busy.store(false, Ordering::SeqCst);
            match result {
                Ok(stop_reason) => {
                    let _ = responder.respond(PromptResponse::new(stop_reason));
                }
                Err(TurnError {
                    message,
                    stop_reason: Some(stop_reason),
                }) => {
                    let _ = responder.respond(PromptResponse::new(stop_reason));
                    tracing::warn!("turn ended early: {message}");
                }
                Err(TurnError { message, .. }) => {
                    let _ = responder.respond_with_internal_error(message);
                }
            }
        });
        slot.set_turn_task(task).await;
        Ok(())
    }

    pub async fn cancel(&self, notification: CancelNotification) -> Result<(), Error> {
        if let Some(slot) = self.session(&notification.session_id).await {
            slot.cancel().await;
        }
        Ok(())
    }

    pub async fn load_session(
        &self,
        request: LoadSessionRequest,
        responder: Responder<LoadSessionResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let session_id = request.session_id.clone();
        match self.load(request, cx.clone()).await {
            Ok((config, model, mode)) => {
                let slot = self.session(&session_id).await;
                if let Some(slot) = &slot {
                    slot.load_model_catalog().await;
                }
                let config_options = match &slot {
                    Some(slot) => slot.config_options().await,
                    None => options::config_options(&config, &model, mode, &[]),
                };
                let response = LoadSessionResponse::new()
                    .modes(options::session_modes(mode))
                    .config_options(config_options);
                responder.respond(response)?;
                if let Some(slot) = slot {
                    send_available_commands(&cx, &slot.id);
                    slot.refresh_model_catalog();
                }
                Ok(())
            }
            Err(message) => responder.respond_with_internal_error(message),
        }
    }

    async fn load(
        &self,
        request: LoadSessionRequest,
        cx: ConnectionTo<Client>,
    ) -> Result<(NcaConfig, String, PermissionMode), String> {
        let cwd = canonicalize(&request.cwd)?;
        let session_id = request.session_id.0.to_string();
        let store = self.store(&cwd).await;
        let state = store
            .load(&session_id)
            .await
            .map_err(|e| format!("cannot load session {session_id}: {e}"))?;
        if canonicalize(&state.meta.workspace)? != cwd {
            return Err(format!(
                "session {session_id} belongs to {}, not {}",
                state.meta.workspace.display(),
                cwd.display()
            ));
        }

        let existing = self.sessions.lock().await.get(&session_id).cloned();
        let slot = if let Some(slot) = existing {
            slot
        } else {
            let config = self.config_for(&cwd).await;
            let mut sessions = self.sessions.lock().await;
            sessions
                .entry(session_id.clone())
                .or_insert_with(|| {
                    SessionSlot::new(
                        session_id.clone(),
                        cwd.clone(),
                        config,
                        self.safe,
                        cx.clone(),
                        self.elicitation.clone(),
                        self.supports_compaction.load(Ordering::SeqCst),
                    )
                })
                .clone()
        };
        self.known_sessions
            .lock()
            .await
            .insert(session_id.clone(), cwd.clone());

        let log_path = self
            .store(&cwd)
            .await
            .sessions_dir()
            .join(format!("{session_id}.events.jsonl"));
        let last_id = history::replay(&log_path, &request.session_id, &cx, &cwd).await?;
        slot.resume_existing(last_id).await?;
        slot.touch();
        self.enforce_capacity(&slot.id).await;

        let (config, model, mode) = slot.config_snapshot().await;
        Ok((config, model, mode))
    }

    pub async fn list_sessions(
        &self,
        request: ListSessionsRequest,
        responder: Responder<ListSessionsResponse>,
    ) -> Result<(), Error> {
        match self.list(request).await {
            Ok(sessions) => responder.respond(ListSessionsResponse::new(sessions)),
            Err(message) => responder.respond_with_internal_error(message),
        }
    }

    async fn list(&self, request: ListSessionsRequest) -> Result<Vec<SessionInfo>, String> {
        let cwd = match request.cwd {
            Some(cwd) => canonicalize(&cwd)?,
            None => canonicalize(&std::env::current_dir().map_err(|e| e.to_string())?)?,
        };
        let store = self.store(&cwd).await;
        // The response is capped at 100 rows (below), so the recent page
        // covers it whenever the page is complete or already holds 100
        // sessions for this workspace; otherwise fall back to a full check.
        let blocking_cwd = cwd.clone();
        let (snapshots, _) = tokio::task::spawn_blocking(move || {
            use nca_runtime::session_index::RECENT_PAGE_CAP;
            if let Some(page) = store.list_snapshots_recent_sync(RECENT_PAGE_CAP) {
                let matches = page
                    .snapshots
                    .iter()
                    .filter(|snapshot| {
                        snapshot.workspace == blocking_cwd
                            || canonicalize(&snapshot.workspace)
                                .is_ok_and(|path| path == blocking_cwd)
                    })
                    .count();
                if matches >= 100 || page.snapshot_count <= RECENT_PAGE_CAP as u64 {
                    return Ok((page.snapshots, page.unreadable));
                }
            }
            store.list_snapshots_sync()
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        // Newest first already. Resolving a path costs several system calls, so only do it for
        // sessions saved under another spelling of this workspace.
        let matching: Vec<_> = snapshots
            .into_iter()
            .filter(|snapshot| {
                snapshot.workspace == cwd
                    || canonicalize(&snapshot.workspace).is_ok_and(|path| path == cwd)
            })
            .collect();
        // Remember every matching id. The response is capped, but delete has no cwd
        // and a custom history directory cannot be recovered by the product-home scan.
        let mut known = self.known_sessions.lock().await;
        for snapshot in &matching {
            known.insert(snapshot.id.clone(), cwd.clone());
        }
        drop(known);
        Ok(matching
            .into_iter()
            .take(100)
            .map(|snapshot| {
                SessionInfo::new(snapshot.id, cwd.clone())
                    .title(snapshot.title)
                    .updated_at(Some(snapshot.updated_at.to_rfc3339()))
            })
            .collect())
    }

    pub async fn set_mode(
        &self,
        request: SetSessionModeRequest,
        responder: Responder<SetSessionModeResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Some(mode) = options::permission_mode_for(request.mode_id.0.as_ref()) else {
            return responder
                .respond_with_internal_error(format!("unknown mode `{}`", request.mode_id.0));
        };
        let Some(slot) = self.session(&request.session_id).await else {
            return responder.respond_with_internal_error("unknown session");
        };
        if let Err(message) = slot.set_mode(mode).await {
            return responder.respond_with_internal_error(message);
        }
        let _ = cx.send_notification(SessionNotification::new(
            request.session_id.clone(),
            agent_client_protocol::schema::v1::SessionUpdate::CurrentModeUpdate(
                CurrentModeUpdate::new(request.mode_id.clone()),
            ),
        ));
        responder.respond(SetSessionModeResponse::new())
    }

    pub async fn set_config_option(
        &self,
        request: SetSessionConfigOptionRequest,
        responder: Responder<SetSessionConfigOptionResponse>,
        cx: ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Some(slot) = self.session(&request.session_id).await else {
            return responder.respond_with_internal_error("unknown session");
        };
        let Some(value) = request.value.as_value_id().map(|id| id.0.to_string()) else {
            return responder.respond_with_internal_error("expected a string option value");
        };

        let result = match request.config_id.0.as_ref() {
            "mode" => match options::permission_mode_for(&value) {
                Some(mode) => slot.set_mode(mode).await,
                None => Err(format!("unknown mode `{value}`")),
            },
            "model" => slot.set_model(&value).await,
            other => Err(format!("unknown config option `{other}`")),
        };
        if let Err(message) = result {
            return responder.respond_with_internal_error(message);
        }

        let config_options: Vec<SessionConfigOption> = slot.config_options().await;
        let _ = cx.send_notification(SessionNotification::new(
            request.session_id.clone(),
            agent_client_protocol::schema::v1::SessionUpdate::ConfigOptionUpdate(
                agent_client_protocol::schema::v1::ConfigOptionUpdate::new(config_options.clone()),
            ),
        ));
        responder.respond(SetSessionConfigOptionResponse::new(config_options))
    }

    async fn create_session(
        &self,
        cwd: PathBuf,
        cx: ConnectionTo<Client>,
        client_servers: &[agent_client_protocol::schema::v1::McpServer],
    ) -> Result<Arc<SessionSlot>, String> {
        let cwd = canonicalize(&cwd)?;
        let id = new_session_id();
        let config = self.config_for_with_servers(&cwd, client_servers).await;
        let slot = SessionSlot::new(
            id,
            cwd.clone(),
            config,
            self.safe,
            cx,
            self.elicitation.clone(),
            self.supports_compaction.load(Ordering::SeqCst),
        );
        slot.ensure_supervisor().await?;
        slot.touch();

        {
            let mut sessions = self.sessions.lock().await;
            sessions.insert(slot.id.clone(), slot.clone());
        }
        self.known_sessions
            .lock()
            .await
            .insert(slot.id.clone(), cwd);
        self.enforce_capacity(&slot.id).await;
        Ok(slot)
    }

    /// Remove a session from disk and from the live registry. The client must
    /// call `session/list` first so the server knows the workspace.
    pub async fn delete_session(
        &self,
        request: DeleteSessionRequest,
        responder: Responder<DeleteSessionResponse>,
    ) -> Result<(), Error> {
        let id = request.session_id.0.to_string();
        if let Some(slot) = self.session(&request.session_id).await
            && slot.busy.load(Ordering::SeqCst)
        {
            return responder
                .respond_with_internal_error("cannot delete a session while a prompt is running");
        }

        let slot = self.sessions.lock().await.remove(&id);
        let cwd = match &slot {
            Some(slot) => Some(slot.cwd.clone()),
            None => match self.known_sessions.lock().await.get(&id).cloned() {
                Some(cwd) => Some(cwd),
                None => find_session_workspace(&id),
            },
        };
        let Some(cwd) = cwd else {
            return responder.respond_with_internal_error(format!(
                "unknown session `{id}`; list sessions before deleting"
            ));
        };

        if let Some(slot) = slot {
            slot.discard().await;
        }
        let result = self.store(&cwd).await.delete(&id).await;
        self.known_sessions.lock().await.remove(&id);
        match result {
            Ok(()) => responder.respond(DeleteSessionResponse::new()),
            Err(message) => responder.respond_with_internal_error(message.to_string()),
        }
    }

    /// Abort every running prompt turn and wait for them to stop. Called
    /// when the connection ends so a dropped client cannot leave turns
    /// streaming (and holding providers) to nobody.
    pub async fn abort_all_turn_tasks(&self) {
        let slots: Vec<Arc<SessionSlot>> = {
            let sessions = self.sessions.lock().await;
            sessions.values().cloned().collect()
        };
        for slot in slots {
            slot.abort_turn_task().await;
        }
    }

    /// Finish every live session now that the stdio connection has ended
    /// cleanly (stdin EOF). Turns still running are aborted first and end
    /// cancelled; idle sessions take their latest turn's outcome, or
    /// `completed` if they never ran one in this process. Sessions already
    /// holding a terminal status from disk keep it. Without this a clean
    /// `nca acp` exit left sessions saved as `running`, unlike CLI runs,
    /// which finish before exiting.
    pub async fn finish_all_sessions_at_eof(&self) {
        let slots: Vec<(bool, Arc<SessionSlot>)> = {
            let sessions = self.sessions.lock().await;
            sessions
                .values()
                .map(|slot| (slot.busy.load(Ordering::SeqCst), Arc::clone(slot)))
                .collect()
        };
        for (_, slot) in &slots {
            slot.abort_turn_task().await;
        }
        for (was_busy, slot) in &slots {
            slot.finish_at_eof(*was_busy).await;
        }
    }

    /// Keep the number of live supervisors bounded. Evicted sessions keep their
    /// slot and resume from disk on the next prompt.
    async fn enforce_capacity(&self, keep: &str) {
        let slots: Vec<Arc<SessionSlot>> = {
            let sessions = self.sessions.lock().await;
            sessions.values().cloned().collect()
        };

        let mut live = Vec::new();
        for slot in &slots {
            match slot.supervisor.try_lock() {
                Ok(guard) if guard.is_some() => {
                    live.push((slot.last_used.load(Ordering::Relaxed), slot.clone()));
                }
                Err(_) => live.push((slot.last_used.load(Ordering::Relaxed), slot.clone())),
                _ => {}
            }
        }
        if live.len() <= self.max_live {
            return;
        }

        live.sort_by_key(|(used, _)| *used);
        let mut remaining = live.len();
        for (_, slot) in live {
            if remaining <= self.max_live {
                break;
            }
            if slot.id == keep || slot.busy.load(Ordering::SeqCst) {
                continue;
            }
            slot.evict().await;
            remaining -= 1;
        }
    }

    async fn session(&self, id: &SessionId) -> Option<Arc<SessionSlot>> {
        self.sessions.lock().await.get(id.0.as_ref()).cloned()
    }

    async fn store(&self, cwd: &Path) -> SessionStore {
        let config = self.config_for(cwd).await;
        SessionStore::new(nca_common::config::resolve_sessions_dir(&config, cwd))
    }

    async fn prepare_workspace(&self, cwd: &Path) {
        let mut migrated = self.migrated_workspaces.lock().await;
        if migrated.contains(cwd) {
            return;
        }
        let path = cwd.to_path_buf();
        match tokio::task::spawn_blocking(move || {
            nca_common::config::migrate_workspace_data_if_needed(&path)
        })
        .await
        {
            Ok(Ok(_)) => {
                migrated.insert(cwd.to_path_buf());
            }
            Ok(Err(error)) => {
                tracing::warn!(error = %error, workspace = %cwd.display(), "workspace data migration skipped");
            }
            Err(error) => {
                tracing::warn!(error = %error, workspace = %cwd.display(), "workspace migration task failed");
            }
        }
    }
}

/// Map a finished prompt turn onto the status the session should keep if
/// the connection ends next. A plain error mirrors CLI `nca run`, which
/// finishes the session as `Error`; a stop reason other than cancellation
/// means the turn ran its course.
fn turn_outcome_for(result: &Result<StopReason, TurnError>) -> SessionStatus {
    match result {
        Ok(StopReason::Cancelled) => SessionStatus::Cancelled,
        Ok(_) => SessionStatus::Completed,
        Err(TurnError {
            stop_reason: Some(StopReason::Cancelled),
            ..
        }) => SessionStatus::Cancelled,
        Err(TurnError {
            stop_reason: Some(_),
            ..
        }) => SessionStatus::Completed,
        Err(_) => SessionStatus::Error,
    }
}

/// Clears a session's busy flag when its turn task ends for any reason,
/// including being aborted when the connection closes mid-turn.
struct BusyGuard(Arc<SessionSlot>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

fn canonicalize(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map_err(|e| format!("invalid workspace path {}: {e}", path.display()))
}

fn send_available_commands(cx: &ConnectionTo<Client>, session_id: &str) {
    let _ = cx.send_notification(SessionNotification::new(
        SessionId::new(session_id.to_string()),
        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
            options::available_commands(),
        )),
    ));
}

/// `session/delete` has no `cwd`. If the client did not list or load the
/// session first, look through the per-workspace session folders under the
/// product home. Custom absolute history dirs are not covered; those clients
/// must list first.
fn find_session_workspace(session_id: &str) -> Option<PathBuf> {
    let home = nca_common::config::nca_product_home()?;
    let entries = std::fs::read_dir(home.join("workspaces")).ok()?;
    for entry in entries.flatten() {
        let path = entry
            .path()
            .join("sessions")
            .join(format!("{session_id}.json"));
        let Ok(json) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(state) = serde_json::from_str::<nca_common::session::SessionState>(&json) else {
            continue;
        };
        return Some(state.meta.workspace);
    }
    None
}

fn new_session_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "acp-{}-{}-{}",
        chrono::Utc::now().timestamp_micros(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_error(stop_reason: Option<StopReason>) -> Result<StopReason, TurnError> {
        Err(TurnError {
            message: "boom".to_string(),
            stop_reason,
        })
    }

    #[test]
    fn turn_outcome_maps_stop_reasons_and_errors() {
        assert_eq!(
            turn_outcome_for(&Ok(StopReason::EndTurn)),
            SessionStatus::Completed
        );
        assert_eq!(
            turn_outcome_for(&Ok(StopReason::MaxTokens)),
            SessionStatus::Completed
        );
        assert_eq!(
            turn_outcome_for(&Ok(StopReason::Cancelled)),
            SessionStatus::Cancelled
        );
        assert_eq!(
            turn_outcome_for(&turn_error(Some(StopReason::Cancelled))),
            SessionStatus::Cancelled
        );
        assert_eq!(turn_outcome_for(&turn_error(None)), SessionStatus::Error);
    }
}
