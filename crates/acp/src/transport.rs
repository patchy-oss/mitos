//! Bidirectional NDJSON JSON-RPC 2.0 transport over stdio streams.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as SequenceMutex},
};

use acp_types::{
    JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, Message, RequestId,
    INTERNAL_ERROR, JSONRPC_VERSION,
};
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::{
        mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
        oneshot, Mutex,
    },
};

use crate::{AgentId, Error, Result};

#[derive(Debug)]
pub enum ClientEvent {
    Notification(JsonRpcNotification),
    Request(JsonRpcRequest),
    Closed { error: Option<String> },
}

#[derive(Debug)]
enum Outgoing {
    Message {
        message: Message,
        reply: Option<(i64, oneshot::Sender<Result<JsonRpcResponse>>)>,
    },
    Forget(i64),
}

/// Owns the transport tasks. Dropping it cancels both IO directions and fails
/// all pending request futures before emitting [`ClientEvent::Closed`].
#[derive(Debug)]
pub struct Transport {
    _shutdown: oneshot::Sender<()>,
}

impl Transport {
    pub fn start(
        agent_stdout: Box<dyn AsyncBufRead + Unpin + Send>,
        agent_stdin: Box<dyn AsyncWrite + Unpin + Send>,
        agent_stderr: Option<Box<dyn AsyncBufRead + Unpin + Send>>,
        id: AgentId,
    ) -> (
        Self,
        UnboundedReceiver<(AgentId, ClientEvent)>,
        TransportSender,
    ) {
        let (client_tx, rx) = unbounded_channel();
        let (tx, client_rx) = unbounded_channel();
        let (shutdown, cancel) = oneshot::channel();
        tokio::spawn(async move {
            let state = TransportState {
                id,
                pending_requests: Mutex::new(HashMap::new()),
            };
            let (mut agent_stdin, mut client_rx) = (agent_stdin, client_rx);
            let result = tokio::select! {
                biased;
                _ = cancel => {
                    // Best-effort flush of responses already queued right before shutdown
                    // (e.g. cancelled permission replies sent immediately prior to drop).
                    while let Ok(outgoing) = client_rx.try_recv() {
                        if let Outgoing::Message { message, .. } = outgoing
                            && let Ok(line) = serde_json::to_string(&message)
                            && !line.contains('\n')
                            && !line.contains('\r')
                        {
                            let _ = agent_stdin.write_all(line.as_bytes()).await;
                            let _ = agent_stdin.write_all(b"\n").await;
                        }
                    }
                    let _ = agent_stdin.flush().await;
                    Ok(())
                }
                _ = client_tx.closed() => Ok(()),
                result = state.recv(agent_stdout, &client_tx) => result,
                result = state.send(&mut agent_stdin, &mut client_rx) => result,
                _ = async {
                    if let Some(stderr) = agent_stderr {
                        TransportState::err(stderr).await;
                    }
                    std::future::pending::<()>().await;
                } => unreachable!(),
            };
            for (_, sender) in state.pending_requests.lock().await.drain() {
                let _ = sender.send(Err(Error::StreamClosed));
            }
            let error = match result {
                Ok(()) | Err(Error::StreamClosed) => None,
                Err(error) => Some(error.to_string()),
            };
            let _ = client_tx.send((id, ClientEvent::Closed { error }));
        });
        (
            Self {
                _shutdown: shutdown,
            },
            rx,
            TransportSender {
                tx,
                sequence: Arc::new(SequenceMutex::new(1)),
            },
        )
    }
}

#[derive(Clone, Debug)]
pub struct TransportSender {
    tx: UnboundedSender<Outgoing>,
    sequence: Arc<SequenceMutex<i64>>,
}

impl TransportSender {
    pub fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
        reply: oneshot::Sender<Result<JsonRpcResponse>>,
    ) -> Result<i64> {
        let mut next = self.sequence.lock().unwrap();
        let seq = *next;
        let message = Message::Request(JsonRpcRequest {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: RequestId::Int(seq),
            method: method.to_owned(),
            params,
        });
        self.tx
            .send(Outgoing::Message {
                message,
                reply: Some((seq, reply)),
            })
            .map_err(|_| Error::StreamClosed)?;
        *next += 1;
        Ok(seq)
    }

    pub fn send_notification(&self, method: &str, params: Option<Value>) -> Result<()> {
        let message = Message::Notification(JsonRpcNotification {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.to_owned(),
            params,
        });
        self.tx
            .send(Outgoing::Message {
                message,
                reply: None,
            })
            .map_err(|_| Error::StreamClosed)
    }

    pub fn send_response(&self, id: RequestId, result: Result<Value>) -> Result<()> {
        let response = match result {
            Ok(value) => JsonRpcResponse {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id,
                result: Some(value),
                error: None,
            },
            Err(error) => JsonRpcResponse {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id,
                result: None,
                error: Some(error_to_rpc(error)),
            },
        };
        self.tx
            .send(Outgoing::Message {
                message: Message::Response(response),
                reply: None,
            })
            .map_err(|_| Error::StreamClosed)
    }

    pub fn forget(&self, seq: i64) {
        let _ = self.tx.send(Outgoing::Forget(seq));
    }
}

fn error_to_rpc(error: Error) -> JsonRpcError {
    match error {
        Error::Rpc(rpc) => rpc,
        Error::Unhandled(method) => JsonRpcError {
            code: acp_types::METHOD_NOT_FOUND,
            message: format!("Method not found: {method}"),
            data: None,
        },
        other => JsonRpcError {
            code: INTERNAL_ERROR,
            message: other.to_string(),
            data: None,
        },
    }
}

struct TransportState {
    id: AgentId,
    pending_requests: Mutex<HashMap<i64, oneshot::Sender<Result<JsonRpcResponse>>>>,
}

impl TransportState {
    async fn err(mut stderr: Box<dyn AsyncBufRead + Unpin + Send>) {
        let mut line = String::new();
        loop {
            line.clear();
            match stderr.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if !trimmed.is_empty() {
                        log::debug!("acp stderr: {trimmed}");
                    }
                }
            }
        }
    }

    async fn recv(
        &self,
        mut stdout: Box<dyn AsyncBufRead + Unpin + Send>,
        client_tx: &UnboundedSender<(AgentId, ClientEvent)>,
    ) -> Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let read = stdout.read_line(&mut line).await?;
            if read == 0 {
                return Err(Error::StreamClosed);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Message = serde_json::from_str(trimmed)?;
            match message {
                Message::Response(response) => {
                    let RequestId::Int(seq) = response.id else {
                        log::warn!("ACP response carried unexpected string id: {:?}", response.id);
                        continue;
                    };
                    if let Some(sender) = self.pending_requests.lock().await.remove(&seq) {
                        let _ = sender.send(Ok(response));
                    } else {
                        log::debug!("ACP response for unknown or forgotten id {seq}");
                    }
                }
                Message::Notification(notification) => {
                    if client_tx
                        .send((self.id, ClientEvent::Notification(notification)))
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                Message::Request(request) => {
                    if client_tx
                        .send((self.id, ClientEvent::Request(request)))
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn send(
        &self,
        stdin: &mut Box<dyn AsyncWrite + Unpin + Send>,
        rx: &mut UnboundedReceiver<Outgoing>,
    ) -> Result<()> {
        while let Some(outgoing) = rx.recv().await {
            match outgoing {
                Outgoing::Forget(seq) => {
                    self.pending_requests.lock().await.remove(&seq);
                }
                Outgoing::Message { message, reply } => {
                    let line = match serde_json::to_string(&message) {
                        Ok(line) => line,
                        Err(err) => {
                            if let Some((_, sender)) = reply {
                                let _ = sender.send(Err(err.into()));
                            }
                            continue;
                        }
                    };
                    if line.contains('\n') || line.contains('\r') {
                        if let Some((_, sender)) = reply {
                            let _ = sender.send(Err(Error::InvalidMessage(
                                "ACP NDJSON messages must not contain embedded newlines",
                            )));
                        }
                        continue;
                    }
                    let reply_seq = reply.as_ref().map(|(seq, _)| *seq);
                    if let Some((seq, sender)) = reply {
                        self.pending_requests.lock().await.insert(seq, sender);
                    }
                    if let Err(err) = async {
                        stdin.write_all(line.as_bytes()).await?;
                        stdin.write_all(b"\n").await?;
                        stdin.flush().await
                    }
                    .await
                    {
                        if let Some(seq) = reply_seq
                            && let Some(sender) = self.pending_requests.lock().await.remove(&seq)
                        {
                            let _ = sender.send(Err(Error::Io(std::io::Error::new(
                                err.kind(),
                                err.to_string(),
                            ))));
                        }
                        return Err(err.into());
                    }
                }
            }
        }
        Ok(())
    }
}
