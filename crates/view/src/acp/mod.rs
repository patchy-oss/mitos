//! Headless ACP agent sessions, prompt lifecycle, and reverse-request state.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use acp::{
    AgentCapabilities, AgentId, AvailableCommand, CancelNotificationParams, ClientCapabilities,
    ClientEvent, ContentBlock, FsCapabilities, Implementation, InitializeParams, NewSessionParams,
    PermissionOption, PermissionOutcome, PermissionToolCall, PlanEntry, PromptParams, RequestId,
    RequestPermissionResult, SessionModeState, SessionModelState, SetModeParams, StopReason,
    ToolCallLocation, ToolCallStatus, PROTOCOL_VERSION,
};
use ai_review::Provenance;
use anyhow::{bail, ensure, Result};
use event::{TaskController, TaskHandle};
use futures_util::stream::SelectAll;
use slotmap::SlotMap;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_stream::wrappers::UnboundedReceiverStream;
use workspace::trust::TrustQuery;

use crate::Editor;

mod reverse_requests;
mod terminal;

use reverse_requests::ReverseRequests;
use terminal::TerminalManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PermissionRequestId(pub u64);

#[derive(Debug, Clone)]
pub struct PermissionPrompt {
    pub id: PermissionRequestId,
    pub agent_id: AgentId,
    pub session_id: String,
    pub tool_call: PermissionToolCall,
    pub options: Vec<PermissionOption>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptItem {
    UserPrompt(String),
    AgentMessage(String),
    AgentThought(String),
    ToolCall {
        id: String,
        title: String,
        kind: Option<String>,
        status: Option<ToolCallStatus>,
        locations: Vec<ToolCallLocation>,
    },
    Plan(Vec<PlanEntry>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Initializing,
    Ready,
    RunningTurn,
    Closed,
}

#[derive(Debug, Clone)]
pub struct AcpSessionSummary {
    pub id: AgentId,
    pub agent_name: String,
    pub status: AgentStatus,
    pub acp_session_id: Option<String>,
    pub current_mode: Option<String>,
    pub last_stop_reason: Option<StopReason>,
    pub last_error: Option<String>,
}

pub(crate) struct PendingPermission {
    pub(crate) agent_id: AgentId,
    pub(crate) rpc_id: RequestId,
    pub(crate) _cancel: TaskHandle,
}

struct ActiveTurn {
    turn_id: u64,
    _task: TaskController,
}

pub struct AgentSession {
    pub(crate) client: Arc<acp::Client>,
    pub agent_name: String,
    pub workspace_root: PathBuf,
    pub status: AgentStatus,
    pub acp_session_id: Option<String>,
    pub capabilities: AgentCapabilities,
    pub modes: Option<SessionModeState>,
    pub models: Option<SessionModelState>,
    pub available_commands: Vec<AvailableCommand>,
    pub transcript: Vec<TranscriptItem>,
    pub last_stop_reason: Option<StopReason>,
    pub last_error: Option<String>,
    active_turn: Option<ActiveTurn>,
    init_task: Option<TaskController>,
    pub(crate) reverse_requests: ReverseRequests,
    pub(crate) terminals: TerminalManager,
}

#[derive(Default)]
pub struct AcpState {
    pub(crate) sessions: SlotMap<AgentId, AgentSession>,
    pub(crate) active: Option<AgentId>,
    pub(crate) incoming: SelectAll<UnboundedReceiverStream<(AgentId, ClientEvent)>>,
    next_permission_id: u64,
    pub(crate) pending_permissions: HashMap<PermissionRequestId, PendingPermission>,
    next_turn_id: u64,
}

impl AcpState {
    pub(crate) fn alloc_permission_id(&mut self) -> PermissionRequestId {
        self.next_permission_id += 1;
        PermissionRequestId(self.next_permission_id)
    }

    pub(crate) fn alloc_turn_id(&mut self) -> u64 {
        self.next_turn_id += 1;
        self.next_turn_id
    }
}

#[derive(Debug, Clone)]
pub struct AcpAttachOptions {
    pub advertise_fs: bool,
    pub advertise_terminal: bool,
    pub default_mode: Option<String>,
}

impl Default for AcpAttachOptions {
    fn default() -> Self {
        Self {
            advertise_fs: true,
            advertise_terminal: true,
            default_mode: None,
        }
    }
}

impl Editor {
    /// Spawn a configured ACP agent from `[editor.acp.agents.<name>]`, checking
    /// [`TrustQuery::Agent`] before launching external processes.
    pub fn start_acp_agent(&mut self, name: Option<&str>) -> Result<AgentId> {
        let conf = self.config();
        let name = name
            .map(str::to_owned)
            .or_else(|| conf.acp.default_agent.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("No ACP agent specified and no default-agent configured")
            })?;
        let agent_cfg = conf
            .acp
            .agents
            .get(&name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown ACP agent profile `{name}`"))?;
        ensure!(
            !agent_cfg.command.trim().is_empty(),
            "ACP agent `{name}` has an empty command"
        );
        let workspace_root = self.workspace().root().to_owned();
        ensure!(
            self.workspace_trust
                .query(&workspace_root, TrustQuery::Agent)
                .is_trusted(),
            "Workspace {} is not trusted to run ACP agents; run :workspace-trust first",
            workspace_root.display()
        );
        let options = AcpAttachOptions {
            advertise_fs: agent_cfg.advertise_fs,
            advertise_terminal: agent_cfg.advertise_terminal,
            default_mode: agent_cfg.default_mode.clone(),
        };
        drop(conf);

        let child = acp::Client::spawn_process(
            &agent_cfg.command,
            &agent_cfg.args,
            &agent_cfg.env,
            &workspace_root,
        )?;
        Ok(self.attach_acp_client(name, workspace_root, options, |id| {
            acp::Client::from_child(id, child).expect("piped stdio channels are present")
        }))
    }

    /// Attach a client created from any async streams (including test duplex transports)
    /// and kick off `initialize` → `session/new` asynchronously.
    pub fn attach_acp_client(
        &mut self,
        name: String,
        workspace_root: PathBuf,
        options: AcpAttachOptions,
        factory: impl FnOnce(AgentId) -> (acp::Client, UnboundedReceiver<(AgentId, ClientEvent)>),
    ) -> AgentId {
        let mut rx_slot = None;
        let id = self.acp.sessions.insert_with_key(|id| {
            let (client, rx) = factory(id);
            rx_slot = Some(rx);
            AgentSession {
                client: Arc::new(client),
                agent_name: name,
                workspace_root: workspace_root.clone(),
                status: AgentStatus::Initializing,
                acp_session_id: None,
                capabilities: AgentCapabilities::default(),
                modes: None,
                models: None,
                available_commands: Vec::new(),
                transcript: Vec::new(),
                last_stop_reason: None,
                last_error: None,
                active_turn: None,
                init_task: None,
                reverse_requests: ReverseRequests::default(),
                terminals: TerminalManager::default(),
            }
        });
        if let Some(rx) = rx_slot {
            self.acp.incoming.push(UnboundedReceiverStream::new(rx));
        }
        self.acp.active = Some(id);
        self.begin_acp_handshake(id, workspace_root, options);
        id
    }

    fn begin_acp_handshake(
        &mut self,
        id: AgentId,
        workspace_root: PathBuf,
        options: AcpAttachOptions,
    ) {
        let Some(session) = self.acp.sessions.get_mut(id) else {
            return;
        };
        let mut controller = TaskController::new();
        let handle = controller.restart();
        let client = session.client.clone();
        session.init_task = Some(controller);

        let callbacks = self.callback_sender().clone();
        let owner = callbacks.clone();

        tokio::spawn(async move {
            let handshake = async {
                let init = client
                    .initialize(InitializeParams {
                        protocol_version: PROTOCOL_VERSION,
                        client_capabilities: ClientCapabilities {
                            fs: FsCapabilities {
                                read_text_file: options.advertise_fs,
                                write_text_file: options.advertise_fs,
                            },
                            terminal: options.advertise_terminal,
                        },
                        client_info: Some(Implementation {
                            name: "mitos".into(),
                            title: Some("Mitos".into()),
                            version: env!("CARGO_PKG_VERSION").into(),
                        }),
                    })
                    .await?;

                let session = client
                    .new_session(NewSessionParams {
                        cwd: workspace_root,
                        mcp_servers: Vec::new(),
                    })
                    .await?;

                if let Some(mode_id) = options.default_mode {
                    let _ = client
                        .set_mode(SetModeParams {
                            session_id: session.session_id.clone(),
                            mode_id,
                        })
                        .await;
                }

                Ok::<_, acp::Error>((init, session))
            };

            let Some(result) = event::cancelable_future(handshake, &handle).await else {
                return;
            };
            callbacks
                .send(move |editor| {
                    if handle.is_canceled() || !owner.same_destination(editor.callback_sender()) {
                        return;
                    }
                    let Some(session) = editor.acp.sessions.get_mut(id) else {
                        return;
                    };
                    session.init_task = None;
                    match result {
                        Ok((init, created)) => {
                            session.capabilities = init.agent_capabilities;
                            session.acp_session_id = Some(created.session_id);
                            session.modes = created.modes;
                            session.models = created.models;
                            session.status = AgentStatus::Ready;
                        }
                        Err(err) => {
                            session.last_error = Some(err.to_string());
                            session.status = AgentStatus::Closed;
                        }
                    }
                    editor.redraw().request();
                })
                .await;
        });
    }

    /// Submit a user prompt to an initialized ACP session. Captures a pre-turn
    /// Dirty-Delta VCS snapshot before dispatching `session/prompt` and reconciles
    /// indirect shell edits when the turn completes.
    pub fn acp_send_prompt(&mut self, id: AgentId, text: impl Into<String>) -> Result<()> {
        let text = text.into();
        ensure!(!text.trim().is_empty(), "Prompt text cannot be empty");

        let (client, session_id, workspace, agent_name) = {
            let session = self
                .acp
                .sessions
                .get(id)
                .ok_or_else(|| anyhow::anyhow!("Unknown ACP session {id}"))?;
            ensure!(
                session.status == AgentStatus::Ready,
                "ACP session is not ready (status: {:?})",
                session.status
            );
            let session_id = session
                .acp_session_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("ACP session has no active sessionId"))?;
            (
                session.client.clone(),
                session_id,
                session.workspace_root.clone(),
                session.agent_name.clone(),
            )
        };

        let turn_id = self.acp.alloc_turn_id();
        let provenance = Provenance {
            agent_label: agent_name,
            session_id: session_id.clone(),
            turn_id,
            tool_call_id: None,
        };
        self.begin_ai_turn_snapshot(workspace, provenance);

        let mut controller = TaskController::new();
        let handle = controller.restart();
        {
            let session = self.acp.sessions.get_mut(id).unwrap();
            session.status = AgentStatus::RunningTurn;
            session.last_error = None;
            session.transcript.push(TranscriptItem::UserPrompt(text.clone()));
            session.active_turn = Some(ActiveTurn {
                turn_id,
                _task: controller,
            });
        }

        let callbacks = self.callback_sender().clone();
        let owner = callbacks.clone();
        tokio::spawn(async move {
            let fut = client.prompt(PromptParams {
                session_id,
                prompt: vec![ContentBlock::Text { text }],
            });
            let Some(result) = event::cancelable_future(fut, &handle).await else {
                return;
            };
            callbacks
                .send(move |editor| {
                    if handle.is_canceled() || !owner.same_destination(editor.callback_sender()) {
                        return;
                    }
                    if let Some(session) = editor.acp.sessions.get_mut(id) {
                        session.active_turn = None;
                        match result {
                            Ok(res) => {
                                session.last_stop_reason = Some(res.stop_reason);
                                if session.status != AgentStatus::Closed {
                                    session.status = AgentStatus::Ready;
                                }
                            }
                            Err(err) => {
                                session.last_error = Some(err.to_string());
                                if session.status != AgentStatus::Closed {
                                    session.status = AgentStatus::Ready;
                                }
                            }
                        }
                    }
                    editor.reconcile_ai_turn_snapshot(None, true);
                    editor.redraw().request();
                })
                .await;
        });

        self.redraw().request();
        Ok(())
    }

    pub fn acp_cancel_turn(&mut self, id: AgentId) -> Result<()> {
        let session = self
            .acp
            .sessions
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("Unknown ACP session {id}"))?;
        let Some(session_id) = session.acp_session_id.as_deref() else {
            bail!("ACP session has not started");
        };
        if let Some(turn) = session.active_turn.take() {
            let _ = turn.turn_id;
        }
        session.client.cancel(CancelNotificationParams {
            session_id: session_id.to_owned(),
        })?;
        if session.status == AgentStatus::RunningTurn {
            session.status = AgentStatus::Ready;
        }
        self.reconcile_ai_turn_snapshot(None, true);
        self.redraw().request();
        Ok(())
    }

    pub fn acp_set_mode(&mut self, id: AgentId, mode_id: impl Into<String>) -> Result<()> {
        let mode_id = mode_id.into();
        let session = self
            .acp
            .sessions
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("Unknown ACP session {id}"))?;
        let session_id = session
            .acp_session_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("ACP session is not initialized"))?;
        let client = session.client.clone();
        let callbacks = self.callback_sender().clone();
        let owner = callbacks.clone();
        let mode_clone = mode_id.clone();
        tokio::spawn(async move {
            let res = client
                .set_mode(SetModeParams {
                    session_id,
                    mode_id: mode_clone.clone(),
                })
                .await;
            callbacks
                .send(move |editor| {
                    if !owner.same_destination(editor.callback_sender()) {
                        return;
                    }
                    if let Some(session) = editor.acp.sessions.get_mut(id) {
                        match res {
                            Ok(_) => {
                                if let Some(modes) = &mut session.modes {
                                    modes.current_mode_id = mode_clone;
                                }
                            }
                            Err(err) => session.last_error = Some(err.to_string()),
                        }
                    }
                    editor.redraw().request();
                })
                .await;
        });
        Ok(())
    }

    /// Resolve a pending `session/request_permission` prompt delivered via `presentation::Inbox`.
    pub fn resolve_acp_permission(
        &mut self,
        req_id: PermissionRequestId,
        outcome: PermissionOutcome,
    ) -> Result<()> {
        let pending = self
            .acp
            .pending_permissions
            .remove(&req_id)
            .ok_or_else(|| anyhow::anyhow!("Permission request {:?} is no longer pending", req_id))?;
        self.handlers.presentations.with(|p| {
            p.acp_permissions.retain(|item| item.id != req_id);
        });
        if let Some(session) = self.acp.sessions.get_mut(pending.agent_id) {
            session.reverse_requests.finish(&pending.rpc_id);
            let value = serde_json::to_value(RequestPermissionResult { outcome })?;
            session.client.reply(pending.rpc_id, Ok(value))?;
        }
        self.redraw().request();
        Ok(())
    }

    /// Stop an ACP session, cancelling active turns, permission prompts, and managed terminals.
    pub fn stop_acp_agent(&mut self, id: AgentId) -> bool {
        self.cancel_pending_permissions_for(id, true);
        let Some(mut session) = self.acp.sessions.remove(id) else {
            return false;
        };
        session.init_task = None;
        session.active_turn = None;
        session.reverse_requests.cancel_all();
        session.terminals.clear();
        if self.acp.active == Some(id) {
            self.acp.active = self.acp.sessions.keys().next();
        }
        self.ai_review.active_snapshot = None;
        self.redraw().request();
        true
    }

    fn cancel_pending_permissions_for(&mut self, id: AgentId, reply_to_client: bool) {
        let matching: Vec<_> = self
            .acp
            .pending_permissions
            .iter()
            .filter_map(|(&req_id, p)| (p.agent_id == id).then_some(req_id))
            .collect();

        self.handlers.presentations.with(|p| {
            p.acp_permissions.retain(|item| item.agent_id != id);
        });

        for req_id in matching {
            if let Some(pending) = self.acp.pending_permissions.remove(&req_id)
                && reply_to_client
                && let Some(session) = self.acp.sessions.get(id)
                && let Ok(value) = serde_json::to_value(RequestPermissionResult {
                    outcome: PermissionOutcome::Cancelled,
                })
            {
                let _ = session.client.reply(pending.rpc_id, Ok(value));
            }
        }
    }

    pub async fn handle_acp_event(&mut self, id: AgentId, event: ClientEvent) -> bool {
        match event {
            ClientEvent::Notification(notif) => self.handle_acp_notification(id, notif),
            ClientEvent::Request(req) => self.handle_acp_request(id, req),
            ClientEvent::Closed { error } => {
                self.cancel_pending_permissions_for(id, false);
                if let Some(session) = self.acp.sessions.get_mut(id) {
                    session.init_task = None;
                    session.active_turn = None;
                    session.reverse_requests.cancel_all();
                    session.terminals.clear();
                    session.status = AgentStatus::Closed;
                    if let Some(err) = error {
                        session.last_error = Some(err);
                    }
                }
                true
            }
        }
    }

    pub fn acp_sessions(&self) -> Vec<AcpSessionSummary> {
        self.acp
            .sessions
            .iter()
            .map(|(id, session)| AcpSessionSummary {
                id,
                agent_name: session.agent_name.clone(),
                status: session.status,
                acp_session_id: session.acp_session_id.clone(),
                current_mode: session
                    .modes
                    .as_ref()
                    .map(|m| m.current_mode_id.clone()),
                last_stop_reason: session.last_stop_reason.clone(),
                last_error: session.last_error.clone(),
            })
            .collect()
    }

    pub fn acp_session(&self, id: AgentId) -> Option<&AgentSession> {
        self.acp.sessions.get(id)
    }

    pub fn acp_transcript(&self, id: AgentId) -> &[TranscriptItem] {
        self.acp
            .sessions
            .get(id)
            .map_or(&[], |s| s.transcript.as_slice())
    }

    pub fn acp_pending_permissions(&self) -> Vec<PermissionRequestId> {
        self.acp.pending_permissions.keys().copied().collect()
    }

    pub(crate) fn acp_provenance(&self, id: AgentId, tool_call_id: Option<String>) -> Provenance {
        if let Some(session) = self.acp.sessions.get(id) {
            Provenance {
                agent_label: session.agent_name.clone(),
                session_id: session.acp_session_id.clone().unwrap_or_default(),
                turn_id: session.active_turn.as_ref().map_or(0, |t| t.turn_id),
                tool_call_id,
            }
        } else {
            Provenance {
                agent_label: String::new(),
                session_id: String::new(),
                turn_id: 0,
                tool_call_id,
            }
        }
    }
}
