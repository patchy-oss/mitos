//! Reverse-request and `session/update` dispatch for ACP sessions.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use acp::{
    methods, CreateTerminalParams, JsonRpcError, JsonRpcNotification, JsonRpcRequest,
    ReadTextFileParams, ReadTextFileResult, RequestId, RequestPermissionParams, SessionUpdate,
    SessionUpdateParams, TerminalIdParams, ToolCallStatus, WriteTextFileParams,
    WriteTextFileResult, INVALID_PARAMS, METHOD_NOT_FOUND,
};
use ai_review::AttributionKind;
use anyhow::{ensure, Result};
use editor_core::Rope;
use event::{TaskController, TaskHandle};
use serde_json::{json, Value};
use stdx::rope::{RopeExt as _, LINE_TYPE};

use super::{PermissionPrompt, TranscriptItem};
use crate::Editor;

#[derive(Default)]
pub(crate) struct ReverseRequests {
    pending: HashMap<RequestId, TaskController>,
}

impl ReverseRequests {
    pub(crate) fn begin(&mut self, id: RequestId) -> TaskHandle {
        let mut controller = TaskController::new();
        let handle = controller.restart();
        self.pending.insert(id, controller);
        handle
    }

    pub(crate) fn finish(&mut self, id: &RequestId) {
        self.pending.remove(id);
    }

    pub(crate) fn cancel_all(&mut self) {
        self.pending.clear();
    }
}

impl Editor {
    pub(crate) fn handle_acp_notification(
        &mut self,
        id: acp::AgentId,
        notif: JsonRpcNotification,
    ) -> bool {
        if notif.method != methods::SESSION_UPDATE {
            log::debug!("Ignoring unhandled ACP notification {}", notif.method);
            return false;
        }
        let Some(params) = notif.params else {
            return false;
        };
        let Ok(parsed) = serde_json::from_value::<SessionUpdateParams>(params) else {
            log::warn!("Failed to decode ACP session/update params");
            return false;
        };
        let Some(session) = self.acp.sessions.get_mut(id) else {
            return false;
        };
        if session
            .acp_session_id
            .as_deref()
            .is_some_and(|sid| sid != parsed.session_id)
        {
            return false;
        }

        let mut finished_tool_call: Option<String> = None;
        match parsed.update {
            SessionUpdate::AgentMessageChunk { content } => {
                if let Some(text) = content_text(&content) {
                    if let Some(TranscriptItem::AgentMessage(existing)) =
                        session.transcript.last_mut()
                    {
                        existing.push_str(&text);
                    } else {
                        session.transcript.push(TranscriptItem::AgentMessage(text));
                    }
                }
            }
            SessionUpdate::AgentThoughtChunk { content } => {
                if let Some(text) = content_text(&content) {
                    if let Some(TranscriptItem::AgentThought(existing)) =
                        session.transcript.last_mut()
                    {
                        existing.push_str(&text);
                    } else {
                        session.transcript.push(TranscriptItem::AgentThought(text));
                    }
                }
            }
            SessionUpdate::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                locations,
                ..
            } => {
                session.transcript.push(TranscriptItem::ToolCall {
                    id: tool_call_id,
                    title,
                    kind,
                    status,
                    locations,
                });
            }
            SessionUpdate::ToolCallUpdate {
                tool_call_id,
                title,
                kind,
                status,
                locations,
                ..
            } => {
                if let Some(TranscriptItem::ToolCall {
                    title: cur_title,
                    kind: cur_kind,
                    status: cur_status,
                    locations: cur_locs,
                    ..
                }) = session.transcript.iter_mut().rev().find(|item| {
                    matches!(item, TranscriptItem::ToolCall { id: tid, .. } if tid == &tool_call_id)
                }) {
                    if let Some(t) = title {
                        *cur_title = t;
                    }
                    if let Some(k) = kind {
                        *cur_kind = Some(k);
                    }
                    if let Some(s) = status {
                        *cur_status = Some(s);
                    }
                    if let Some(l) = locations {
                        *cur_locs = l;
                    }
                }
                if matches!(
                    status,
                    Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
                ) {
                    finished_tool_call = Some(tool_call_id);
                }
            }
            SessionUpdate::Plan { entries } => {
                session.transcript.push(TranscriptItem::Plan(entries));
            }
            SessionUpdate::AvailableCommandsUpdate { available_commands } => {
                session.available_commands = available_commands;
            }
            SessionUpdate::CurrentModeUpdate { current_mode_id } => {
                if let Some(modes) = &mut session.modes {
                    modes.current_mode_id = current_mode_id;
                }
            }
            SessionUpdate::Unknown(_) => {}
        }

        if let Some(tool_call_id) = finished_tool_call {
            self.reconcile_ai_turn_snapshot(Some(tool_call_id), false);
        }
        true
    }

    pub(crate) fn handle_acp_request(
        &mut self,
        id: acp::AgentId,
        req: JsonRpcRequest,
    ) -> bool {
        let Some(session) = self.acp.sessions.get(id) else {
            return false;
        };
        let workspace = session.workspace_root.clone();
        let allow_outside = self.config().acp.allow_outside_workspace;
        let params = req.params.unwrap_or(Value::Null);

        match req.method.as_str() {
            methods::FS_READ_TEXT_FILE => {
                let parsed: RequestReadResult = parse_params(params);
                match parsed {
                    Ok(read_params) => {
                        self.handle_fs_read_text_file(
                            id,
                            req.id,
                            read_params,
                            &workspace,
                            allow_outside,
                        );
                    }
                    Err(err) => self.reply_acp_request(id, req.id, Err(err)),
                }
                false
            }
            methods::FS_WRITE_TEXT_FILE => {
                let parsed: Result<WriteTextFileParams, acp::Error> = parse_params(params);
                match parsed {
                    Ok(write_params) => {
                        self.handle_fs_write_text_file(
                            id,
                            req.id,
                            write_params,
                            &workspace,
                            allow_outside,
                        );
                        true
                    }
                    Err(err) => {
                        self.reply_acp_request(id, req.id, Err(err));
                        false
                    }
                }
            }
            methods::SESSION_REQUEST_PERMISSION => {
                let parsed: Result<RequestPermissionParams, acp::Error> = parse_params(params);
                match parsed {
                    Ok(perm_params) => {
                        let req_id = self.acp.alloc_permission_id();
                        let session = self.acp.sessions.get_mut(id).unwrap();
                        let handle = session.reverse_requests.begin(req.id.clone());
                        self.acp.pending_permissions.insert(
                            req_id,
                            super::PendingPermission {
                                agent_id: id,
                                rpc_id: req.id,
                                _cancel: handle,
                            },
                        );
                        let prompt = PermissionPrompt {
                            id: req_id,
                            agent_id: id,
                            session_id: perm_params.session_id,
                            tool_call: perm_params.tool_call,
                            options: perm_params.options,
                        };
                        self.present(|pending| pending.acp_permissions.push_back(prompt));
                        true
                    }
                    Err(err) => {
                        self.reply_acp_request(id, req.id, Err(err));
                        false
                    }
                }
            }
            methods::TERMINAL_CREATE => {
                let parsed: Result<CreateTerminalParams, acp::Error> = parse_params(params);
                let reply = match parsed {
                    Ok(p) => {
                        let session = self.acp.sessions.get_mut(id).unwrap();
                        session
                            .terminals
                            .create(p, &workspace, allow_outside)
                            .and_then(|res| Ok(serde_json::to_value(res)?))
                            .map_err(acp::Error::Other)
                    }
                    Err(err) => Err(err),
                };
                self.reply_acp_request(id, req.id, reply);
                false
            }
            methods::TERMINAL_OUTPUT => {
                let parsed: Result<TerminalIdParams, acp::Error> = parse_params(params);
                let reply = match parsed {
                    Ok(p) => {
                        let session = self.acp.sessions.get(id).unwrap();
                        session
                            .terminals
                            .output(&p.terminal_id)
                            .and_then(|res| Ok(serde_json::to_value(res)?))
                            .map_err(acp::Error::Other)
                    }
                    Err(err) => Err(err),
                };
                self.reply_acp_request(id, req.id, reply);
                false
            }
            methods::TERMINAL_WAIT_FOR_EXIT => {
                let parsed: Result<TerminalIdParams, acp::Error> = parse_params(params);
                match parsed {
                    Ok(p) => {
                        let session = self.acp.sessions.get_mut(id).unwrap();
                        match session.terminals.wait_for_exit(&p.terminal_id) {
                            Ok(fut) => {
                                let cancel = session.reverse_requests.begin(req.id.clone());
                                let callbacks = self.callback_sender().clone();
                                let owner = callbacks.clone();
                                let rpc_id = req.id;
                                tokio::spawn(async move {
                                    let Some(result) = event::cancelable_future(fut, &cancel).await
                                    else {
                                        return;
                                    };
                                    let payload = serde_json::to_value(result).map_err(Into::into);
                                    callbacks
                                        .send(move |editor| {
                                            if cancel.is_canceled()
                                                || !owner.same_destination(editor.callback_sender())
                                            {
                                                return;
                                            }
                                            if let Some(session) = editor.acp.sessions.get_mut(id) {
                                                session.reverse_requests.finish(&rpc_id);
                                            }
                                            editor.reply_acp_request(id, rpc_id, payload);
                                        })
                                        .await;
                                });
                            }
                            Err(err) => {
                                self.reply_acp_request(id, req.id, Err(acp::Error::Other(err)));
                            }
                        }
                    }
                    Err(err) => self.reply_acp_request(id, req.id, Err(err)),
                }
                false
            }
            methods::TERMINAL_KILL => {
                let parsed: Result<TerminalIdParams, acp::Error> = parse_params(params);
                let reply = match parsed {
                    Ok(p) => {
                        let session = self.acp.sessions.get_mut(id).unwrap();
                        session
                            .terminals
                            .kill(&p.terminal_id)
                            .map(|()| json!({}))
                            .map_err(acp::Error::Other)
                    }
                    Err(err) => Err(err),
                };
                self.reply_acp_request(id, req.id, reply);
                false
            }
            methods::TERMINAL_RELEASE => {
                let parsed: Result<TerminalIdParams, acp::Error> = parse_params(params);
                let reply = match parsed {
                    Ok(p) => {
                        let session = self.acp.sessions.get_mut(id).unwrap();
                        session
                            .terminals
                            .release(&p.terminal_id)
                            .map(|()| json!({}))
                            .map_err(acp::Error::Other)
                    }
                    Err(err) => Err(err),
                };
                self.reply_acp_request(id, req.id, reply);
                false
            }
            other => {
                self.reply_acp_request(
                    id,
                    req.id,
                    Err(acp::Error::Rpc(JsonRpcError {
                        code: METHOD_NOT_FOUND,
                        message: format!("Method not found: {other}"),
                        data: None,
                    })),
                );
                false
            }
        }
    }

    fn handle_fs_read_text_file(
        &mut self,
        agent_id: acp::AgentId,
        rpc_id: RequestId,
        params: ReadTextFileParams,
        workspace: &Path,
        allow_outside: bool,
    ) {
        let path = match resolve_acp_path(&params.path, workspace, allow_outside) {
            Ok(path) => path,
            Err(err) => {
                self.reply_acp_request(agent_id, rpc_id, Err(acp::Error::Other(err)));
                return;
            }
        };

        if let Some(doc) = self.document_by_path(&path) {
            let reply = if doc.is_binary() {
                Err(acp::Error::Other(anyhow::anyhow!(
                    "Cannot read binary buffer {}",
                    path.display()
                )))
            } else {
                let content = slice_rope_lines(doc.text(), params.line, params.limit);
                serde_json::to_value(ReadTextFileResult { content }).map_err(Into::into)
            };
            self.reply_acp_request(agent_id, rpc_id, reply);
            return;
        }

        let session = self.acp.sessions.get_mut(agent_id).unwrap();
        let cancel = session.reverse_requests.begin(rpc_id.clone());
        let callbacks = self.callback_sender().clone();
        let owner = callbacks.clone();
        let line = params.line;
        let limit = params.limit;

        tokio::spawn(async move {
            let read_fut = tokio::task::spawn_blocking(move || -> Result<String> {
                let bytes = std::fs::read(&path)?;
                ensure!(
                    !stdx::file::has_binary_signature(&bytes) && !stdx::file::is_binary(&bytes),
                    "Cannot read binary file {}",
                    path.display()
                );
                let (rope, _, _) = text_io::from_reader(&mut &*bytes, None)?;
                Ok(slice_rope_lines(&rope, line, limit))
            });
            let Some(joined) = event::cancelable_future(read_fut, &cancel).await else {
                return;
            };
            let reply = match joined {
                Ok(Ok(content)) => {
                    serde_json::to_value(ReadTextFileResult { content }).map_err(Into::into)
                }
                Ok(Err(err)) => Err(acp::Error::Other(err)),
                Err(err) => Err(acp::Error::Other(err.into())),
            };
            callbacks
                .send(move |editor| {
                    if cancel.is_canceled() || !owner.same_destination(editor.callback_sender()) {
                        return;
                    }
                    if let Some(session) = editor.acp.sessions.get_mut(agent_id) {
                        session.reverse_requests.finish(&rpc_id);
                    }
                    editor.reply_acp_request(agent_id, rpc_id, reply);
                })
                .await;
        });
    }

    fn handle_fs_write_text_file(
        &mut self,
        agent_id: acp::AgentId,
        rpc_id: RequestId,
        params: WriteTextFileParams,
        workspace: &Path,
        allow_outside: bool,
    ) {
        let path = match resolve_acp_path(&params.path, workspace, allow_outside) {
            Ok(path) => path,
            Err(err) => {
                self.reply_acp_request(agent_id, rpc_id, Err(acp::Error::Other(err)));
                return;
            }
        };

        let provenance = self.acp_provenance(agent_id, None);
        let after = Rope::from(params.content);

        if let Some(doc_id) = self.document_id_by_path(&path) {
            let doc = self.documents.get(&doc_id).unwrap();
            if doc.is_binary() {
                self.reply_acp_request(
                    agent_id,
                    rpc_id,
                    Err(acp::Error::Other(anyhow::anyhow!(
                        "Cannot overwrite binary buffer {}",
                        path.display()
                    ))),
                );
                return;
            }
            let before = doc.text().clone();
            let version = doc.version();
            let tx = text_diff::compare_ropes(&before, &after);
            let apply_res = {
                let _guard = self.suppress_ai_human_tracking();
                self.apply_document_changes(doc_id, version, tx.changes())
            };
            if let Err(err) = apply_res {
                self.reply_acp_request(agent_id, rpc_id, Err(acp::Error::Other(err.into())));
                return;
            }

            self.record_ai_write(
                path.clone(),
                Some(before),
                Some(after),
                AttributionKind::DirectFsWrite,
                provenance,
            );

            if self.config().acp.auto_save_ai_writes
                && let Err(err) = self.save(doc_id, None::<PathBuf>, false)
            {
                self.reply_acp_request(agent_id, rpc_id, Err(acp::Error::Other(err)));
                return;
            }

            let reply = serde_json::to_value(WriteTextFileResult::default()).map_err(Into::into);
            self.reply_acp_request(agent_id, rpc_id, reply);
            return;
        }

        // Closed file: read pre-existing disk contents & write atomically off-thread,
        // then record in AiReviewLedger on the editor callback thread before replying.
        let session = self.acp.sessions.get_mut(agent_id).unwrap();
        let cancel = session.reverse_requests.begin(rpc_id.clone());
        let callbacks = self.callback_sender().clone();
        let owner = callbacks.clone();
        let content_str = after.to_string();

        tokio::spawn(async move {
            let write_fut = tokio::task::spawn_blocking(move || -> Result<Option<Rope>> {
                let before = crate::features::ai_review::snapshot::read_text_file_bounded(&path)
                    .ok_or_else(|| {
                        anyhow::anyhow!("Cannot overwrite binary or oversized file {}", path.display())
                    })?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, content_str.as_bytes())?;
                Ok(before)
            });
            let Some(joined) = event::cancelable_future(write_fut, &cancel).await else {
                return;
            };
            let result = match joined {
                Ok(Ok(before)) => Ok(before),
                Ok(Err(err)) => Err(acp::Error::Other(err)),
                Err(err) => Err(acp::Error::Other(err.into())),
            };
            callbacks
                .send(move |editor| {
                    if cancel.is_canceled() || !owner.same_destination(editor.callback_sender()) {
                        return;
                    }
                    if let Some(session) = editor.acp.sessions.get_mut(agent_id) {
                        session.reverse_requests.finish(&rpc_id);
                    }
                    match result {
                        Ok(before) => {
                            let canonical = stdx::path::canonicalize(&params.path);
                            editor.record_ai_write(
                                canonical,
                                before,
                                Some(after),
                                AttributionKind::DirectFsWrite,
                                provenance,
                            );
                            let reply = serde_json::to_value(WriteTextFileResult::default())
                                .map_err(Into::into);
                            editor.reply_acp_request(agent_id, rpc_id, reply);
                        }
                        Err(err) => editor.reply_acp_request(agent_id, rpc_id, Err(err)),
                    }
                })
                .await;
        });
    }

    pub(crate) fn reply_acp_request(
        &self,
        agent_id: acp::AgentId,
        rpc_id: RequestId,
        result: Result<Value, acp::Error>,
    ) {
        if let Some(session) = self.acp.sessions.get(agent_id)
            && let Err(err) = session.client.reply(rpc_id, result)
        {
            log::warn!("Failed to reply to ACP reverse request for {agent_id}: {err}");
        }
    }
}

type RequestReadResult = Result<ReadTextFileParams, acp::Error>;

fn parse_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, acp::Error> {
    serde_json::from_value(params).map_err(|err| {
        acp::Error::Rpc(JsonRpcError {
            code: INVALID_PARAMS,
            message: format!("Invalid params: {err}"),
            data: None,
        })
    })
}

fn content_text(block: &acp::ContentBlock) -> Option<String> {
    match block {
        acp::ContentBlock::Text { text } => Some(text.clone()),
        _ => None,
    }
}

fn resolve_acp_path(path: &Path, workspace: &Path, allow_outside: bool) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "ACP filesystem path must be absolute: {}",
        path.display()
    );
    let canonical = stdx::path::canonicalize(path);
    if !allow_outside {
        let ws = stdx::path::canonicalize_existing(workspace);
        let existing = stdx::path::canonicalize_existing(&canonical);
        ensure!(
            existing.starts_with(&ws),
            "ACP path {} is outside workspace {}",
            canonical.display(),
            ws.display()
        );
    }
    Ok(canonical)
}

fn slice_rope_lines(rope: &Rope, line: Option<u32>, limit: Option<u32>) -> String {
    let total_lines = rope.len_lines(LINE_TYPE);
    let start_line = line
        .map_or(0, |l| l.saturating_sub(1) as usize)
        .min(total_lines);
    let end_line = match limit {
        Some(limit) => start_line.saturating_add(limit as usize).min(total_lines),
        None => total_lines,
    };
    if start_line >= end_line {
        return String::new();
    }
    let start_char = rope.line_to_char_idx(start_line);
    let end_char = rope.line_to_char_idx(end_line);
    rope.slice_chars(start_char..end_char).to_string()
}
