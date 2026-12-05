//! ACP protocol and transport errors.

use acp_types::JsonRpcError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("JSON-RPC error: {0}")]
    Rpc(#[from] JsonRpcError),
    #[error("failed to parse: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("agent closed the stream")]
    StreamClosed,
    #[error("invalid ACP message: {0}")]
    InvalidMessage(&'static str),
    #[error("request {0} timed out")]
    Timeout(i64),
    #[error("unhandled reverse request: {0}")]
    Unhandled(String),
    #[error(transparent)]
    ExecutableNotFound(#[from] stdx::env::ExecutableNotFoundError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for RequestErrorDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.0.message, self.0.code)
    }
}

pub struct RequestErrorDisplay<'a>(pub &'a JsonRpcError);
