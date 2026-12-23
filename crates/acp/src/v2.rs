//! ACP v2 server. Negotiated separately from v1 so a v2 client stays on v2.

use crate::options;
use crate::server::AcpServer;
use crate::session::write_image;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v2::{
    AgentCapabilities, CancelSessionNotification, CloseSessionRequest, CloseSessionResponse,
    ContentBlock, ContentChunk, DeleteSessionRequest, DeleteSessionResponse, ForkSessionRequest,
    ForkSessionResponse, IdleStateUpdate, Implementation, InitializeRequest, InitializeResponse,
    ListSessionsRequest, ListSessionsResponse, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, PromptCapabilities, PromptImageCapabilities,
    PromptRequest, PromptResponse, ReplayFrom, RequestPermissionOutcome, RequestPermissionRequest,
    ResumeSessionRequest, ResumeSessionResponse, RunningStateUpdate, SessionCapabilities,
    SessionConfigOption, SessionDeleteCapabilities, SessionForkCapabilities, SessionId,
    SessionInfo, SessionUpdate, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
    StateUpdate, StopReason, ToolCallStatus, ToolCallUpdate, UpdateSessionNotification,
};
use agent_client_protocol::{Agent, Client, Error, Responder, V2ConnectionTo};
use nca_common::config::{NcaConfig, PermissionMode};
use nca_common::event::{AgentEvent, EventEnvelope};
use nca_common::message::ImageAttachment;
use nca_common::tool::ToolCall;
use nca_core::approval::{ApprovalHandler, ApprovalVerdict, suggest_allow_pattern};
use nca_runtime::session_store::SessionStore;
use nca_runtime::supervisor::{Supervisor, SupervisorConfig};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Mutex;

pub fn agent(server: Arc<AcpServer>) -> impl agent_client_protocol::ConnectTo<Client> {
    let v2 = Arc::new(V2Server {
        inner: server,
        sessions: Mutex::new(HashMap::new()),
        next_message: AtomicU64::new(1),
    });

    let s = v2.clone();
    Agent
        .v2()
        .name("nca")
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            _cx| { s.initialize(request, responder).await }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            cx: V2ConnectionTo<Client>| {
                    s.new_session(request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: PromptRequest,
                            responder: Responder<PromptResponse>,
                            cx: V2ConnectionTo<Client>| {
                    s.prompt(request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: ListSessionsRequest,
                            responder: Responder<ListSessionsResponse>,
                            _cx| { s.list_sessions(request, responder).await }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: ResumeSessionRequest,
                            responder: Responder<ResumeSessionResponse>,
                            cx: V2ConnectionTo<Client>| {
                    s.resume(request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: CloseSessionRequest,
                            responder: Responder<CloseSessionResponse>,
                            _cx| { s.close(request, responder).await }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: DeleteSessionRequest,
                            responder: Responder<DeleteSessionResponse>,
                            _cx| { s.delete(request, responder).await }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: ForkSessionRequest,
                            responder: Responder<ForkSessionResponse>,
                            cx: V2ConnectionTo<Client>| {
                    s.fork(request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: SetSessionConfigOptionRequest,
                            responder: Responder<SetSessionConfigOptionResponse>,
                            _cx| { s.set_config_option(request, responder).await }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let s = s.clone();
                async move |request: crate::steer::SteerRequest,
                            responder: Responder<crate::steer::SteerResponse>,
                            cx: V2ConnectionTo<Client>| {
                    s.steer(request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let s = s.clone();
                async move |notification: CancelSessionNotification, _cx| {
                    s.cancel(notification).await
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
}

struct V2Server {
    inner: Arc<AcpServer>,
    sessions: Mutex<HashMap<String, Arc<V2Slot>>>,
    next_message: AtomicU64,
}

struct V2Slot {
    id: String,
    cwd: PathBuf,
    config: Mutex<NcaConfig>,
    supervisor: Mutex<Option<Supervisor>>,
    busy: AtomicBool,
    active: AtomicBool,
    /// Approval cancel flag and the agent's cancel handle. Kept outside the
    /// supervisor mutex so cancel/close can interrupt a turn that holds it.
    cancel: std::sync::Mutex<Option<CancelFlags>>,
    steer: Mutex<Option<Arc<std::sync::Mutex<Vec<String>>>>>,
    events: Mutex<Option<tokio::sync::mpsc::Receiver<AgentEvent>>>,
    event_id: AtomicU64,
    model_catalog: Mutex<Vec<String>>,
    safe: bool,
    thought_id: Mutex<String>,
    answer_id: Mutex<String>,
    cx: V2ConnectionTo<Client>,
}

struct CancelFlags {
    approval: Arc<AtomicBool>,
    agent: Arc<AtomicBool>,
}

impl V2Server {
    async fn initialize(
        &self,
        request: InitializeRequest,
        responder: Responder<InitializeResponse>,
    ) -> Result<(), Error> {
        let _ = request;
        let capabilities = AgentCapabilities::new().session(
            SessionCapabilities::new()
                .prompt(
                    PromptCapabilities::new()
                        .image(PromptImageCapabilities::new())
                        .embedded_context(
                            agent_client_protocol::schema::v2::PromptEmbeddedContextCapabilities::new(),
                        ),
                )
                .delete(SessionDeleteCapabilities::new())
                .fork(SessionForkCapabilities::new()),
        );
        let mut meta = serde_json::Map::new();
        meta.insert("steering".into(), serde_json::json!({ "supported": true }));
        responder.respond(
            InitializeResponse::new(
                ProtocolVersion::V2,
                Implementation::new("nca", env!("CARGO_PKG_VERSION")).title("nca"),
            )
            .capabilities(capabilities)
            .meta(meta),
        )
    }

    async fn new_session(
        &self,
        request: NewSessionRequest,
        responder: Responder<NewSessionResponse>,
        cx: V2ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let cwd = request.cwd.0.clone();
        match self.open_new(cwd, cx).await {
            Ok(slot) => {
                let options = slot.config_options().await;
                responder.respond(NewSessionResponse::new(slot.id.clone()).config_options(options))
            }
            Err(message) => responder.respond_with_error(Error::internal_error().data(message)),
        }
    }

    async fn prompt(
        &self,
        request: PromptRequest,
        responder: Responder<PromptResponse>,
        cx: V2ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Some(slot) = self.slot(&request.session_id).await else {
            return responder
                .respond_with_error(Error::session_not_found(request.session_id.0.clone()));
        };
        if !slot.active.load(Ordering::SeqCst) {
            return responder
                .respond_with_error(Error::session_not_found(request.session_id.0.clone()));
        }
        let (text, images) = match convert_prompt(&request.prompt, &slot.cwd).await {
            Ok(value) => value,
            Err(message) => {
                return responder.respond_with_error(Error::invalid_params().data(message));
            }
        };
        if slot.busy.load(Ordering::SeqCst) {
            if !images.is_empty() {
                return responder.respond_with_error(
                    Error::invalid_params().data("images cannot be steered into a running turn"),
                );
            }
            if slot.steer(&text).await {
                let message_id = self.message_id("user");
                return responder.respond(PromptResponse::new(message_id));
            }
            return responder.respond_with_error(Error::internal_error().data("session is busy"));
        }
        if slot
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            if !images.is_empty() {
                return responder.respond_with_error(
                    Error::invalid_params().data("images cannot be steered into a running turn"),
                );
            }
            if slot.steer(&text).await {
                let message_id = self.message_id("user");
                return responder.respond(PromptResponse::new(message_id));
            }
            return responder.respond_with_error(Error::internal_error().data("session is busy"));
        }

        let message_id = self.message_id("user");
        responder.respond(PromptResponse::new(message_id.clone()))?;
        let slot_for_turn = slot.clone();
        let thought_id = self.message_id("thought");
        let answer_id = self.message_id("agent");
        cx.spawn(async move {
            slot_for_turn
                .run_turn(text, images, thought_id, answer_id)
                .await;
            slot_for_turn.busy.store(false, Ordering::SeqCst);
            Ok(())
        })?;
        Ok(())
    }

    async fn list_sessions(
        &self,
        request: ListSessionsRequest,
        responder: Responder<ListSessionsResponse>,
    ) -> Result<(), Error> {
        let cwd = match request.cwd {
            Some(cwd) => cwd.0.clone(),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let store = self.store(&cwd);
        let ids = store.list().await.unwrap_or_default();
        let mut sessions = Vec::new();
        for id in ids {
            let Ok(snapshot) = store.load_snapshot(&id).await else {
                continue;
            };
            sessions.push(SessionInfo::new(snapshot.id, cwd.clone()).title(snapshot.title));
        }
        responder.respond(ListSessionsResponse::new(sessions))
    }

    async fn resume(
        &self,
        request: ResumeSessionRequest,
        responder: Responder<ResumeSessionResponse>,
        cx: V2ConnectionTo<Client>,
    ) -> Result<(), Error> {
        if let Some(cursor) = &request.replay_from
            && !matches!(cursor, ReplayFrom::Start(_))
        {
            return responder
                .respond_with_error(Error::invalid_params().data("unsupported replay cursor"));
        }
        let cwd = request.cwd.0.clone();
        let session_id = request.session_id.0.to_string();
        if let Err(error) = nca_runtime::session_store::validate_session_id(&session_id) {
            return responder.respond_with_error(Error::invalid_params().data(error.to_string()));
        }
        match self.attach(&session_id, cwd, cx.clone(), true).await {
            Ok(slot) => {
                if matches!(request.replay_from, Some(ReplayFrom::Start(_))) {
                    slot.replay_history().await;
                }
                send_update(
                    &cx,
                    &slot.id,
                    SessionUpdate::StateUpdate(StateUpdate::Idle(IdleStateUpdate::new())),
                )?;
                let options = slot.config_options().await;
                responder.respond(ResumeSessionResponse::new().config_options(options))
            }
            Err(message) => responder.respond_with_error(Error::internal_error().data(message)),
        }
    }

    async fn close(
        &self,
        request: CloseSessionRequest,
        responder: Responder<CloseSessionResponse>,
    ) -> Result<(), Error> {
        let session_id = request.session_id.0.to_string();
        if let Err(error) = nca_runtime::session_store::validate_session_id(&session_id) {
            return responder.respond_with_error(Error::invalid_params().data(error.to_string()));
        }
        if let Some(slot) = self.sessions.lock().await.remove(&session_id) {
            slot.close().await;
        }
        responder.respond(CloseSessionResponse::new())
    }

    async fn delete(
        &self,
        request: DeleteSessionRequest,
        responder: Responder<DeleteSessionResponse>,
    ) -> Result<(), Error> {
        let session_id = request.session_id.0.to_string();
        if let Err(error) = nca_runtime::session_store::validate_session_id(&session_id) {
            return responder.respond_with_error(Error::invalid_params().data(error.to_string()));
        }
        if let Some(slot) = self.sessions.lock().await.get(&session_id).cloned()
            && slot.busy.load(Ordering::SeqCst)
        {
            return responder.respond_with_error(
                Error::internal_error().data("cannot delete a session while a prompt is running"),
            );
        }
        let slot = self.sessions.lock().await.remove(&session_id);
        let cwd = match &slot {
            Some(slot) => slot.cwd.clone(),
            None => match crate::server::find_session_workspace(&session_id) {
                Some(cwd) => cwd,
                None => {
                    return responder.respond_with_error(
                        Error::internal_error().data(format!("unknown session `{session_id}`")),
                    );
                }
            },
        };
        if let Some(slot) = slot {
            slot.close().await;
        }
        if let Err(error) = self.store(&cwd).delete(&session_id).await {
            return responder.respond_with_error(Error::internal_error().data(error.to_string()));
        }
        responder.respond(DeleteSessionResponse::new())
    }

    async fn fork(
        &self,
        request: ForkSessionRequest,
        responder: Responder<ForkSessionResponse>,
        cx: V2ConnectionTo<Client>,
    ) -> Result<(), Error> {
        match self.fork_session(&request, cx).await {
            Ok(slot) => {
                let options = slot.config_options().await;
                responder.respond(ForkSessionResponse::new(slot.id.clone()).config_options(options))
            }
            Err(message) => responder.respond_with_error(Error::internal_error().data(message)),
        }
    }

    async fn set_config_option(
        &self,
        request: SetSessionConfigOptionRequest,
        responder: Responder<SetSessionConfigOptionResponse>,
    ) -> Result<(), Error> {
        let Some(slot) = self.slot(&request.session_id).await else {
            return responder
                .respond_with_error(Error::session_not_found(request.session_id.0.clone()));
        };
        let value = match &request.value {
            agent_client_protocol::schema::v2::SessionConfigOptionValue::Id { value } => {
                value.0.to_string()
            }
            _ => {
                return responder
                    .respond_with_error(Error::invalid_params().data("expected a string option"));
            }
        };
        let result = match request.config_id.0.as_ref() {
            "model" => slot.set_model(&value).await,
            "mode" => match options::permission_mode_for(&value) {
                Some(mode) => slot.set_mode(mode).await,
                None => Err(format!("unknown mode `{value}`")),
            },
            other => Err(format!("unknown config option `{other}`")),
        };
        if let Err(message) = result {
            return responder.respond_with_error(Error::internal_error().data(message));
        }
        responder.respond(SetSessionConfigOptionResponse::new(
            slot.config_options().await,
        ))
    }

    async fn steer(
        &self,
        request: crate::steer::SteerRequest,
        responder: Responder<crate::steer::SteerResponse>,
        cx: V2ConnectionTo<Client>,
    ) -> Result<(), Error> {
        let Some(slot) = self.sessions.lock().await.get(&request.session_id).cloned() else {
            return responder.respond(crate::steer::SteerResponse::failed("unknown session"));
        };
        let text = request.prompt_text();
        if text.trim().is_empty() {
            return responder.respond(crate::steer::SteerResponse::failed("empty steering text"));
        }
        if slot.steer(&text).await {
            return responder.respond(crate::steer::SteerResponse::injected());
        }
        if request.idle_requires_prompt() {
            return responder.respond(crate::steer::SteerResponse::prompt_required());
        }
        if slot
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // Lost the race with another prompt. Retry the inject once.
            if slot.steer(&text).await {
                return responder.respond(crate::steer::SteerResponse::injected());
            }
            return responder.respond(crate::steer::SteerResponse::failed("session is busy"));
        }
        let thought_id = self.message_id("thought");
        let answer_id = self.message_id("agent");
        let slot_for_turn = slot.clone();
        cx.spawn(async move {
            slot_for_turn
                .run_turn(text, Vec::new(), thought_id, answer_id)
                .await;
            slot_for_turn.busy.store(false, Ordering::SeqCst);
            Ok(())
        })?;
        responder.respond(crate::steer::SteerResponse::started())
    }

    async fn cancel(&self, notification: CancelSessionNotification) -> Result<(), Error> {
        if let Some(slot) = self.slot(&notification.session_id).await {
            slot.cancel();
        }
        Ok(())
    }

    async fn open_new(
        &self,
        cwd: PathBuf,
        cx: V2ConnectionTo<Client>,
    ) -> Result<Arc<V2Slot>, String> {
        let cwd = cwd
            .canonicalize()
            .map_err(|e| format!("invalid workspace path {}: {e}", cwd.display()))?;
        let id = format!(
            "acp-{}-{}-{}",
            chrono::Utc::now().timestamp_micros(),
            std::process::id(),
            self.next_message.fetch_add(1, Ordering::Relaxed)
        );
        let config = self.inner.config_for_workspace(&cwd);
        let slot = Arc::new(V2Slot {
            id: id.clone(),
            cwd,
            config: Mutex::new(config),
            supervisor: Mutex::new(None),
            busy: AtomicBool::new(false),
            active: AtomicBool::new(true),
            cancel: std::sync::Mutex::new(None),
            steer: Mutex::new(None),
            events: Mutex::new(None),
            event_id: AtomicU64::new(0),
            model_catalog: Mutex::new(Vec::new()),
            safe: self.inner.safe_mode(),
            thought_id: Mutex::new(String::new()),
            answer_id: Mutex::new(String::new()),
            cx,
        });
        slot.load_model_catalog().await;
        slot.ensure_supervisor(false).await?;
        self.sessions.lock().await.insert(id, slot.clone());
        Ok(slot)
    }

    async fn attach(
        &self,
        session_id: &str,
        cwd: PathBuf,
        cx: V2ConnectionTo<Client>,
        resume: bool,
    ) -> Result<Arc<V2Slot>, String> {
        let cwd = cwd
            .canonicalize()
            .map_err(|e| format!("invalid workspace path {}: {e}", cwd.display()))?;
        nca_runtime::session_store::validate_session_id(session_id)
            .map_err(|error| error.to_string())?;
        if let Some(existing) = self.sessions.lock().await.get(session_id).cloned() {
            existing.active.store(true, Ordering::SeqCst);
            existing.ensure_supervisor(true).await?;
            return Ok(existing);
        }
        let store = self.store(&cwd);
        let state = store
            .load(session_id)
            .await
            .map_err(|e| format!("cannot load session {session_id}: {e}"))?;
        if state
            .meta
            .workspace
            .canonicalize()
            .unwrap_or(state.meta.workspace.clone())
            != cwd
        {
            return Err("session belongs to a different workspace".into());
        }
        let config = self.inner.config_for_workspace(&cwd);
        let slot = Arc::new(V2Slot {
            id: session_id.to_string(),
            cwd,
            config: Mutex::new(config),
            supervisor: Mutex::new(None),
            busy: AtomicBool::new(false),
            active: AtomicBool::new(true),
            cancel: std::sync::Mutex::new(None),
            steer: Mutex::new(None),
            events: Mutex::new(None),
            event_id: AtomicU64::new(0),
            model_catalog: Mutex::new(Vec::new()),
            safe: self.inner.safe_mode(),
            thought_id: Mutex::new(String::new()),
            answer_id: Mutex::new(String::new()),
            cx,
        });
        slot.load_model_catalog().await;
        slot.ensure_supervisor(resume).await?;
        slot.restore_event_id().await;
        self.sessions
            .lock()
            .await
            .insert(session_id.to_string(), slot.clone());
        Ok(slot)
    }

    async fn fork_session(
        &self,
        request: &ForkSessionRequest,
        cx: V2ConnectionTo<Client>,
    ) -> Result<Arc<V2Slot>, String> {
        let cwd = request
            .cwd
            .0
            .clone()
            .canonicalize()
            .map_err(|e| e.to_string())?;
        let source_id = request.session_id.0.to_string();
        nca_runtime::session_store::validate_session_id(&source_id)
            .map_err(|error| error.to_string())?;
        if let Some(source) = self.sessions.lock().await.get(&source_id).cloned() {
            if source.busy.load(Ordering::SeqCst) {
                return Err("cannot fork a session while a prompt is running".into());
            }
            let guard = source.supervisor.lock().await;
            if let Some(sup) = guard.as_ref() {
                sup.save().await?;
            }
        }
        let store = self.store(&cwd);
        let mut state = store
            .load(&source_id)
            .await
            .map_err(|e| format!("cannot load session {source_id}: {e}"))?;
        let session_workspace = state
            .meta
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| state.meta.workspace.clone());
        if session_workspace != cwd {
            return Err(format!(
                "session {source_id} belongs to {}, not {}",
                state.meta.workspace.display(),
                cwd.display()
            ));
        }
        let new_id = format!(
            "acp-{}-{}-{}",
            chrono::Utc::now().timestamp_micros(),
            std::process::id(),
            self.next_message.fetch_add(1, Ordering::Relaxed)
        );
        state.meta.id = new_id.clone();
        state.meta.parent_session_id = Some(source_id.clone());
        state.meta.child_session_ids.clear();
        state.meta.created_at = chrono::Utc::now();
        state.meta.updated_at = state.meta.created_at;
        store
            .save(&state)
            .await
            .map_err(|e| format!("cannot save forked session: {e}"))?;
        let source_log = store
            .sessions_dir()
            .join(format!("{source_id}.events.jsonl"));
        let dest_log = store.sessions_dir().join(format!("{new_id}.events.jsonl"));
        if source_log.exists() {
            tokio::fs::copy(&source_log, &dest_log)
                .await
                .map_err(|e| e.to_string())?;
        }
        self.attach(&new_id, cwd, cx, true).await
    }

    async fn slot(&self, id: &SessionId) -> Option<Arc<V2Slot>> {
        self.sessions.lock().await.get(id.0.as_ref()).cloned()
    }

    fn store(&self, cwd: &Path) -> SessionStore {
        let config = self.inner.config_for_workspace(cwd);
        SessionStore::new(nca_common::config::resolve_sessions_dir(&config, cwd))
    }

    fn message_id(&self, kind: &str) -> String {
        format!(
            "{kind}-{}",
            self.next_message.fetch_add(1, Ordering::Relaxed)
        )
    }
}

impl V2Slot {
    async fn load_model_catalog(&self) {
        let config = self.config.lock().await.clone();
        let saved = nca_runtime::model_limits_api::cached_provider_model_ids(&config);
        if !saved.is_empty() {
            *self.model_catalog.lock().await = saved;
            return;
        }
        let fetch = nca_runtime::model_limits_api::fetch_provider_model_ids(&config);
        if let Ok(ids) = tokio::time::timeout(std::time::Duration::from_millis(800), fetch).await
            && !ids.is_empty()
        {
            *self.model_catalog.lock().await = ids;
        }
    }

    async fn restore_event_id(&self) {
        let config = self.config.lock().await.clone();
        let path = nca_common::config::resolve_sessions_dir(&config, &self.cwd)
            .join(format!("{}.events.jsonl", self.id));
        let Ok(text) = tokio::fs::read_to_string(path).await else {
            return;
        };
        let last = text
            .lines()
            .filter_map(|line| serde_json::from_str::<EventEnvelope>(line).ok())
            .map(|envelope| envelope.id)
            .max()
            .unwrap_or(0);
        self.event_id.store(last, Ordering::SeqCst);
    }

    async fn config_options(&self) -> Vec<SessionConfigOption> {
        let config = self.config.lock().await.clone();
        let model = config.provider.active_model().to_string();
        let mode = config.permissions.mode;
        let catalog = self.model_catalog.lock().await.clone();
        let v1 = options::config_options(&config, &model, mode, &catalog);
        let value = serde_json::to_value(v1).unwrap_or_default();
        let mut mapped = Vec::new();
        if let Some(items) = value.as_array() {
            for item in items {
                let mut item = item.clone();
                if let Some(object) = item.as_object_mut()
                    && let Some(id) = object.remove("id")
                {
                    object.insert("configId".into(), id);
                }
                if let Ok(option) = serde_json::from_value(item) {
                    mapped.push(option);
                }
            }
        }
        mapped
    }

    async fn set_model(&self, model: &str) -> Result<(), String> {
        let updated = {
            let config = self.config.lock().await;
            let mut candidate = config.clone();
            candidate.apply_model_override(model);
            candidate
        };
        let mut guard = self.supervisor.lock().await;
        if let Some(sup) = guard.as_mut() {
            sup.apply_nca_config(updated.clone())
                .map_err(|e| e.to_string())?;
        }
        *self.config.lock().await = updated;
        Ok(())
    }

    async fn set_mode(&self, mode: PermissionMode) -> Result<(), String> {
        self.config.lock().await.permissions.mode = mode;
        if let Some(sup) = self.supervisor.lock().await.as_mut() {
            sup.set_permission_mode(mode);
        }
        Ok(())
    }

    async fn steer(&self, text: &str) -> bool {
        if !self.busy.load(Ordering::SeqCst) {
            return false;
        }
        let Some(queue) = self.steer.lock().await.clone() else {
            return false;
        };
        queue
            .lock()
            .map(|mut queue| {
                queue.push(text.to_string());
                true
            })
            .unwrap_or(false)
    }

    fn cancel(&self) {
        if let Ok(guard) = self.cancel.lock()
            && let Some(flags) = guard.as_ref()
        {
            flags.approval.store(true, Ordering::SeqCst);
            flags.agent.store(true, Ordering::SeqCst);
        }
    }

    fn reset_cancel(&self) {
        if let Ok(guard) = self.cancel.lock()
            && let Some(flags) = guard.as_ref()
        {
            flags.approval.store(false, Ordering::SeqCst);
            flags.agent.store(false, Ordering::SeqCst);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .lock()
            .ok()
            .and_then(|guard| {
                guard.as_ref().map(|flags| {
                    flags.approval.load(Ordering::SeqCst) || flags.agent.load(Ordering::SeqCst)
                })
            })
            .unwrap_or(false)
    }

    async fn close(&self) {
        self.active.store(false, Ordering::SeqCst);
        self.cancel();
        for _ in 0..50 {
            if !self.busy.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        if let Some(sup) = self.supervisor.lock().await.as_ref() {
            let _ = sup.save().await;
        }
        *self.supervisor.lock().await = None;
    }

    async fn ensure_supervisor(&self, resume: bool) -> Result<(), String> {
        if self.supervisor.lock().await.is_some() {
            return Ok(());
        }
        let config = self.config.lock().await.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let handler = V2Approval {
            session_id: SessionId::new(self.id.clone()),
            cx: self.cx.clone(),
            cancel: cancel.clone(),
        };
        let mut sup = if resume {
            Supervisor::resume_with_ipc(
                config,
                &self.cwd,
                self.safe,
                true,
                &self.id,
                Some(Arc::new(handler)),
                false,
            )
            .await
            .map_err(|e| e.to_string())?
        } else {
            Supervisor::create(SupervisorConfig {
                config,
                workspace_root: self.cwd.clone(),
                state_root: None,
                safe_mode: self.safe,
                interactive_approvals: true,
                session_id: Some(self.id.clone()),
                approval_handler: Some(Arc::new(handler)),
                orchestration_context: None,
                enable_ipc: false,
            })
            .await
            .map_err(|e| e.to_string())?
        };
        if let Ok(mut guard) = self.cancel.lock() {
            *guard = Some(CancelFlags {
                approval: cancel,
                agent: sup.cancel_handle(),
            });
        }
        *self.steer.lock().await = Some(sup.steer_queue());
        let mut handle = sup.take_handle();
        *self.events.lock().await = handle.take_event_rx();
        *self.supervisor.lock().await = Some(sup);
        Ok(())
    }

    async fn run_turn(
        &self,
        prompt: String,
        images: Vec<ImageAttachment>,
        thought_id: String,
        answer_id: String,
    ) {
        let _ = send_update(
            &self.cx,
            &self.id,
            SessionUpdate::StateUpdate(StateUpdate::Running(RunningStateUpdate::new())),
        );
        if let Err(message) = self.ensure_supervisor(true).await {
            tracing::warn!("v2 supervisor: {message}");
            let _ = send_update(
                &self.cx,
                &self.id,
                SessionUpdate::StateUpdate(StateUpdate::Idle(
                    IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                )),
            );
            return;
        }
        *self.thought_id.lock().await = thought_id;
        *self.answer_id.lock().await = answer_id;
        self.reset_cancel();
        let result = {
            let mut guard = self.supervisor.lock().await;
            let Some(sup) = guard.as_mut() else {
                return;
            };
            let turn = sup.run_turn_with_images(&prompt, &images);
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    result = &mut turn => break result,
                    () = tokio::time::sleep(std::time::Duration::from_millis(8)) => {
                        self.drain_events().await;
                    }
                }
            }
        };
        self.drain_events().await;
        let cancelled = self.is_cancelled();
        let stop = if cancelled
            || result
                .as_ref()
                .err()
                .is_some_and(|e| e.to_string().contains("cancelled"))
        {
            StopReason::Cancelled
        } else {
            StopReason::EndTurn
        };
        let _ = send_update(
            &self.cx,
            &self.id,
            SessionUpdate::StateUpdate(StateUpdate::Idle(IdleStateUpdate::new().stop_reason(stop))),
        );
    }

    async fn drain_events(&self) {
        let thought_id = self.thought_id.lock().await.clone();
        let answer_id = self.answer_id.lock().await.clone();
        let mut events = self.events.lock().await;
        let Some(rx) = events.as_mut() else {
            return;
        };
        while let Ok(event) = rx.try_recv() {
            self.persist_event(&event).await;
            match event {
                AgentEvent::ReasoningStreamed { delta } => {
                    let _ = send_update(
                        &self.cx,
                        &self.id,
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            ContentBlock::from(delta),
                            thought_id.clone(),
                        )),
                    );
                }
                AgentEvent::TokensStreamed { delta } => {
                    let _ = send_update(
                        &self.cx,
                        &self.id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            ContentBlock::from(delta),
                            answer_id.clone(),
                        )),
                    );
                }
                AgentEvent::ToolCallStarted {
                    call_id,
                    tool,
                    input,
                } => {
                    let update = ToolCallUpdate::new(call_id)
                        .name(tool.clone())
                        .title(crate::translate::tool_title(&tool, &input))
                        .status(ToolCallStatus::InProgress);
                    let _ = send_update(&self.cx, &self.id, SessionUpdate::ToolCallUpdate(update));
                }
                AgentEvent::ToolCallCompleted { call_id, output } => {
                    let status = if output.success {
                        ToolCallStatus::Completed
                    } else {
                        ToolCallStatus::Failed
                    };
                    let _ = send_update(
                        &self.cx,
                        &self.id,
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(call_id).status(status)),
                    );
                }
                _ => {}
            }
        }
    }

    async fn persist_event(&self, event: &AgentEvent) {
        let id = self.event_id.fetch_add(1, Ordering::SeqCst) + 1;
        let envelope = EventEnvelope::new(id, event.clone());
        let Ok(line) = serde_json::to_string(&envelope) else {
            return;
        };
        let config = self.config.lock().await.clone();
        let dir = nca_common::config::resolve_sessions_dir(&config, &self.cwd);
        let path = dir.join(format!("{}.events.jsonl", self.id));
        if tokio::fs::create_dir_all(&dir).await.is_err() {
            return;
        }
        use tokio::io::AsyncWriteExt;
        if let Ok(mut file) = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
        {
            let _ = file.write_all(format!("{line}\n").as_bytes()).await;
        }
    }

    async fn replay_history(&self) {
        let config = self.config.lock().await.clone();
        let path = nca_common::config::resolve_sessions_dir(&config, &self.cwd)
            .join(format!("{}.events.jsonl", self.id));
        let Ok(text) = tokio::fs::read_to_string(path).await else {
            return;
        };
        let mut thought_id = String::new();
        let mut answer_id = String::new();
        let mut message_seq = 0u64;
        for line in text.lines() {
            let Ok(envelope) = serde_json::from_str::<EventEnvelope>(line) else {
                continue;
            };
            match envelope.event {
                AgentEvent::MessageReceived { role, content } if role == "user" => {
                    message_seq += 1;
                    let user_id = format!("replay-user-{message_seq}");
                    let _ = send_update(
                        &self.cx,
                        &self.id,
                        SessionUpdate::UserMessageChunk(ContentChunk::new(
                            ContentBlock::from(content),
                            user_id,
                        )),
                    );
                }
                AgentEvent::TokensStreamed { delta } => {
                    if answer_id.is_empty() {
                        message_seq += 1;
                        answer_id = format!("replay-agent-{message_seq}");
                    }
                    let _ = send_update(
                        &self.cx,
                        &self.id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            ContentBlock::from(delta),
                            answer_id.clone(),
                        )),
                    );
                }
                AgentEvent::ReasoningStreamed { delta } => {
                    if thought_id.is_empty() {
                        message_seq += 1;
                        thought_id = format!("replay-thought-{message_seq}");
                    }
                    let _ = send_update(
                        &self.cx,
                        &self.id,
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            ContentBlock::from(delta),
                            thought_id.clone(),
                        )),
                    );
                }
                AgentEvent::MessageReceived { role, .. } if role == "assistant" => {
                    answer_id.clear();
                    thought_id.clear();
                }
                _ => {}
            }
        }
    }
}

struct V2Approval {
    session_id: SessionId,
    cx: V2ConnectionTo<Client>,
    cancel: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl ApprovalHandler for V2Approval {
    async fn resolve(&self, call: &ToolCall, description: &str) -> ApprovalVerdict {
        if self.cancel.load(Ordering::SeqCst) {
            return ApprovalVerdict::Denied;
        }
        let pattern = suggest_allow_pattern(&call.name, &call.input);
        let title = if description.trim().is_empty() {
            crate::translate::tool_title(&call.name, &call.input)
        } else {
            description.to_string()
        };
        let options = vec![
            PermissionOption::new("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
            PermissionOption::new(
                "allow_always",
                "Allow for this session",
                PermissionOptionKind::AllowAlways,
            ),
            PermissionOption::new("reject_once", "Reject", PermissionOptionKind::RejectOnce),
            PermissionOption::new(
                "reject_always",
                "Reject for this session",
                PermissionOptionKind::RejectAlways,
            ),
        ];
        let request = RequestPermissionRequest::new(self.session_id.clone(), title, options);
        let response = match self.cx.send_request(request).block_task().await {
            Ok(response) => response,
            Err(_) => return ApprovalVerdict::Denied,
        };
        match response.outcome {
            RequestPermissionOutcome::Selected(selected) => match selected.option_id.0.as_ref() {
                "allow_once" => ApprovalVerdict::Approved,
                "allow_always" => ApprovalVerdict::AllowPattern(pattern),
                _ => ApprovalVerdict::Denied,
            },
            _ => ApprovalVerdict::Denied,
        }
    }
}

async fn convert_prompt(
    blocks: &[ContentBlock],
    cwd: &Path,
) -> Result<(String, Vec<ImageAttachment>), String> {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(content) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&content.text);
            }
            ContentBlock::Image(image) => {
                let attachment = write_image(&image.data, image.mime_type.as_ref(), cwd)
                    .await
                    .map_err(|e| e.message)?;
                images.push(attachment);
            }
            ContentBlock::ResourceLink(link) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&link.uri);
            }
            _ => {}
        }
    }
    if text.trim().is_empty() && !images.is_empty() {
        text.push_str("Analyze the attached image.");
    }
    Ok((text, images))
}

fn send_update(
    cx: &V2ConnectionTo<Client>,
    session_id: &str,
    update: SessionUpdate,
) -> Result<(), Error> {
    cx.send_notification(UpdateSessionNotification::new(
        SessionId::new(session_id.to_string()),
        update,
    ))
}
