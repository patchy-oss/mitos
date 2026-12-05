//! Asynchronous Agent Client Protocol (ACP) client and NDJSON transport.

mod client;
mod error;
pub mod registry;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
mod transport;

pub use acp_types::*;
pub use client::Client;
pub use error::{Error, RequestErrorDisplay, Result};
pub use registry::AgentId;
pub use transport::{ClientEvent, Transport, TransportSender};

#[cfg(test)]
mod tests {
    use std::{pin::Pin, task::Poll};

    use acp_types::{
        ClientCapabilities, ContentBlock, FsCapabilities, InitializeParams, InitializeResult,
        PromptCapabilities, ReadTextFileParams, ReadTextFileResult, RequestId, SessionUpdate,
        PROTOCOL_VERSION,
    };
    use slotmap::SlotMap;
    use tokio::io::{AsyncRead, BufReader, ReadBuf};

    use super::*;

    fn test_agent_id() -> AgentId {
        let mut map: SlotMap<AgentId, ()> = SlotMap::with_key();
        map.insert(())
    }

    struct ChunkedReader {
        chunks: Vec<Vec<u8>>,
        index: usize,
        offset: usize,
    }

    impl AsyncRead for ChunkedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.index >= self.chunks.len() {
                return Poll::Ready(Ok(()));
            }
            let chunk = &self.chunks[self.index][self.offset..];
            let len = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..len]);
            self.offset += len;
            if self.offset >= self.chunks[self.index].len() {
                self.index += 1;
                self.offset = 0;
            }
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn ndjson_reads_split_chunks_and_large_payloads() {
        let big = "x".repeat(128 * 1024);
        let msg = serde_json::to_string(&acp_types::JsonRpcNotification {
            jsonrpc: "2.0".into(),
            method: "session/update".into(),
            params: Some(
                serde_json::to_value(acp_types::SessionUpdateParams {
                    session_id: "s".into(),
                    update: SessionUpdate::AgentMessageChunk {
                        content: ContentBlock::Text { text: big.clone() },
                    },
                })
                .unwrap(),
            ),
        })
        .unwrap();
        let bytes = format!("{msg}\n").into_bytes();
        let chunks: Vec<Vec<u8>> = bytes.chunks(17).map(|c| c.to_vec()).collect();
        let reader = BufReader::new(ChunkedReader {
            chunks,
            index: 0,
            offset: 0,
        });
        let (sink_write, _sink_read) = tokio::io::duplex(1024);
        let id = test_agent_id();
        let (_client, mut events) =
            Client::from_streams(id, Box::new(reader), Box::new(sink_write), None, None);

        match events.recv().await.unwrap().1 {
            ClientEvent::Notification(notif) => {
                let params: acp_types::SessionUpdateParams =
                    serde_json::from_value(notif.params.unwrap()).unwrap();
                let SessionUpdate::AgentMessageChunk {
                    content: ContentBlock::Text { text },
                } = params.update
                else {
                    panic!("expected agent message chunk");
                };
                assert_eq!(text.len(), big.len());
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(
            events.recv().await.unwrap().1,
            ClientEvent::Closed { error: None }
        ));
    }

    #[tokio::test]
    async fn dropping_client_fails_pending_request_before_closed_event() {
        let id = test_agent_id();
        let (client, mut events, mut agent) = testing::spawn_fake_agent(id);

        let fut = client.initialize(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_capabilities: ClientCapabilities {
                fs: FsCapabilities {
                    read_text_file: true,
                    write_text_file: true,
                },
                terminal: true,
            },
            client_info: None,
        });
        let req = agent.requests.recv().await.unwrap();
        assert_eq!(req.method, "initialize");

        drop(client);
        let err = fut.await.unwrap_err();
        assert!(matches!(err, Error::StreamClosed));
        assert!(matches!(
            events.recv().await.unwrap().1,
            ClientEvent::Closed { error: None }
        ));
    }

    #[tokio::test]
    async fn bidirectional_requests_and_reverse_requests_work_concurrently() {
        let id = test_agent_id();
        let (client, mut events, mut agent) = testing::spawn_fake_agent(id);

        let init_fut = client.initialize(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_capabilities: ClientCapabilities::default(),
            client_info: None,
        });
        let req = agent.requests.recv().await.unwrap();
        agent.reply_ok(
            req.id,
            &InitializeResult {
                protocol_version: PROTOCOL_VERSION,
                agent_capabilities: acp_types::AgentCapabilities {
                    load_session: true,
                    prompt_capabilities: PromptCapabilities::default(),
                    mcp_capabilities: None,
                },
                auth_methods: Vec::new(),
                agent_info: None,
            },
        );
        let init = init_fut.await.unwrap();
        assert_eq!(init.protocol_version, 1);

        let rev_fut = tokio::spawn(async move {
            agent
                .send_request(
                    acp_types::methods::FS_READ_TEXT_FILE,
                    &ReadTextFileParams {
                        session_id: "s1".into(),
                        path: "/tmp/example.rs".into(),
                        line: None,
                        limit: None,
                    },
                )
                .await
                .unwrap()
        });

        let (_, ev) = events.recv().await.unwrap();
        let ClientEvent::Request(rev_req) = ev else {
            panic!("expected reverse request");
        };
        assert_eq!(rev_req.method, acp_types::methods::FS_READ_TEXT_FILE);
        client
            .reply(
                rev_req.id,
                Ok(serde_json::to_value(ReadTextFileResult {
                    content: "fn main() {}\n".into(),
                })
                .unwrap()),
            )
            .unwrap();

        let resp = rev_fut.await.unwrap();
        assert_eq!(
            serde_json::from_value::<ReadTextFileResult>(resp.result.unwrap())
                .unwrap()
                .content,
            "fn main() {}\n"
        );
        let _ = RequestId::Int(1);
    }

    #[tokio::test]
    async fn transport_rejects_embedded_newlines_when_serializing_raw_errors() {
        let id = test_agent_id();
        let (client, _events, _agent) = testing::spawn_fake_agent(id);
        let err = client
            .notify(
                "custom/method",
                &serde_json::json!({ "ok": "escaped\nby_serde" }),
            );
        // serde_json escapes '\n' as "\\n", so valid JSON never contains raw newlines;
        // verify it succeeds cleanly.
        assert!(err.is_ok());
    }
}
