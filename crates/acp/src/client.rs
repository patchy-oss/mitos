//! Typed ACP client wrapping a subprocess or explicit async stream transport.

use std::{collections::BTreeMap, future::Future, path::Path, process::Stdio, time::Duration};

use acp_types::{
    methods, AuthenticateParams, CancelNotificationParams, InitializeParams, InitializeResult,
    LoadSessionParams, LoadSessionResult, NewSessionParams, NewSessionResult, PromptParams,
    PromptResult, RequestId, SetConfigOptionParams, SetModeParams,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    process::{Child, Command},
    sync::{mpsc::UnboundedReceiver, oneshot},
};

use crate::{
    transport::{ClientEvent, Transport, TransportSender},
    AgentId, Error, Result,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

fn agent_command(command: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(command);
    #[cfg(unix)]
    // SAFETY: `setsid` is async-signal-safe and isolates the child from Mitos's controlling tty.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    command
}

#[derive(Debug)]
pub struct Client {
    id: AgentId,
    _process: Option<Child>,
    _transport: Transport,
    sender: TransportSender,
}

impl Client {
    pub fn id(&self) -> AgentId {
        self.id
    }

    pub fn from_streams(
        id: AgentId,
        stdout: Box<dyn AsyncBufRead + Unpin + Send>,
        stdin: Box<dyn AsyncWrite + Unpin + Send>,
        stderr: Option<Box<dyn AsyncBufRead + Unpin + Send>>,
        process: Option<Child>,
    ) -> (Self, UnboundedReceiver<(AgentId, ClientEvent)>) {
        let (transport, incoming, sender) = Transport::start(stdout, stdin, stderr, id);
        let client = Self {
            id,
            _process: process,
            _transport: transport,
            sender,
        };
        (client, incoming)
    }

    pub fn spawn_process(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
    ) -> Result<Child> {
        let resolved = stdx::env::which(command)?;
        let child = agent_command(resolved)
            .args(args)
            .envs(env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        Ok(child)
    }

    pub fn from_child(
        id: AgentId,
        mut child: Child,
    ) -> Result<(Self, UnboundedReceiver<(AgentId, ClientEvent)>)> {
        let stdout = Box::new(BufReader::new(
            child.stdout.take().ok_or(Error::StreamClosed)?,
        ));
        let stdin = Box::new(child.stdin.take().ok_or(Error::StreamClosed)?);
        let stderr: Box<dyn AsyncBufRead + Unpin + Send> = Box::new(BufReader::new(
            child.stderr.take().ok_or(Error::StreamClosed)?,
        ));

        Ok(Self::from_streams(
            id,
            stdout,
            stdin,
            Some(stderr),
            Some(child),
        ))
    }

    pub fn spawn(
        id: AgentId,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
    ) -> Result<(Self, UnboundedReceiver<(AgentId, ClientEvent)>)> {
        let child = Self::spawn_process(command, args, env, cwd)?;
        Self::from_child(id, child)
    }

    pub fn request<P, R>(
        &self,
        method: &str,
        params: P,
        timeout: Option<Duration>,
    ) -> impl Future<Output = Result<R>> + Send + 'static
    where
        P: Serialize,
        R: DeserializeOwned + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let sent = serde_json::to_value(params)
            .map_err(Error::from)
            .and_then(|params| self.sender.send_request(method, Some(params), tx));
        let sender = self.sender.clone();
        async move {
            let seq = sent?;
            let response = match timeout {
                Some(duration) => match tokio::time::timeout(duration, rx).await {
                    Ok(joined) => joined.map_err(|_| Error::StreamClosed)??,
                    Err(_) => {
                        sender.forget(seq);
                        return Err(Error::Timeout(seq));
                    }
                },
                None => rx.await.map_err(|_| Error::StreamClosed)??,
            };
            if let Some(error) = response.error {
                return Err(Error::Rpc(error));
            }
            let result = response.result.unwrap_or(Value::Null);
            Ok(serde_json::from_value(result)?)
        }
    }

    pub fn notify<P: Serialize>(&self, method: &str, params: &P) -> Result<()> {
        let params = serde_json::to_value(params)?;
        self.sender.send_notification(method, Some(params))
    }

    pub fn reply(&self, id: RequestId, result: Result<Value>) -> Result<()> {
        self.sender.send_response(id, result)
    }

    pub fn initialize(
        &self,
        params: InitializeParams,
    ) -> impl Future<Output = Result<InitializeResult>> + Send + 'static {
        self.request(methods::INITIALIZE, params, Some(DEFAULT_TIMEOUT))
    }

    pub fn authenticate(
        &self,
        params: AuthenticateParams,
    ) -> impl Future<Output = Result<Value>> + Send + 'static {
        self.request(methods::AUTHENTICATE, params, Some(DEFAULT_TIMEOUT))
    }

    pub fn new_session(
        &self,
        params: NewSessionParams,
    ) -> impl Future<Output = Result<NewSessionResult>> + Send + 'static {
        self.request(methods::SESSION_NEW, params, Some(DEFAULT_TIMEOUT))
    }

    pub fn load_session(
        &self,
        params: LoadSessionParams,
    ) -> impl Future<Output = Result<LoadSessionResult>> + Send + 'static {
        self.request(methods::SESSION_LOAD, params, Some(DEFAULT_TIMEOUT))
    }

    /// Prompts may stream updates for minutes before resolving; no fixed timeout is applied.
    pub fn prompt(
        &self,
        params: PromptParams,
    ) -> impl Future<Output = Result<PromptResult>> + Send + 'static {
        self.request(methods::SESSION_PROMPT, params, None)
    }

    pub fn cancel(&self, params: CancelNotificationParams) -> Result<()> {
        self.notify(methods::SESSION_CANCEL, &params)
    }

    pub fn set_mode(
        &self,
        params: SetModeParams,
    ) -> impl Future<Output = Result<Value>> + Send + 'static {
        self.request(methods::SESSION_SET_MODE, params, Some(DEFAULT_TIMEOUT))
    }

    pub fn set_config_option(
        &self,
        params: SetConfigOptionParams,
    ) -> impl Future<Output = Result<Value>> + Send + 'static {
        self.request(
            methods::SESSION_SET_CONFIG_OPTION,
            params,
            Some(DEFAULT_TIMEOUT),
        )
    }
}
