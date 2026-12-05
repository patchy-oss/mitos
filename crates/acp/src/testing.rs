//! Deterministic in-memory fake ACP agent for transport and headless editor tests.

use std::collections::HashMap;

use acp_types::{
    JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, Message, RequestId,
    SessionUpdate, SessionUpdateParams, JSONRPC_VERSION,
};
use serde::Serialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
    sync::{mpsc, oneshot, Mutex},
};

use crate::{AgentId, Client, ClientEvent};

#[derive(Debug)]
pub struct FakeAgentHandle {
    tx: mpsc::UnboundedSender<FakeOutgoing>,
    next_id: std::sync::atomic::AtomicI64,
    pending: std::sync::Arc<Mutex<HashMap<i64, oneshot::Sender<JsonRpcResponse>>>>,
    pub requests: mpsc::UnboundedReceiver<JsonRpcRequest>,
    pub notifications: mpsc::UnboundedReceiver<JsonRpcNotification>,
}

enum FakeOutgoing {
    Message(Message),
    RawLine(String),
}

impl FakeAgentHandle {
    pub fn send_notification<P: Serialize>(&self, method: &str, params: &P) {
        let params = serde_json::to_value(params).unwrap();
        let _ = self.tx.send(FakeOutgoing::Message(Message::Notification(
            JsonRpcNotification {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                method: method.to_owned(),
                params: Some(params),
            },
        )));
    }

    pub fn send_session_update(&self, session_id: &str, update: SessionUpdate) {
        self.send_notification(
            acp_types::methods::SESSION_UPDATE,
            &SessionUpdateParams {
                session_id: session_id.to_owned(),
                update,
            },
        );
    }

    pub fn reply_ok<R: Serialize>(&self, id: RequestId, result: &R) {
        let value = serde_json::to_value(result).unwrap();
        let _ = self
            .tx
            .send(FakeOutgoing::Message(Message::Response(JsonRpcResponse {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id,
                result: Some(value),
                error: None,
            })));
    }

    pub fn reply_err(&self, id: RequestId, code: i64, message: impl Into<String>) {
        let _ = self
            .tx
            .send(FakeOutgoing::Message(Message::Response(JsonRpcResponse {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id,
                result: None,
                error: Some(JsonRpcError {
                    code,
                    message: message.into(),
                    data: None,
                }),
            })));
    }

    pub fn send_raw_line(&self, line: impl Into<String>) {
        let _ = self.tx.send(FakeOutgoing::RawLine(line.into()));
    }

    pub fn send_request<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> impl std::future::Future<Output = anyhow::Result<JsonRpcResponse>> + Send + 'static {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let params = serde_json::to_value(params);
        let pending = self.pending.clone();
        let tx = self.tx.clone();
        let method = method.to_owned();
        async move {
            let params = params?;
            let (resp_tx, resp_rx) = oneshot::channel();
            pending.lock().await.insert(id, resp_tx);
            tx.send(FakeOutgoing::Message(Message::Request(JsonRpcRequest {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id: RequestId::Int(id),
                method,
                params: Some(params),
            })))
            .map_err(|_| anyhow::anyhow!("fake agent stream closed"))?;
            Ok(resp_rx.await?)
        }
    }
}

/// Spawns an in-memory duplex-backed [`Client`] paired with a [`FakeAgentHandle`].
pub fn spawn_fake_agent(
    id: AgentId,
) -> (
    Client,
    mpsc::UnboundedReceiver<(AgentId, ClientEvent)>,
    FakeAgentHandle,
) {
    let (client_to_agent_write, client_to_agent_read): (DuplexStream, DuplexStream) =
        tokio::io::duplex(64 * 1024);
    let (agent_to_client_write, agent_to_client_read): (DuplexStream, DuplexStream) =
        tokio::io::duplex(64 * 1024);

    let (client, events) = Client::from_streams(
        id,
        Box::new(BufReader::new(agent_to_client_read)),
        Box::new(client_to_agent_write),
        None,
        None,
    );

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<FakeOutgoing>();
    let (req_tx, req_rx) = mpsc::unbounded_channel::<JsonRpcRequest>();
    let (notif_tx, notif_rx) = mpsc::unbounded_channel::<JsonRpcNotification>();
    let pending: std::sync::Arc<Mutex<HashMap<i64, oneshot::Sender<JsonRpcResponse>>>> =
        Default::default();

    let pending_reader = pending.clone();
    tokio::spawn(async move {
        let mut reader = BufReader::new(client_to_agent_read);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Message>(trimmed) else {
                        continue;
                    };
                    match msg {
                        Message::Request(req) => {
                            let _ = req_tx.send(req);
                        }
                        Message::Notification(notif) => {
                            let _ = notif_tx.send(notif);
                        }
                        Message::Response(resp) => {
                            if let RequestId::Int(seq) = resp.id
                                && let Some(tx) = pending_reader.lock().await.remove(&seq)
                            {
                                let _ = tx.send(resp);
                            }
                        }
                    }
                }
            }
        }
        pending_reader.lock().await.clear();
    });

    tokio::spawn(async move {
        let mut writer = agent_to_client_write;
        while let Some(item) = out_rx.recv().await {
            let line = match item {
                FakeOutgoing::Message(msg) => serde_json::to_string(&msg).unwrap(),
                FakeOutgoing::RawLine(raw) => raw,
            };
            if writer.write_all(line.as_bytes()).await.is_err()
                || writer.write_all(b"\n").await.is_err()
                || writer.flush().await.is_err()
            {
                break;
            }
        }
    });

    (
        client,
        events,
        FakeAgentHandle {
            tx: out_tx,
            next_id: std::sync::atomic::AtomicI64::new(1),
            pending,
            requests: req_rx,
            notifications: notif_rx,
        },
    )
}
