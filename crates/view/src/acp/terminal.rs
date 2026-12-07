//! Session-scoped managed terminals for ACP `terminal/*` reverse requests.

use std::{collections::HashMap, path::PathBuf, process::Stdio, sync::Arc};

use acp_types::{
    CreateTerminalParams, CreateTerminalResult, TerminalExitStatus, TerminalOutputResult,
    WaitForTerminalExitResult,
};
use anyhow::{anyhow, ensure, Result};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::{oneshot, watch},
};

const DEFAULT_OUTPUT_LIMIT: usize = 256 * 1024;

#[derive(Default)]
pub(crate) struct TerminalManager {
    next_id: u64,
    terminals: HashMap<String, ManagedTerminal>,
}

struct OutputBuffer {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl OutputBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit: limit.max(1024),
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= self.limit {
            self.bytes.clear();
            let tail = &chunk[chunk.len() - self.limit..];
            self.bytes.extend_from_slice(tail);
            self.truncated = true;
            return;
        }
        let needed = self.bytes.len() + chunk.len();
        if needed > self.limit {
            let overflow = needed - self.limit;
            self.bytes.drain(..overflow);
            self.truncated = true;
        }
        self.bytes.extend_from_slice(chunk);
    }

    fn text(&self) -> (String, bool) {
        (String::from_utf8_lossy(&self.bytes).into_owned(), self.truncated)
    }
}

struct ManagedTerminal {
    buffer: Arc<Mutex<OutputBuffer>>,
    exit_rx: watch::Receiver<Option<TerminalExitStatus>>,
    kill_tx: Option<oneshot::Sender<()>>,
}

impl Drop for ManagedTerminal {
    fn drop(&mut self) {
        if let Some(kill_tx) = self.kill_tx.take() {
            let _ = kill_tx.send(());
        }
    }
}

impl TerminalManager {
    pub(crate) fn create(
        &mut self,
        params: CreateTerminalParams,
        default_cwd: &std::path::Path,
        allow_outside_workspace: bool,
    ) -> Result<CreateTerminalResult> {
        let cwd: PathBuf = match params.cwd {
            Some(cwd) => {
                ensure!(cwd.is_absolute(), "Terminal cwd must be absolute");
                if !allow_outside_workspace {
                    let norm_ws = stdx::path::canonicalize_existing(default_cwd);
                    let norm_cwd = stdx::path::canonicalize_existing(&cwd);
                    ensure!(
                        norm_cwd.starts_with(&norm_ws),
                        "Terminal cwd {} is outside the workspace",
                        cwd.display()
                    );
                }
                cwd
            }
            None => default_cwd.to_owned(),
        };

        let mut command = Command::new(&params.command);
        command
            .args(&params.args)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for var in params.env {
            command.env(var.name, var.value);
        }

        let mut child = command.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let limit = params
            .output_byte_limit
            .map_or(DEFAULT_OUTPUT_LIMIT, |n| (n as usize).min(4 * 1024 * 1024));
        let buffer = Arc::new(Mutex::new(OutputBuffer::new(limit)));
        let (exit_tx, exit_rx) = watch::channel(None);
        let (kill_tx, mut kill_rx) = oneshot::channel();

        if let Some(stdout) = stdout {
            spawn_reader(stdout, buffer.clone());
        }
        if let Some(stderr) = stderr {
            spawn_reader(stderr, buffer.clone());
        }

        tokio::spawn(async move {
            let status = tokio::select! {
                biased;
                _ = &mut kill_rx => {
                    let _ = child.kill().await;
                    child.wait().await.ok()
                }
                res = child.wait() => res.ok(),
            };
            let exit_status = status.map(|s| TerminalExitStatus {
                exit_code: s.code().and_then(|c| u32::try_from(c).ok()),
                signal: exit_signal(&s),
            });
            let _ = exit_tx.send(exit_status.or(Some(TerminalExitStatus {
                exit_code: None,
                signal: None,
            })));
        });

        self.next_id += 1;
        let terminal_id = format!("term-{}", self.next_id);
        self.terminals.insert(
            terminal_id.clone(),
            ManagedTerminal {
                buffer,
                exit_rx,
                kill_tx: Some(kill_tx),
            },
        );
        Ok(CreateTerminalResult { terminal_id })
    }

    pub(crate) fn output(&self, terminal_id: &str) -> Result<TerminalOutputResult> {
        let term = self
            .terminals
            .get(terminal_id)
            .ok_or_else(|| anyhow!("Unknown terminal {terminal_id}"))?;
        let (output, truncated) = term.buffer.lock().text();
        let exit_status = term.exit_rx.borrow().clone();
        Ok(TerminalOutputResult {
            output,
            truncated,
            exit_status,
        })
    }

    pub(crate) fn wait_for_exit(
        &self,
        terminal_id: &str,
    ) -> Result<impl std::future::Future<Output = WaitForTerminalExitResult> + Send + 'static> {
        let term = self
            .terminals
            .get(terminal_id)
            .ok_or_else(|| anyhow!("Unknown terminal {terminal_id}"))?;
        let mut rx = term.exit_rx.clone();
        Ok(async move {
            loop {
                if let Some(status) = rx.borrow().clone() {
                    return WaitForTerminalExitResult {
                        exit_code: status.exit_code,
                        signal: status.signal,
                    };
                }
                if rx.changed().await.is_err() {
                    return WaitForTerminalExitResult {
                        exit_code: None,
                        signal: None,
                    };
                }
            }
        })
    }

    pub(crate) fn kill(&mut self, terminal_id: &str) -> Result<()> {
        let term = self
            .terminals
            .get_mut(terminal_id)
            .ok_or_else(|| anyhow!("Unknown terminal {terminal_id}"))?;
        if let Some(kill_tx) = term.kill_tx.take() {
            let _ = kill_tx.send(());
        }
        Ok(())
    }

    pub(crate) fn release(&mut self, terminal_id: &str) -> Result<()> {
        self.terminals
            .remove(terminal_id)
            .ok_or_else(|| anyhow!("Unknown terminal {terminal_id}"))?;
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        self.terminals.clear();
    }
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    buffer: Arc<Mutex<OutputBuffer>>,
) {
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buffer.lock().push(&chunk[..n]),
            }
        }
    });
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|sig| sig.to_string())
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<String> {
    None
}
