//! The vessel server.
//!
//! Owns PTYs, agents, transcripts, and virtual screens.
//! Listens on a Unix socket for client requests.

// These casts are intentional and safe:
// - PIDs are always positive (i32 -> u32)
// - Timestamps won't overflow u64 until year 584942417355
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_possible_truncation)]
// This module has complex control flow that doesn't benefit from map_or_else
#![allow(clippy::option_if_let_else)]
// The handle_request function is large but logically coherent
#![allow(clippy::too_many_lines)]
// Dropping mutex guards explicitly adds noise without benefit
#![allow(clippy::significant_drop_tightening)]

mod agent;
mod manager;
mod screen;
mod transcript;

pub use agent::{Agent, AgentState as InternalAgentState};
pub use manager::AgentManager;
pub use screen::Screen;
pub use transcript::Transcript;

use crate::protocol::{
    AgentInfo, AgentState, AttachEndReason, DumpFormat, Event, Request, Response, TranscriptEntry,
};
use crate::pty;
use crate::runtime::io::{AsyncReadExt, AsyncWriteExt};
use crate::runtime::net::{OwnedReadHalf, OwnedWriteHalf, UnixStream};
use crate::runtime::sync::{Mutex, broadcast};
use nix::sys::signal::Signal;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tracing::{debug, error, info, instrument, warn};

/// Errors that can occur in the server.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("failed to bind socket: {0}")]
    Bind(#[source] std::io::Error),

    #[error("failed to accept connection: {0}")]
    Accept(#[source] std::io::Error),

    #[error("agent not found: {0}")]
    AgentNotFound(String),

    #[error("failed to spawn agent: {0}")]
    Spawn(#[source] crate::pty::PtyError),

    #[error("I/O error: {0}")]
    Io(#[source] std::io::Error),

    #[error("another server is already running on this socket")]
    AlreadyRunning,
}

/// Internal delivery identity; the public event JSON remains unchanged.
#[derive(Debug, Clone)]
struct AgentEvent {
    /// Captured from the owning agent, never inferred later from its name.
    incarnation: u64,
    event: Event,
}

impl AgentEvent {
    const fn new(incarnation: u64, event: Event) -> Self {
        Self { incarnation, event }
    }
}

/// The vessel server.
pub struct Server {
    socket_path: PathBuf,
    manager: Arc<Mutex<AgentManager>>,
    shutdown_tx: broadcast::Sender<()>,
    /// Broadcast channel for events (spawned, output, exited).
    event_tx: broadcast::Sender<AgentEvent>,
}

impl Server {
    /// Create a new server that will listen on the given socket path.
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);
        // Event channel with enough capacity for bursty output
        let (event_tx, _) = broadcast::channel(1024);
        Self {
            socket_path,
            manager: Arc::new(Mutex::new(AgentManager::new())),
            shutdown_tx,
            event_tx,
        }
    }

    /// Run the server event loop.
    #[instrument(skip(self), fields(socket = %self.socket_path.display()))]
    pub async fn run(&mut self) -> Result<(), ServerError> {
        // Security: Check for symlink attack before removing existing socket
        if self.socket_path.exists() {
            // Don't follow symlinks - check if it's actually a symlink
            let metadata = std::fs::symlink_metadata(&self.socket_path).map_err(ServerError::Io)?;

            if metadata.file_type().is_symlink() {
                return Err(ServerError::Bind(std::io::Error::other(
                    "socket path is a symlink - possible security attack",
                )));
            }

            // If it's a socket, check if another server is already running
            if metadata.file_type().is_socket() {
                if UnixStream::connect(&self.socket_path).await.is_ok() {
                    return Err(ServerError::AlreadyRunning);
                }
                // Socket exists but no server responding - stale, safe to remove
                std::fs::remove_file(&self.socket_path).ok();
            } else if metadata.file_type().is_file() {
                std::fs::remove_file(&self.socket_path).ok();
            }
        }

        // Ensure parent directory exists
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent).map_err(ServerError::Io)?;
        }

        // Security: bind under a restrictive umask so the socket inode is
        // created owner-only atomically. Without this, the file exists with
        // the process's default umask-derived mode (often 0o644/0o664) for a
        // brief window before the set_permissions call below — enough time
        // for a local user on a multi-user parent dir (e.g. the
        // /tmp/vessel-$UID.sock fallback) to connect() and drive the server.
        let listener = {
            #[cfg(unix)]
            let _umask_guard = UmaskGuard::new(0o177);
            crate::runtime::net::bind_unix_listener(&self.socket_path)
                .await
                .map_err(ServerError::Bind)?
        };

        // Belt-and-suspenders: ensure mode is 0o600 regardless of how the
        // runtime created the inode. The umask above should already make
        // this a no-op.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(&self.socket_path, perms).map_err(ServerError::Io)?;
        }

        info!("Server listening on {:?}", self.socket_path);

        // Start the PTY output reader task
        let manager = Arc::clone(&self.manager);
        let event_tx = self.event_tx.clone();
        let mut pty_shutdown = self.shutdown_tx.subscribe();
        crate::runtime::task::spawn(async move {
            crate::runtime::select! {
                () = pty_reader_task(manager, event_tx) => {}
                _ = pty_shutdown.recv() => {}
            }
        });

        let mut shutdown_rx = self.shutdown_tx.subscribe();

        // Set up OS signal handlers so the server shuts down gracefully
        // instead of dying instantly (which orphans/kills all agents).
        let mut sigterm =
            crate::runtime::signal::signal(crate::runtime::signal::SignalKind::terminate())
                .map_err(ServerError::Io)?;
        let mut sigint =
            crate::runtime::signal::signal(crate::runtime::signal::SignalKind::interrupt())
                .map_err(ServerError::Io)?;
        let mut sighup =
            crate::runtime::signal::signal(crate::runtime::signal::SignalKind::hangup())
                .map_err(ServerError::Io)?;

        loop {
            crate::runtime::select! {
                result = listener.accept() => {
                    match result {
                        Ok((stream, _addr)) => {
                            debug!("Accepted connection");
                            let manager = Arc::clone(&self.manager);
                            let shutdown_tx = self.shutdown_tx.clone();
                            let event_tx = self.event_tx.clone();
                            crate::runtime::task::spawn(async move {
                                if let Err(e) = handle_connection(stream, manager, shutdown_tx, event_tx).await {
                                    error!("Connection error: {}", e);
                                }
                            });
                        }
                        Err(e) => {
                            error!("Accept error: {}", e);
                        }
                    }
                }
                _ = shutdown_rx.recv() => {
                    info!("Shutdown signal received (internal)");
                    break;
                }
                _ = sigterm.recv() => {
                    // SIGTERM: only shut down if no agents are running.
                    // Exiting would close master PTY fds and kill all agents.
                    let mgr = self.manager.lock().await;
                    let running = mgr.list().filter(|a| a.is_running()).count();
                    drop(mgr);
                    if running > 0 {
                        warn!("SIGTERM received but {} agents still running — ignoring \
                               (use `vessel shutdown` to force)", running);
                    } else {
                        info!("SIGTERM received with no running agents, shutting down");
                        break;
                    }
                }
                _ = sigint.recv() => {
                    let mgr = self.manager.lock().await;
                    let running = mgr.list().filter(|a| a.is_running()).count();
                    drop(mgr);
                    if running > 0 {
                        warn!("SIGINT received but {} agents still running — ignoring \
                               (use `vessel shutdown` to force)", running);
                    } else {
                        info!("SIGINT received with no running agents, shutting down");
                        break;
                    }
                }
                _ = sighup.recv() => {
                    // SIGHUP: parent terminal closed. Keep running if agents are alive.
                    let mgr = self.manager.lock().await;
                    let running = mgr.list().filter(|a| a.is_running()).count();
                    drop(mgr);
                    if running > 0 {
                        info!("SIGHUP received but {} agents still running, ignoring", running);
                    } else {
                        info!("SIGHUP received with no running agents, shutting down");
                        break;
                    }
                }
            }
        }

        // Gracefully shut down running agents: SIGTERM → wait → SIGKILL
        {
            let mgr = self.manager.lock().await;
            let running: Vec<String> = mgr
                .list()
                .filter(|a| a.is_running())
                .map(|a| a.id.clone())
                .collect();

            if !running.is_empty() {
                info!("Sending SIGTERM to {} running agent(s)", running.len());
                for id in &running {
                    if let Some(agent) = mgr.get(id) {
                        let _ = agent.pty.signal(Signal::SIGTERM);
                    }
                }
                drop(mgr);

                // Wait up to 5 seconds for agents to exit
                let deadline = crate::runtime::time::Instant::now() + Duration::from_secs(5);
                loop {
                    crate::runtime::time::sleep(Duration::from_millis(100)).await;
                    let mgr = self.manager.lock().await;
                    let still_running = running
                        .iter()
                        .filter(|id| mgr.get(id).is_some_and(agent::Agent::is_running))
                        .count();
                    drop(mgr);

                    if still_running == 0 {
                        info!("All agents exited gracefully");
                        break;
                    }
                    if crate::runtime::time::Instant::now() >= deadline {
                        warn!(
                            "{} agent(s) did not exit in time, sending SIGKILL",
                            still_running
                        );
                        let mgr = self.manager.lock().await;
                        for id in &running {
                            if let Some(agent) = mgr.get(id)
                                && agent.is_running()
                            {
                                let _ = agent.pty.signal(Signal::SIGKILL);
                            }
                        }
                        break;
                    }
                }
            }
        }

        // Clean up socket
        std::fs::remove_file(&self.socket_path).ok();
        info!("Server shut down");
        Ok(())
    }

    /// Request server shutdown.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(());
    }
}

/// Maximum size, in bytes, of a single newline-delimited IPC request frame.
///
/// The control socket is owner-only, but a less-trusted same-user process or a
/// spawned agent can still connect and stream bytes. Capping the frame size
/// bounds server memory so such a client cannot exhaust it by sending an
/// endless line or an oversized `SendBytes` payload (CWE-400). 1 MiB matches
/// the default transcript cap and is ~1000x the 1 KiB chunks `attach` forwards,
/// so legitimate requests are unaffected.
const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum time spent flushing one PTY write before reporting failure.
///
/// Only reached when the child has stopped draining its stdin entirely; a
/// child that is merely slow makes progress on each retry and finishes well
/// inside this budget.
const PTY_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Backoff between retries while the PTY input buffer is full.
const PTY_WRITE_RETRY: Duration = Duration::from_millis(1);

/// Wrap `text` in bracketed-paste markers.
///
/// Any `ESC [ 201 ~` already inside `text` is dropped rather than forwarded.
/// It would otherwise close the bracket early, and everything after it would
/// arrive as ordinary keystrokes — so a prompt that merely quotes the sequence
/// (a transcript of a terminal session, say) could submit itself partway
/// through, or run whatever followed as commands. Terminals filter the
/// terminator out of pastes for the same reason.
fn wrap_bracketed_paste(text: &str) -> Vec<u8> {
    use crate::protocol::{PASTE_END, PASTE_START};

    let mut out = Vec::with_capacity(text.len() + PASTE_START.len() + PASTE_END.len());
    out.extend_from_slice(PASTE_START);

    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(PASTE_END) {
            i += PASTE_END.len();
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }

    out.extend_from_slice(PASTE_END);
    out
}

/// Resolve the agents a request targets, from an explicit ID or the
/// `--all` / `--label` / `--proc` selectors.
///
/// Follows the precedence `kill` and `signal` established: an explicit ID wins
/// and is returned unchecked, so the caller reports "agent not found" after its
/// own lookup. Otherwise the selectors match running agents only, `AND`ed
/// together when combined.
///
/// `empty_all_msg` is the error for `--all` matching nothing, which reads
/// differently per command ("no running agents to kill" vs "to send to").
fn resolve_targets(
    mgr: &AgentManager,
    id: Option<&str>,
    all: bool,
    labels: &[String],
    proc_filter: Option<&str>,
    empty_all_msg: &str,
) -> Result<Vec<String>, String> {
    if let Some(agent_id) = id {
        return Ok(vec![agent_id.to_string()]);
    }

    if !all && labels.is_empty() && proc_filter.is_none() {
        return Err("must specify agent ID, --label, --proc, or --all".to_string());
    }

    // `--all` takes precedence over the filters rather than intersecting with
    // them, matching what `kill` has always done.
    let matched: Vec<String> = if all {
        mgr.list()
            .filter(|a| a.is_running())
            .map(|a| a.id.clone())
            .collect()
    } else {
        mgr.list()
            .filter(|a| {
                if !a.is_running() {
                    return false;
                }
                if !labels.is_empty() && !a.has_labels(labels) {
                    return false;
                }
                if let Some(pf) = proc_filter
                    && !a.command.join(" ").contains(pf)
                {
                    return false;
                }
                true
            })
            .map(|a| a.id.clone())
            .collect()
    };

    if matched.is_empty() {
        if all {
            return Err(empty_all_msg.to_string());
        }
        if proc_filter.is_some() && !labels.is_empty() {
            return Err("no agents match the specified process filter and labels".to_string());
        }
        if proc_filter.is_some() {
            return Err("no agents match the specified process filter".to_string());
        }
        return Err("no agents match the specified labels".to_string());
    }

    Ok(matched)
}

/// A target resolved for writing: its ID, an owned PTY descriptor, and the
/// agent's write lock. Collected under the manager lock, used after releasing
/// it.
struct SendTarget {
    id: String,
    fd: std::os::fd::OwnedFd,
    write_lock: Arc<crate::runtime::sync::Mutex<()>>,
}

/// Resolve targets, record the command against each, and duplicate their PTY
/// descriptors -- all under one acquisition of the manager lock, which is
/// released by the time this returns.
///
/// Returns the writable targets plus any outcomes already settled (an agent
/// that vanished or whose descriptor could not be duplicated). With a single
/// explicit ID those cases are errors instead, preserving the old contract.
#[allow(clippy::too_many_arguments)]
async fn collect_send_targets(
    manager: &Arc<Mutex<AgentManager>>,
    id: Option<&str>,
    all: bool,
    labels: &[String],
    proc_filter: Option<&str>,
    selector_used: bool,
    command: &str,
    recorded_payload: &str,
) -> Result<(Vec<SendTarget>, Vec<crate::protocol::SendOutcome>), String> {
    use crate::protocol::SendOutcome;

    let mut mgr = manager.lock().await;
    let ids = resolve_targets(
        &mgr,
        id,
        all,
        labels,
        proc_filter,
        "no running agents to send to",
    )?;

    let mut targets = Vec::with_capacity(ids.len());
    let mut settled = Vec::new();

    for target_id in ids {
        let Some(agent) = mgr.get_mut(&target_id) else {
            if selector_used {
                // Raced with a kill between matching and writing.
                settled.push(SendOutcome::failed(
                    target_id,
                    "agent disappeared".to_string(),
                ));
                continue;
            }
            return Err(format!("agent not found: {target_id}"));
        };

        agent.record_command(command, recorded_payload);

        match dup_pty_fd(agent) {
            Ok(fd) => targets.push(SendTarget {
                id: target_id,
                fd,
                write_lock: Arc::clone(&agent.write_lock),
            }),
            Err(e) => {
                if !selector_used {
                    return Err(e);
                }
                settled.push(SendOutcome::failed(target_id, e));
            }
        }
    }

    Ok((targets, settled))
}

/// Deliver `body` (and an optional `submit_key` after `delay_ms`) to every
/// target, concurrently.
///
/// One task per agent, each taking only its own write lock: the per-agent
/// submit delays overlap instead of stacking, and no task ever holds two locks,
/// so there is no ordering hazard between concurrent fan-outs.
async fn fan_out_writes(
    targets: Vec<SendTarget>,
    body: Arc<Vec<u8>>,
    submit_key: Arc<Vec<u8>>,
    delay_ms: u64,
) -> Vec<crate::protocol::SendOutcome> {
    use crate::protocol::SendOutcome;

    let handles: Vec<_> = targets
        .into_iter()
        .map(|target| {
            let body = Arc::clone(&body);
            let submit_key = Arc::clone(&submit_key);
            let id = target.id.clone();
            let handle = crate::runtime::task::spawn(async move {
                let _write_guard = target.write_lock.lock().await;

                write_all_pty(&target.fd, &body).await?;

                if !submit_key.is_empty() {
                    if delay_ms > 0 {
                        crate::runtime::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    write_all_pty(&target.fd, &submit_key).await?;
                }
                Ok::<(), String>(())
            });
            (id, handle)
        })
        .collect();

    let mut results = Vec::with_capacity(handles.len());
    for (id, handle) in handles {
        match handle.await {
            Ok(Ok(())) => results.push(SendOutcome::delivered(id)),
            Ok(Err(e)) => results.push(SendOutcome::failed(id, e)),
            Err(e) => results.push(SendOutcome::failed(id, format!("write task failed: {e}"))),
        }
    }
    results
}

/// Collapse fan-out results into the response shape the request asked for.
///
/// A request naming a single agent keeps the original `Ok`/`Error` contract;
/// anything selector-based gets the per-agent list, so partial failure is
/// always visible.
fn send_response(
    results: Vec<crate::protocol::SendOutcome>,
    selector_used: bool,
) -> crate::protocol::Response {
    if selector_used {
        return Response::SendResults { results };
    }
    match results.into_iter().next() {
        Some(outcome) => match outcome.error {
            Some(e) => Response::error(e),
            None => Response::Ok,
        },
        None => Response::error("no agents matched"),
    }
}

/// Duplicate an agent's PTY master fd for use after the manager lock is gone.
///
/// The `dup(2)` matters for lifetime, not just convenience: once the lock is
/// released the agent can be killed and reaped, closing the original fd.
/// Holding an independent descriptor means a late write fails with `EBADF` or
/// `EIO` instead of landing on whatever unrelated file inherited the recycled
/// descriptor number.
fn dup_pty_fd(agent: &Agent) -> Result<std::os::fd::OwnedFd, String> {
    nix::unistd::dup(&agent.pty.master)
        .map_err(|e| format!("failed to duplicate PTY descriptor: {e}"))
}

/// Write every byte of `buf` to a PTY master.
///
/// The master fd is non-blocking (see [`pty::spawn`]), so one `write(2)` may
/// accept fewer bytes than requested — a PTY's input buffer is only a few KiB,
/// smaller than a pasted prompt — or fail with `EAGAIN` when the child has not
/// drained it yet. Treating either as success silently truncates the payload,
/// so retry until the whole buffer is accepted.
///
/// Must be called with the manager lock released: draining the child's output
/// requires that lock, and a child blocked writing its echo will not read the
/// rest of our payload until it drains.
async fn write_all_pty(fd: &std::os::fd::OwnedFd, buf: &[u8]) -> Result<(), String> {
    let deadline = Instant::now() + PTY_WRITE_TIMEOUT;
    let mut written = 0;

    while written < buf.len() {
        match nix::unistd::write(fd, &buf[written..]) {
            Ok(0) => {
                return Err(format!(
                    "write failed: PTY accepted 0 of {} remaining bytes",
                    buf.len() - written
                ));
            }
            Ok(n) => written += n,
            Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "write timed out after {}s: PTY accepted {written} of {} bytes",
                        PTY_WRITE_TIMEOUT.as_secs(),
                        buf.len()
                    ));
                }
                crate::runtime::time::sleep(PTY_WRITE_RETRY).await;
            }
            Err(e) => return Err(format!("write failed: {e}")),
        }
    }

    Ok(())
}

/// Error from [`FrameReader::next_frame`].
enum FrameError {
    Io(std::io::Error),
    /// A frame exceeded [`MAX_FRAME_BYTES`] without a terminating newline.
    TooLarge,
}

/// Reads newline-delimited request frames from a client with a hard per-frame
/// size cap.
///
/// Unlike `read_line`, this never accumulates an unbounded buffer: once the
/// in-progress frame grows past [`MAX_FRAME_BYTES`] without a newline, the
/// caller is told to reject the request and close the connection, so untrusted
/// socket input is bounded before it is parsed.
struct FrameReader {
    reader: OwnedReadHalf,
    /// Bytes read from the socket but not yet returned as a complete frame.
    buf: Vec<u8>,
}

impl FrameReader {
    const fn new(reader: OwnedReadHalf) -> Self {
        Self {
            reader,
            buf: Vec::new(),
        }
    }

    /// Returns the next frame (newline stripped), `Ok(None)` at EOF, or
    /// [`FrameError::TooLarge`] if a frame exceeds the size cap.
    async fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        /// Bytes read from the socket per iteration. Kept on the heap (inside
        /// `buf`) rather than on the async stack to keep the future small.
        const CHUNK: usize = 16 * 1024;
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut frame: Vec<u8> = self.buf.drain(..=pos).collect();
                frame.pop(); // strip the trailing '\n'
                return Ok(Some(frame));
            }

            // No complete frame yet. Reject before reading further if the
            // partial frame is already over the cap.
            if self.buf.len() > MAX_FRAME_BYTES {
                return Err(FrameError::TooLarge);
            }

            // Read straight into the heap buffer: reserve a chunk, fill it, and
            // truncate to what was actually read. Avoids a large stack array.
            let start = self.buf.len();
            self.buf.resize(start + CHUNK, 0);
            let n = self
                .reader
                .read(&mut self.buf[start..])
                .await
                .map_err(FrameError::Io)?;
            self.buf.truncate(start + n);
            if n == 0 {
                // EOF: surface any trailing newline-less bytes as a final frame.
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(std::mem::take(&mut self.buf)))
                };
            }
        }
    }

    /// Consume the reader, returning the underlying read half for the attach
    /// streaming handoff. Any buffered-but-unconsumed bytes are discarded,
    /// matching the previous `BufReader::into_inner` behaviour (the attach
    /// handshake does not pipeline input ahead of the `Attach` frame).
    fn into_inner(self) -> OwnedReadHalf {
        self.reader
    }
}

/// Handle a single client connection.
#[instrument(skip_all)]
async fn handle_connection(
    stream: UnixStream,
    manager: Arc<Mutex<AgentManager>>,
    shutdown_tx: broadcast::Sender<()>,
    event_tx: broadcast::Sender<AgentEvent>,
) -> Result<(), ServerError> {
    let (reader, writer) = stream.into_split();
    let mut reader = FrameReader::new(reader);
    let mut writer = writer;

    loop {
        let frame = match reader.next_frame().await {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                // EOF - client disconnected
                debug!("Client disconnected");
                break;
            }
            Err(FrameError::Io(e)) => return Err(ServerError::Io(e)),
            Err(FrameError::TooLarge) => {
                // Bounded reject: tell the client and drop the connection
                // rather than retain an oversized buffer.
                let response = Response::error(format!(
                    "request frame exceeds maximum size of {MAX_FRAME_BYTES} bytes"
                ));
                let mut json = serde_json::to_string(&response)
                    .expect("Response serialization should never fail");
                json.push('\n');
                writer.write_all(json.as_bytes()).await.ok();
                debug!("Closing connection: request frame exceeded size limit");
                break;
            }
        };

        let request: Request = match serde_json::from_slice(&frame) {
            Ok(req) => req,
            Err(e) => {
                let response = Response::error(format!("invalid request: {e}"));
                let mut json = serde_json::to_string(&response)
                    .expect("Response serialization should never fail");
                json.push('\n');
                writer.write_all(json.as_bytes()).await.ok();
                continue;
            }
        };

        debug!(?request, "Received request");

        // Handle attach request specially - it switches to streaming mode
        if let Request::Attach {
            id,
            readonly,
            framing,
        } = &request
        {
            let attach_result = handle_attach(
                id.clone(),
                *readonly,
                *framing,
                reader.into_inner(),
                writer,
                &manager,
                &event_tx,
            )
            .await;

            match attach_result {
                Ok(()) => {
                    debug!("Attach session ended normally");
                }
                Err(e) => {
                    // Broken pipe is expected when tmux session is killed (e.g., view --new-session)
                    // Don't warn about it - just log at debug level
                    if let ServerError::Io(ref io_err) = e {
                        if io_err.kind() == std::io::ErrorKind::BrokenPipe {
                            debug!(
                                "Attach session ended: broken pipe (expected when tmux kills pane)"
                            );
                        } else {
                            warn!("Attach session error: {}", e);
                        }
                    } else {
                        warn!("Attach session error: {}", e);
                    }
                }
            }
            // After attach, the connection is done
            return Ok(());
        }

        // Handle events request specially - it switches to streaming mode
        if let Request::Events {
            filter,
            include_output,
            replay_exits,
        } = &request
        {
            let events_result = handle_events(
                filter.clone(),
                *include_output,
                *replay_exits,
                writer,
                &event_tx,
                &manager,
            )
            .await;

            match events_result {
                Ok(()) => {
                    debug!("Events stream ended normally");
                }
                Err(e) => {
                    warn!("Events stream error: {}", e);
                }
            }
            // After events, the connection is done
            return Ok(());
        }

        let is_shutdown = matches!(request, Request::Shutdown);
        let response = handle_request(request, &manager, &event_tx).await;

        let mut json =
            serde_json::to_string(&response).expect("Response serialization should never fail");
        json.push('\n');
        writer
            .write_all(json.as_bytes())
            .await
            .map_err(ServerError::Io)?;

        // Trigger shutdown after sending response
        if is_shutdown {
            let _ = shutdown_tx.send(());
            break;
        }
    }

    Ok(())
}

fn agent_scope_unit() -> std::io::Result<String> {
    use std::io::Read;

    // 256 random bits keep the global unit namespace collision-resistant even
    // across restarts. Hex uses only safe ASCII and fixes the unit length at
    // 77 bytes (83 with .scope), comfortably below systemd's 255-byte limit.
    let mut nonce = [0_u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    Ok(format!("vessel-agent-{}", hex::encode(nonce)))
}

/// Handle a single request.
#[instrument(skip_all)]
async fn handle_request(
    request: Request,
    manager: &Arc<Mutex<AgentManager>>,
    event_tx: &broadcast::Sender<AgentEvent>,
) -> Response {
    match request {
        Request::Ping => Response::Pong,

        Request::Spawn {
            cmd,
            rows,
            cols,
            name,
            labels,
            timeout,
            max_output,
            env,
            cwd,
            no_resize,
            record,
            memory_limit,
        } => {
            if cmd.is_empty() {
                return Response::error("command is empty");
            }

            // Resolve the requested directory before spawning. The same
            // canonical path is applied to the child and retained as metadata,
            // so list output describes the effective launch directory.
            let resolved_cwd = match cwd {
                Some(requested) => match std::fs::canonicalize(&requested) {
                    Ok(path) => match path.into_os_string().into_string() {
                        Ok(path) => Some(path),
                        Err(_) => {
                            return Response::error(
                                "spawn failed: resolved working directory is not valid UTF-8",
                            );
                        }
                    },
                    Err(error) => {
                        return Response::error(format!(
                            "spawn failed: cannot resolve working directory {requested:?}: {error}"
                        ));
                    }
                },
                None => None,
            };

            // Parse environment variables
            let env_vars: Vec<(String, String)> = env
                .iter()
                .filter_map(|s| {
                    let mut parts = s.splitn(2, '=');
                    match (parts.next(), parts.next()) {
                        (Some(key), Some(value)) if !key.is_empty() => {
                            Some((key.to_string(), value.to_string()))
                        }
                        _ => None, // Skip malformed entries
                    }
                })
                .collect();

            // Build resource limits if any are specified
            let limits = if timeout.is_some() || max_output.is_some() {
                Some(crate::protocol::ResourceLimits {
                    timeout,
                    max_output,
                })
            } else {
                None
            };

            // Wrap command in systemd-run to isolate each agent in its own
            // cgroup scope. This prevents pane/terminal death from killing
            // agents and provides per-agent resource isolation.
            // The agent ID is used below to derive the unit name, so we need
            // to resolve it first — but we also need the lock for that. We'll
            // build effective_cmd after resolving the ID (see below).
            let wrap_memory_limit = memory_limit.clone();

            // Validate and resolve agent ID
            // Hold the lock across the entire check+spawn+add to prevent races.
            // PTY spawn (fork+exec) is fast so this won't block other requests long.
            let mut mgr = manager.lock().await;
            let id = if let Some(custom_name) = name {
                // Validate custom name - must be non-empty and shell-safe
                // Only allow alphanumeric, hyphen, and underscore to prevent command injection
                if custom_name.is_empty() {
                    return Response::error("agent name cannot be empty");
                }
                if !custom_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '/')
                {
                    return Response::error(
                        "agent name must contain only alphanumeric characters, hyphens, underscores, and slashes",
                    );
                }
                if custom_name.starts_with('/')
                    || custom_name.ends_with('/')
                    || custom_name.contains("//")
                {
                    return Response::error(
                        "agent name must not start/end with '/' or contain '//'",
                    );
                }
                if custom_name.len() > 64 {
                    return Response::error("agent name must be 64 characters or fewer");
                }
                // Check for uniqueness - only allow reusing names of exited agents
                if let Some(existing) = mgr.get(&custom_name) {
                    if existing.is_running() {
                        return Response::error(format!(
                            "agent name already in use: {custom_name}"
                        ));
                    }
                    // Remove the exited agent to reuse the name
                    mgr.remove(&custom_name);
                }
                custom_name
            } else {
                mgr.generate_id()
            };

            // Build the effective command — wrap in systemd-run for cgroup isolation
            let effective_cmd = if crate::has_systemd_run() {
                // Unit names belong to the user manager, not this socket or
                // reusable agent ID. Fresh OS entropy separates incarnations,
                // independent servers and server restarts without lossy ID
                // sanitization or a counter that resets on startup.
                let unit = match agent_scope_unit() {
                    Ok(unit) => unit,
                    Err(e) => {
                        return Response::error(format!(
                            "cannot allocate agent scope identity: {e}"
                        ));
                    }
                };
                let mut wrapped = vec![
                    "systemd-run".to_string(),
                    "--user".to_string(),
                    "--scope".to_string(),
                    "--collect".to_string(),
                    format!("--unit={unit}"),
                ];
                if let Some(ref limit) = wrap_memory_limit {
                    wrapped.extend([
                        "-p".to_string(),
                        format!("MemoryMax={limit}"),
                        "-p".to_string(),
                        "MemorySwapMax=0".to_string(),
                    ]);
                    info!(%limit, %id, %unit, "Wrapping spawn with systemd-run scope + memory limit");
                } else {
                    info!(%id, %unit, "Wrapping spawn with systemd-run scope");
                }
                wrapped.push("--".to_string());
                wrapped.extend(cmd.iter().cloned());
                wrapped
            } else {
                if wrap_memory_limit.is_some() {
                    warn!(
                        "--memory-limit requested but systemd-run not available; spawning without cgroup limits"
                    );
                }
                cmd.clone()
            };

            let spawn_env = pty::SpawnEnv { vars: env_vars };
            match pty::spawn_with_env(
                &effective_cmd,
                rows,
                cols,
                &spawn_env,
                resolved_cwd.as_deref(),
            ) {
                Ok(pty_process) => {
                    let pid = pty_process.pid.as_raw() as u32;
                    let agent = Agent::new(
                        id.clone(),
                        cmd.clone(),
                        resolved_cwd,
                        labels.clone(),
                        limits,
                        pty_process,
                        rows,
                        cols,
                        no_resize,
                        record,
                    );
                    let incarnation = agent.incarnation;
                    mgr.add(agent);
                    info!(%id, %pid, ?labels, ?limits, "Spawned agent");

                    // Publish spawn event
                    let _ = event_tx.send(AgentEvent::new(
                        incarnation,
                        Event::AgentSpawned {
                            id: id.clone(),
                            pid,
                            command: cmd,
                            labels,
                        },
                    ));

                    Response::Spawned { id, pid }
                }
                Err(e) => Response::error(format!("spawn failed: {e}")),
            }
        }

        Request::List { labels } => {
            let mgr = manager.lock().await;
            let agents: Vec<AgentInfo> = mgr
                .list()
                .filter(|agent| labels.is_empty() || agent.has_labels(&labels))
                .map(|agent| {
                    let elapsed = agent.started_at.elapsed();
                    let now_millis = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let started_at = now_millis.saturating_sub(elapsed.as_millis() as u64);

                    let rss_bytes = if agent.is_running() {
                        get_process_tree_rss(agent.pid())
                    } else {
                        None
                    };

                    AgentInfo {
                        id: agent.id.clone(),
                        pid: agent.pid(),
                        state: match agent.state {
                            InternalAgentState::Running => AgentState::Running,
                            InternalAgentState::Exited { .. } => AgentState::Exited,
                        },
                        command: agent.command.clone(),
                        cwd: agent.cwd.clone(),
                        labels: agent.labels.clone(),
                        size: agent.screen.size(),
                        started_at,
                        exit_code: agent.exit_code(),
                        exit_reason: agent.exit_reason,
                        limits: agent.limits,
                        no_resize: agent.no_resize,
                        rss_bytes,
                    }
                })
                .collect();
            Response::Agents { agents }
        }

        Request::Kill {
            id,
            labels,
            all,
            signal,
            proc_filter,
        } => {
            // Validate signal number - only allow standard signals (1-31)
            // Real-time signals (32-64) and invalid numbers are rejected
            if !(1..=31).contains(&signal) {
                return Response::error(format!("invalid signal number: {signal} (must be 1-31)"));
            }

            let mgr = manager.lock().await;

            let targets = match resolve_targets(
                &mgr,
                id.as_deref(),
                all,
                &labels,
                proc_filter.as_deref(),
                "no running agents to kill",
            ) {
                Ok(targets) => targets,
                Err(e) => return Response::error(e),
            };

            let sig = Signal::try_from(signal).unwrap_or(Signal::SIGTERM);
            let mut errors = Vec::new();
            let mut killed = 0;

            for target_id in targets {
                if let Some(agent) = mgr.get(&target_id) {
                    // Check if agent already exited
                    if !agent.is_running() {
                        info!(%target_id, "Agent already exited, nothing to kill");
                        continue;
                    }
                    match agent.pty.signal(sig) {
                        Ok(()) => {
                            info!(%target_id, ?sig, "Sent signal to agent");
                            killed += 1;
                        }
                        Err(e) => {
                            errors.push(format!("{target_id}: {e}"));
                        }
                    }
                }
            }

            if !errors.is_empty() {
                Response::error(format!("failed to kill some agents: {}", errors.join(", ")))
            } else if let (0, Some(id)) = (killed, &id) {
                Response::error(format!("agent not found: {id}"))
            } else {
                Response::Ok
            }
        }

        Request::Send {
            id,
            labels,
            all,
            proc_filter,
            data,
            newline,
            enter,
            submit_delay_ms,
            paste,
        } => {
            let selector_used = all || !labels.is_empty() || proc_filter.is_some();

            // The submit key goes out in its own write(2), after a pause, so
            // the TUI sees a keypress rather than a newline buried in a pasted
            // burst. See DEFAULT_SUBMIT_DELAY_MS.
            let mut submit_key = Vec::new();
            if newline {
                submit_key.push(b'\n');
            }
            if enter {
                submit_key.push(b'\r');
            }

            let body = if paste {
                wrap_bracketed_paste(&data)
            } else {
                data.clone().into_bytes()
            };

            let recorded = if submit_key.is_empty() {
                data.clone()
            } else {
                format!("{data}\n")
            };

            // Collect fds and write locks, then release the manager lock before
            // writing: the writes below can block on a full PTY buffer, and
            // draining that buffer needs this same lock.
            let (targets, mut results) = match collect_send_targets(
                manager,
                id.as_deref(),
                all,
                &labels,
                proc_filter.as_deref(),
                selector_used,
                "send",
                &recorded,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => return Response::error(e),
            };

            let delay = submit_delay_ms.unwrap_or(crate::protocol::DEFAULT_SUBMIT_DELAY_MS);
            results
                .extend(fan_out_writes(targets, Arc::new(body), Arc::new(submit_key), delay).await);

            send_response(results, selector_used)
        }

        Request::SendBytes {
            id,
            labels,
            all,
            proc_filter,
            data,
        } => {
            let selector_used = all || !labels.is_empty() || proc_filter.is_some();
            let recorded = hex::encode(&data);

            let (targets, mut results) = match collect_send_targets(
                manager,
                id.as_deref(),
                all,
                &labels,
                proc_filter.as_deref(),
                selector_used,
                "send_bytes",
                &recorded,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => return Response::error(e),
            };

            results.extend(fan_out_writes(targets, Arc::new(data), Arc::new(Vec::new()), 0).await);

            send_response(results, selector_used)
        }

        Request::Tail {
            id,
            lines,
            follow: _,
        } => {
            let mgr = manager.lock().await;
            if let Some(agent) = mgr.get(&id) {
                let data = agent.transcript.tail_lines(lines);
                let exited = !agent.is_running();
                Response::Output { data, exited }
            } else {
                Response::error(format!("agent not found: {id}"))
            }
        }

        Request::Dump { id, since, format } => {
            let mgr = manager.lock().await;
            if let Some(agent) = mgr.get(&id) {
                let entries: Vec<TranscriptEntry> = if let Some(ts) = since {
                    agent
                        .transcript
                        .since(ts)
                        .into_iter()
                        .map(|e| TranscriptEntry {
                            timestamp: e.timestamp,
                            data: e.data.clone(),
                        })
                        .collect()
                } else {
                    agent
                        .transcript
                        .all()
                        .map(|e| TranscriptEntry {
                            timestamp: e.timestamp,
                            data: e.data.clone(),
                        })
                        .collect()
                };

                match format {
                    DumpFormat::Jsonl => Response::Transcript { entries },
                    DumpFormat::Text => {
                        let data: Vec<u8> = entries.iter().flat_map(|e| e.data.clone()).collect();
                        let exited = !agent.is_running();
                        Response::Output { data, exited }
                    }
                }
            } else {
                Response::error(format!("agent not found: {id}"))
            }
        }

        Request::Snapshot { id, strip_colors } => {
            let mgr = manager.lock().await;
            if let Some(agent) = mgr.get(&id) {
                let content = if strip_colors {
                    agent.screen.snapshot()
                } else {
                    agent.screen.contents_formatted()
                };
                let cursor = agent.screen.cursor_position();
                let size = agent.screen.size();
                Response::Snapshot {
                    content,
                    cursor,
                    size,
                }
            } else {
                Response::error(format!("agent not found: {id}"))
            }
        }

        Request::Attach { id, .. } => {
            // Attach is handled specially in handle_connection
            // If we get here, something went wrong
            let mgr = manager.lock().await;
            if mgr.get(&id).is_some() {
                Response::error("attach request should not reach handle_request")
            } else {
                Response::error(format!("agent not found: {id}"))
            }
        }

        Request::Events { .. } => {
            // Events is handled specially in handle_connection
            // If we get here, something went wrong
            Response::error("events request should not reach handle_request")
        }

        Request::Resize {
            id,
            rows,
            cols,
            clear_transcript,
        } => {
            // Validate dimensions to prevent crashes or resource exhaustion
            const MIN_SIZE: u16 = 1;
            const MAX_SIZE: u16 = 500;
            if !(MIN_SIZE..=MAX_SIZE).contains(&rows) || !(MIN_SIZE..=MAX_SIZE).contains(&cols) {
                return Response::error(format!(
                    "invalid dimensions: {cols}x{rows} (must be {MIN_SIZE}-{MAX_SIZE})"
                ));
            }

            let mut mgr = manager.lock().await;
            if let Some(agent) = mgr.get_mut(&id) {
                // Resize the PTY
                if let Err(e) = agent.pty.resize(rows, cols) {
                    return Response::error(format!("resize failed: {e}"));
                }
                // Update the screen model
                agent.screen.resize(rows, cols);
                // Optionally clear transcript (useful for view mode to avoid
                // displaying output rendered at old size)
                if clear_transcript {
                    agent.transcript.clear();
                    // Mark screen as recently cleared to avoid sending stale initial render in attach
                    agent.screen_cleared_at = Some(std::time::Instant::now());
                    // Send SIGWINCH to force child process to redraw its UI
                    // This is critical for TUI programs like htop that need to redraw after transcript clear
                    if let Err(e) = agent.pty.signal(nix::sys::signal::Signal::SIGWINCH) {
                        warn!(%id, "Failed to send SIGWINCH after transcript clear: {e}");
                    }
                    info!(%id, %rows, %cols, "Resized agent and cleared transcript");
                } else {
                    info!(%id, %rows, %cols, "Resized agent");
                }
                Response::Ok
            } else {
                Response::error(format!("agent not found: {id}"))
            }
        }

        Request::GetRecording { id } => {
            let mgr = manager.lock().await;
            if let Some(agent) = mgr.get(&id) {
                if agent.recording {
                    Response::Recording {
                        agent_id: id,
                        commands: agent.recorded_commands.clone(),
                    }
                } else {
                    Response::error(format!("recording not enabled for agent: {id}"))
                }
            } else {
                Response::error(format!("agent not found: {id}"))
            }
        }

        Request::GetEnv { id } => {
            let mgr = manager.lock().await;
            if let Some(agent) = mgr.get(&id) {
                if agent.is_running() {
                    let pid = agent.pid();
                    drop(mgr); // Release lock before I/O
                    match read_proc_environ(pid) {
                        Ok(env) => Response::AgentEnv { id, env },
                        Err(e) => {
                            Response::error(format!("failed to read environment for {id}: {e}"))
                        }
                    }
                } else {
                    Response::error(format!(
                        "agent {id} has exited — environment no longer available"
                    ))
                }
            } else {
                Response::error(format!("agent not found: {id}"))
            }
        }

        Request::Shutdown => {
            info!("Shutdown requested");
            // TODO: Actually trigger shutdown
            Response::Ok
        }
    }
}

/// Handle attach mode - streaming I/O between client and agent PTY.
#[instrument(skip(reader, writer, manager, event_tx))]
async fn handle_attach<W: asupersync::io::AsyncWrite + Unpin>(
    agent_id: String,
    readonly: bool,
    framing: Option<crate::protocol::AttachFraming>,
    mut reader: OwnedReadHalf,
    mut writer: W,
    manager: &Arc<Mutex<AgentManager>>,
    event_tx: &broadcast::Sender<AgentEvent>,
) -> Result<(), ServerError> {
    // Check if agent exists, get initial info, and mark as attached
    let (size, incarnation, claimed_attached) = {
        let mut mgr = manager.lock().await;
        if let Some(agent) = mgr.get_mut(&agent_id) {
            if !agent.is_running() {
                let response = Response::error(format!("agent {agent_id} has exited"));
                let mut json = serde_json::to_string(&response)
                    .expect("Response serialization should never fail");
                json.push('\n');
                writer.write_all(json.as_bytes()).await.ok();
                return Ok(());
            }
            // Mark agent as attached so pty_reader_task skips it
            let claimed_attached = !agent.attached;
            agent.attached = true;
            (agent.screen.size(), agent.incarnation, claimed_attached)
        } else {
            let response = Response::error(format!("agent not found: {agent_id}"));
            let mut json =
                serde_json::to_string(&response).expect("Response serialization should never fail");
            json.push('\n');
            writer.write_all(json.as_bytes()).await.ok();
            return Ok(());
        }
    };

    // Every fallible handshake write must return through owner-bound cleanup.
    // Keep the original I/O error and do not manufacture an exit notification.
    let handshake = async {
        // Send AttachStarted response
        let response = Response::AttachStarted {
            id: agent_id.clone(),
            size,
            framing,
        };
        let mut json =
            serde_json::to_string(&response).expect("Response serialization should never fail");
        json.push('\n');
        writer
            .write_all(json.as_bytes())
            .await
            .map_err(ServerError::Io)?;

        info!("Attach started for agent {agent_id}");

        // Send initial screen render so the client starts with correct display state
        // This is critical for TUI programs that use incremental updates.
        // However, skip sending if the screen was recently cleared (within 1s) to avoid
        // showing stale data while the child process redraws after SIGWINCH.
        {
            let mgr = manager.lock().await;
            if let Some(agent) = mgr
                .get(&agent_id)
                .filter(|agent| agent.incarnation == incarnation)
            {
                let recently_cleared = agent
                    .screen_cleared_at
                    .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1));

                if recently_cleared {
                    // Screen was just cleared, send a simple clear instead of stale content
                    info!("Screen recently cleared, sending clear screen instead of stale render");
                    drop(mgr);
                    write_attach_data(&mut writer, b"\x1b[2J\x1b[H", framing).await?;
                    writer.flush().await.map_err(ServerError::Io)?;
                } else {
                    // Normal case: send full screen render
                    let initial_screen = agent.screen.render_full_screen();
                    info!(
                        "Sending initial screen render: {} bytes",
                        initial_screen.len()
                    );
                    drop(mgr); // Release lock before async write
                    write_attach_data(&mut writer, &initial_screen, framing).await?;
                    writer.flush().await.map_err(ServerError::Io)?;
                    info!("Initial screen render sent");
                }
            }
        }

        Ok::<(), ServerError>(())
    }
    .await;
    if let Err(error) = handshake {
        if claimed_attached {
            complete_attach(
                &agent_id,
                incarnation,
                &AttachEndReason::Error {
                    message: error.to_string(),
                },
                manager,
                event_tx,
            )
            .await;
        }
        return Err(error);
    }

    // Run the I/O bridge
    let result = run_attach_bridge(
        &agent_id,
        incarnation,
        readonly,
        framing,
        &mut reader,
        &mut writer,
        manager,
    )
    .await;

    let end_reason = match &result {
        Ok(outcome) => outcome.reason.clone(),
        Err(e) => AttachEndReason::Error {
            message: e.to_string(),
        },
    };
    complete_attach(&agent_id, incarnation, &end_reason, manager, event_tx).await;

    // Publish the known reaped exit before any final socket backpressure. The
    // bounded tail is still delivered before the terminal frame when possible.
    if let Ok(outcome) = &result
        && let Err(error) = write_attach_data(&mut writer, &outcome.final_data, framing).await
    {
        debug!(%error, "final attach output delivery failed after reap");
    }

    if framing.is_some() {
        let payload = serde_json::to_vec(&end_reason).expect("attach reason serialization");
        write_attach_frame(&mut writer, crate::attach_stream::END, &payload)
            .await
            .ok();
    } else {
        let response = Response::AttachEnded { reason: end_reason };
        let mut json =
            serde_json::to_string(&response).expect("Response serialization should never fail");
        json.push('\n');
        writer.write_all(json.as_bytes()).await.ok();
    }

    info!("Attach ended for agent {}", agent_id);

    result.map(|_| ())
}

/// A name can be reused between observing an exit and completing attach.
/// Cleanup and delivery must remain bound to the original incarnation.
async fn complete_attach(
    agent_id: &str,
    incarnation: u64,
    end_reason: &AttachEndReason,
    manager: &Arc<Mutex<AgentManager>>,
    event_tx: &broadcast::Sender<AgentEvent>,
) {
    {
        let mut mgr = manager.lock().await;
        if let Some(agent) = mgr
            .get_mut(agent_id)
            .filter(|agent| agent.incarnation == incarnation)
        {
            agent.attached = false;
        }
    }

    // Publish exit event outside the lock to avoid holding it during broadcast
    // (pty_reader_task skips attached agents, so we must publish here)
    if let AttachEndReason::AgentExited { exit_code } = end_reason {
        let _ = event_tx.send(AgentEvent::new(
            incarnation,
            Event::AgentExited {
                id: agent_id.to_string(),
                exit_code: *exit_code,
            },
        ));
    }
}

/// Handle event streaming - subscribe to agent lifecycle events.
#[instrument(skip(writer, event_tx, manager))]
async fn handle_events(
    filter: Vec<String>,
    include_output: bool,
    replay_exits: bool,
    mut writer: OwnedWriteHalf,
    event_tx: &broadcast::Sender<AgentEvent>,
    manager: &Arc<Mutex<AgentManager>>,
) -> Result<(), ServerError> {
    // Subscribe and inspect terminal state under the same lock used by state
    // transitions. An exit is either in this snapshot or in the receiver.
    let replay_exits = replay_exits && !filter.is_empty();
    let (mut event_rx, mut pending) = {
        let mgr = manager.lock().await;
        let rx = event_tx.subscribe();
        let exits = if replay_exits {
            terminal_events(&mgr, &filter)
        } else {
            vec![]
        };
        (rx, std::collections::VecDeque::from(exits))
    };
    // One high-water mark per filtered name, not a set of historical exits.
    let mut delivered = std::collections::HashMap::new();

    info!(?filter, %include_output, "Events subscription started");

    loop {
        let next = if let Some(event) = pending.pop_front() {
            Ok(event)
        } else {
            event_rx.recv().await
        };
        match next {
            Ok(AgentEvent { incarnation, event }) => {
                // Filter by agent ID if specified
                let agent_id = match &event {
                    Event::AgentSpawned { id, .. }
                    | Event::AgentOutput { id, .. }
                    | Event::AgentExited { id, .. } => id,
                };

                // Skip if not in filter (unless filter is empty = all)
                if !filter.is_empty() && !filter.contains(agent_id) {
                    continue;
                }

                // Skip output events if not requested
                if !include_output && matches!(event, Event::AgentOutput { .. }) {
                    continue;
                }
                if replay_exits && let Event::AgentExited { id, .. } = &event {
                    let credited = delivered.entry(id.clone()).or_insert(0);
                    if incarnation <= *credited {
                        continue;
                    }
                    *credited = incarnation;
                }

                // Send event to client
                let response = Response::Event(event);
                let mut json = serde_json::to_string(&response)
                    .expect("Response serialization should never fail");
                json.push('\n');

                if writer.write_all(json.as_bytes()).await.is_err() {
                    // Client disconnected
                    debug!("Events client disconnected");
                    break;
                }
            }
            Err(broadcast::error::RecvError::Closed) => {
                // Channel closed (server shutting down)
                debug!("Events channel closed");
                break;
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                // We missed some events - log but continue
                warn!("Events subscriber lagged, missed {n} events");
                if replay_exits {
                    let mgr = manager.lock().await;
                    pending.extend(terminal_events(&mgr, &filter));
                }
            }
            Err(broadcast::error::RecvError::Cancelled) => {
                debug!("Events recv cancelled");
                break;
            }
            Err(broadcast::error::RecvError::PolledAfterCompletion) => {
                debug!("Events recv polled after completion");
                break;
            }
        }
    }

    info!("Events subscription ended");
    Ok(())
}

/// Only finite ID filters can request replay: this bounds per-stream dedup state
/// and avoids replaying historical lifecycle events to dashboards.
fn terminal_events(manager: &AgentManager, filter: &[String]) -> Vec<AgentEvent> {
    filter
        .iter()
        .filter_map(|id| {
            let agent = manager.get(id)?;
            agent.exit_code().map(|code| {
                AgentEvent::new(
                    agent.incarnation,
                    Event::AgentExited {
                        id: id.clone(),
                        exit_code: Some(code),
                    },
                )
            })
        })
        .collect()
}

struct AttachOutcome {
    reason: AttachEndReason,
    final_data: Vec<u8>,
}

impl From<AttachEndReason> for AttachOutcome {
    fn from(reason: AttachEndReason) -> Self {
        Self {
            reason,
            final_data: Vec::new(),
        }
    }
}

/// Run the attach mode I/O bridge.
///
/// Note on FD safety: We don't pass `pty_fd` as a parameter anymore. Instead, we
/// always get the fd from the agent while holding the manager lock. This ensures
/// the fd is valid because the Agent (and its `PtyProcess`) cannot be dropped while
/// we hold the lock.
async fn run_attach_bridge<W: asupersync::io::AsyncWrite + Unpin>(
    agent_id: &str,
    incarnation: u64,
    readonly: bool,
    framing: Option<crate::protocol::AttachFraming>,
    reader: &mut OwnedReadHalf,
    writer: &mut W,
    manager: &Arc<Mutex<AgentManager>>,
) -> Result<AttachOutcome, ServerError> {
    let mut input_buf = [0u8; 4096];
    let mut output_buf = [0u8; 4096];

    // Create a ticker for polling the PTY
    let mut poll_interval = crate::runtime::time::interval(Duration::from_millis(10));

    loop {
        crate::runtime::select! {
            // Read input from client (always read to prevent buffer deadlock,
            // but only forward to PTY in read-write mode)
            result = reader.read(&mut input_buf) => {
                match result {
                    Ok(0) => {
                        // Client disconnected - treat as detach
                        debug!("Client disconnected during attach");
                        return Ok(AttachEndReason::Detached.into());
                    }
                    Ok(n) => {
                        if !readonly {
                            // Get fd while holding lock to ensure it's valid
                            let mgr = manager.lock().await;
                            if let Some(agent) = mgr.get(agent_id).filter(|agent| agent.incarnation == incarnation) {
                                if let Err(e) = nix::unistd::write(&agent.pty.master, &input_buf[..n]) {
                                    warn!("Failed to write to PTY: {e}");
                                    return Ok(AttachEndReason::Error {
                                        message: format!("PTY write error: {e}"),
                                    }.into());
                                }
                            } else {
                                return Ok(AttachEndReason::Error {
                                    message: "agent no longer exists".to_string(),
                                }.into());
                            }
                        }
                        // In readonly mode, discard input (drain buffer to prevent deadlock)
                    }
                    Err(e) => {
                        return Err(ServerError::Io(e));
                    }
                }
            }

            // Poll PTY for output
            () = poll_interval.tick() => {
                // Hold lock while accessing agent and its fd
                let mut mgr = manager.lock().await;
                if let Some(agent) = mgr.get_mut(agent_id).filter(|agent| agent.incarnation == incarnation) {
                    // Check for exit
                    if let Ok(Some(code)) = agent.pty.try_wait() {
                        agent.record_exit(code);
                        let final_data = drain_attach_output(agent);
                        return Ok(AttachOutcome { reason: AttachEndReason::AgentExited { exit_code: Some(code) }, final_data });
                    }

                    if !agent.is_running() {
                        return Ok(AttachEndReason::AgentExited {
                            exit_code: agent.exit_code(),
                        }.into());
                    }

                    // Read from PTY - fd is valid because we hold lock
                    match nix::unistd::read(&agent.pty.master, &mut output_buf) {
                        Ok(n) if n > 0 => {
                            let data = &output_buf[..n];
                            // Update transcript and screen
                            agent.transcript.append(data);
                            agent.screen.process(data);
                            // Send to client
                            drop(mgr); // Release lock before async write
                            write_attach_data(writer, data, framing).await?;
                        }
                        // No data available (empty read or EAGAIN)
                        Ok(_) | Err(nix::Error::EAGAIN) => {}
                        Err(nix::Error::EIO) => {
                            // PTY closed - agent probably exited
                            if let Ok(Some(code)) = agent.pty.try_wait() {
                                agent.record_exit(code);
                                return Ok(AttachEndReason::AgentExited { exit_code: Some(code) }.into());
                            }
                        }
                        Err(e) => {
                            warn!("PTY read error: {e}");
                        }
                    }
                } else {
                    // Agent was removed
                    return Ok(AttachEndReason::Error {
                        message: "agent no longer exists".to_string(),
                    }.into());
                }
            }
        }
    }
}

/// Drain only already-available bytes after reaping. A descendant can keep the
/// slave open, so neither an EOF wait nor an unbounded read loop is safe here.
fn drain_attach_output(agent: &mut Agent) -> Vec<u8> {
    const BUDGET: usize = 64 * 1024;
    let mut result = Vec::new();
    let mut buf = [0u8; 4096];
    // Both syscall count and bytes are bounded, even if a descendant keeps
    // producing tiny writes after the direct child has exited.
    for _ in 0..BUDGET / buf.len() {
        let available = (BUDGET - result.len()).min(buf.len());
        match nix::unistd::read(&agent.pty.master, &mut buf[..available]) {
            Ok(n) if n > 0 => {
                agent.transcript.append(&buf[..n]);
                agent.screen.process(&buf[..n]);
                result.extend_from_slice(&buf[..n]);
            }
            _ => break,
        }
    }
    result
}

async fn write_attach_frame<W: asupersync::io::AsyncWrite + Unpin>(
    writer: &mut W,
    tag: u8,
    payload: &[u8],
) -> Result<(), ServerError> {
    if payload.len() > crate::attach_stream::MAX_PAYLOAD {
        return Err(ServerError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "attach payload exceeds frame limit",
        )));
    }
    writer
        .write_all(&crate::attach_stream::header(tag, payload.len()))
        .await
        .map_err(ServerError::Io)?;
    writer.write_all(payload).await.map_err(ServerError::Io)
}

async fn write_attach_data<W: asupersync::io::AsyncWrite + Unpin>(
    writer: &mut W,
    data: &[u8],
    framing: Option<crate::protocol::AttachFraming>,
) -> Result<(), ServerError> {
    if framing.is_some() {
        for chunk in data.chunks(crate::attach_stream::MAX_PAYLOAD) {
            write_attach_frame(writer, crate::attach_stream::DATA, chunk).await?;
        }
        Ok(())
    } else {
        writer.write_all(data).await.map_err(ServerError::Io)
    }
}

/// Background task that reads from PTY masters and updates transcripts/screens.
async fn pty_reader_task(
    manager: Arc<Mutex<AgentManager>>,
    event_tx: broadcast::Sender<AgentEvent>,
) {
    use crate::runtime::time::{Duration, interval};

    let mut poll_interval = interval(Duration::from_millis(10));

    loop {
        poll_interval.tick().await;

        let mut mgr = manager.lock().await;
        let ids: Vec<String> = mgr.list().map(|a| a.id.clone()).collect();

        for id in ids {
            if let Some(agent) = mgr.get_mut(&id) {
                if !agent.is_running() {
                    continue;
                }

                // Check for timeout
                if agent.is_timed_out() {
                    if !agent.sigterm_sent {
                        // First, send SIGTERM for graceful shutdown
                        info!(%id, "Agent timeout - sending SIGTERM");
                        let _ = agent.pty.signal(Signal::SIGTERM);
                        agent.sigterm_sent = true;
                        agent.sigterm_sent_at = Some(std::time::Instant::now());
                    } else if agent.should_sigkill() {
                        // Grace period expired, send SIGKILL
                        info!(%id, "Agent timeout grace period expired - sending SIGKILL");
                        let _ = agent.pty.signal(Signal::SIGKILL);
                    }
                }

                // Enforce deadlines even while attached. Only the attach
                // bridge may read or reap an attached PTY, so defer those
                // operations until after applying the timeout signals.
                if agent.attached {
                    continue;
                }

                // Try to read from the PTY master
                let mut buf = [0u8; 4096];

                // Non-blocking read
                match nix::unistd::read(&agent.pty.master, &mut buf) {
                    Ok(n) if n > 0 => {
                        let data = &buf[..n];
                        agent.transcript.append(data);
                        agent.screen.process(data);

                        // Publish output event
                        let _ = event_tx.send(AgentEvent::new(
                            agent.incarnation,
                            Event::AgentOutput {
                                id: id.clone(),
                                data: data.to_vec(),
                            },
                        ));
                    }
                    // No data available (empty read or EAGAIN/EWOULDBLOCK)
                    Ok(_) | Err(nix::Error::EAGAIN) => {}
                    Err(nix::Error::EIO) => {
                        // PTY closed - child probably exited
                        if let Ok(Some(code)) = agent.pty.try_wait() {
                            agent.record_exit(code);
                            info!(%id, %code, exit_reason = ?agent.exit_reason, "Agent exited");

                            // Publish exit event
                            let _ = event_tx.send(AgentEvent::new(
                                agent.incarnation,
                                Event::AgentExited {
                                    id: id.clone(),
                                    exit_code: Some(code),
                                },
                            ));
                        }
                    }
                    Err(e) => {
                        warn!(%id, %e, "PTY read error");
                    }
                }

                // Check if child exited
                if agent.is_running()
                    && let Ok(Some(code)) = agent.pty.try_wait()
                {
                    agent.record_exit(code);
                    info!(%id, %code, exit_reason = ?agent.exit_reason, "Agent exited");

                    // Publish exit event
                    let _ = event_tx.send(AgentEvent::new(
                        agent.incarnation,
                        Event::AgentExited {
                            id: id.clone(),
                            exit_code: Some(code),
                        },
                    ));
                }
            }
        }
    }
}

/// Read /proc/<pid>/environ and return parsed key-value pairs.
fn read_proc_environ(pid: u32) -> Result<Vec<(String, String)>, std::io::Error> {
    let path = format!("/proc/{pid}/environ");
    let data = std::fs::read(&path)?;
    let mut env = Vec::new();
    for entry in data.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(entry);
        if let Some((key, value)) = s.split_once('=') {
            env.push((key.to_string(), value.to_string()));
        }
    }
    env.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(env)
}

/// Get the total RSS (resident set size) in bytes for a process and all its descendants.
/// Walks /proc/<pid>/task/*/children recursively.
fn get_process_tree_rss(pid: u32) -> Option<u64> {
    let mut total_rss: u64 = 0;
    let mut stack = vec![pid];
    let page_size = crate::sys::page_size();

    while let Some(p) = stack.pop() {
        // Read RSS from /proc/<pid>/stat (field 24, 0-indexed 23)
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) {
            // Fields after comm (which may contain spaces/parens) start after the last ')'
            if let Some(after_comm) = stat.rfind(')') {
                let fields: Vec<&str> = stat[after_comm + 2..].split_whitespace().collect();
                // RSS is field index 21 after the comm section (field 24 overall, minus pid/comm/state = index 21)
                if let Some(rss_pages) = fields.get(21).and_then(|s| s.parse::<u64>().ok()) {
                    total_rss += rss_pages * page_size;
                }
            }
        }
        // Find children via /proc/<pid>/task/*/children
        let task_path = format!("/proc/{p}/task");
        if let Ok(tasks) = std::fs::read_dir(&task_path) {
            for task in tasks.flatten() {
                let children_path = task.path().join("children");
                if let Ok(children) = std::fs::read_to_string(&children_path) {
                    for child_pid in children.split_whitespace() {
                        if let Ok(cpid) = child_pid.parse::<u32>() {
                            stack.push(cpid);
                        }
                    }
                }
            }
        }
    }

    if total_rss > 0 { Some(total_rss) } else { None }
}

/// Check if a server is running by trying to connect.
pub async fn is_server_running(socket_path: &Path) -> bool {
    UnixStream::connect(socket_path).await.is_ok()
}

/// RAII guard that sets a process-wide umask and restores the previous value
/// on drop. Used to bracket a single syscall that creates an inode (bind,
/// open, mkdir) so its mode is not subject to the ambient umask.
///
/// Note: `umask(2)` is process-global, not thread-local. Callers must ensure
/// no other thread in the process is creating files inside the guard's
/// lifetime. In this server it is used once during startup before any PTY
/// task is spawned.
#[cfg(unix)]
struct UmaskGuard(nix::sys::stat::Mode);

#[cfg(unix)]
impl UmaskGuard {
    fn new(mask: libc::mode_t) -> Self {
        let mode = nix::sys::stat::Mode::from_bits_truncate(mask);
        Self(nix::sys::stat::umask(mode))
    }
}

#[cfg(unix)]
impl Drop for UmaskGuard {
    fn drop(&mut self) {
        nix::sys::stat::umask(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PASTE_END, PASTE_START};

    struct HandshakeFailureWriter {
        writes: usize,
        fail_write: Option<usize>,
        fail_flush: bool,
        release: Option<Arc<std::sync::atomic::AtomicBool>>,
        stall_at_write: Option<usize>,
        captured: Option<Arc<std::sync::Mutex<Vec<u8>>>>,
    }

    /// Bound fixture completion by real time, polling at a finite 10ms cadence.
    /// This also keeps test-owner timer servicing independent of a long join.
    async fn wall_bounded_fixture<F: std::future::Future>(
        future: F,
        timeout: Duration,
    ) -> Option<F::Output> {
        let deadline = Instant::now() + timeout;
        let mut future = std::pin::pin!(future);
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            crate::runtime::select! {
                output = &mut future => { return Some(output); }
                () = crate::runtime::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    }

    impl asupersync::io::AsyncWrite for HandshakeFailureWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self
                .release
                .as_ref()
                .is_some_and(|release| !release.load(std::sync::atomic::Ordering::Acquire))
                && self
                    .stall_at_write
                    .is_none_or(|write| self.writes + 1 >= write)
            {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            self.writes += 1;
            std::task::Poll::Ready(if self.fail_write == Some(self.writes) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected handshake write",
                ))
            } else {
                if let Some(captured) = &self.captured {
                    captured
                        .lock()
                        .expect("test writer capture")
                        .extend_from_slice(bytes);
                }
                Ok(bytes.len())
            })
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(if self.fail_flush {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected handshake flush",
                ))
            } else {
                Ok(())
            })
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Only signal this exact unreaped child; ECHILD means it is already reaped.
    struct AttachChildCleanup(nix::unistd::Pid);

    #[test]
    fn final_output_write_failure_still_publishes_reaped_exit_once() {
        run_final_output_fixture(false);
    }

    #[test]
    fn final_output_backpressure_cannot_delay_known_exit_publication() {
        run_final_output_fixture(true);
    }

    fn run_final_output_fixture(stalled: bool) {
        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .build()
            .expect("final output runtime");
        let handle = runtime.handle();
        runtime.block_on(handle.spawn(async move {
            let command = vec!["sh".into(), "-c".into(), "printf FINAL_BYTE; exit 3".into()];
            let process = pty::spawn(&command, 24, 80).expect("real final-output child");
            let _cleanup = AttachChildCleanup(process.pid);
            // Observe zombie state WITHOUT reaping: the production bridge must
            // do the real try_wait and record_exit itself. The final bytes are
            // already queued before either initial-screen or bridge writes.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let stat = std::fs::read_to_string(format!("/proc/{}/stat", process.pid))
                    .expect("owned child stat");
                if stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, fields)| fields.starts_with('Z'))
                {
                    break;
                }
                assert!(Instant::now() < deadline, "child zombie deadline");
                std::thread::sleep(Duration::from_millis(1));
            }
            let agent = Agent::new(
                "final-failure".into(),
                command,
                None,
                vec![],
                None,
                process,
                24,
                80,
                false,
                false,
            );
            let incarnation = agent.incarnation;
            let manager = Arc::new(Mutex::new(AgentManager::new()));
            manager.lock().await.add(agent);
            let socket = std::env::temp_dir().join(format!(
                "vessel-final-failure-{}-{stalled}.sock",
                std::process::id()
            ));
            let listener = crate::runtime::net::bind_unix_listener(&socket)
                .await
                .expect("final-output listener");
            let _client = UnixStream::connect(&socket)
                .await
                .expect("keep input peer alive");
            let (server, _) = listener.accept().await.expect("server peer");
            let (reader, _) = server.into_split();
            let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
            let writer = HandshakeFailureWriter {
                writes: 0,
                fail_write: (!stalled).then_some(4),
                fail_flush: false,
                release: stalled.then(|| release.clone()),
                stall_at_write: Some(4),
                captured: Some(captured.clone()),
            };
            let (tx, mut rx) = broadcast::channel(16);
            let operation = handle_attach(
                "final-failure".into(),
                false,
                Some(crate::protocol::AttachFraming::LengthPrefixedV1),
                reader,
                writer,
                &manager,
                &tx,
            );
            let observe_exit = async {
                let event = rx.recv().await.expect("authoritative lifecycle event");
                assert!(!release.load(std::sync::atomic::Ordering::Acquire));
                if stalled {
                    // Only ack plus initial-screen frame have been accepted;
                    // final DATA remains blocked until the event is observed.
                    assert!(
                        !String::from_utf8_lossy(&captured.lock().expect("capture before release"))
                            .contains("FINAL_BYTE")
                    );
                }
                release.store(true, std::sync::atomic::Ordering::Release);
                event
            };
            let (result, event) = Box::pin(wall_bounded_fixture(
                futures::future::join(operation, observe_exit),
                Duration::from_secs(3),
            ))
            .await
            .expect("bridge completion deadline");
            result.expect("known exit survives failed final data write");
            let mgr = manager.lock().await;
            let agent = mgr.get("final-failure").expect("agent retained");
            assert_eq!(agent.exit_code(), Some(3));
            assert!(!agent.attached);
            assert!(String::from_utf8_lossy(&agent.transcript.all_bytes()).contains("FINAL_BYTE"));
            drop(mgr);
            assert_eq!(event.incarnation, incarnation);
            assert!(matches!(
                event.event,
                Event::AgentExited {
                    exit_code: Some(3),
                    ..
                }
            ));
            assert!(
                wall_bounded_fixture(rx.recv(), Duration::from_millis(30))
                    .await
                    .is_none(),
                "no duplicate exit"
            );
            if stalled {
                let bytes = captured.lock().expect("captured output");
                let newline = bytes
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .expect("ack delimiter");
                let mut input = &bytes[newline + 1..];
                let mut decoder = crate::attach_stream::Decoder::default();
                let mut data = Vec::new();
                let mut end = None;
                while !input.is_empty() {
                    match decoder.next(&mut input).expect("valid final wire") {
                        Some(crate::attach_stream::Frame::Data(bytes)) => {
                            assert!(end.is_none(), "DATA must precede terminal frame");
                            data.extend(bytes);
                        }
                        Some(crate::attach_stream::Frame::End(reason)) => {
                            assert!(end.is_none(), "one terminal frame");
                            end = Some(reason);
                        }
                        None => panic!("complete writer capture cannot truncate"),
                    }
                }
                assert!(data.ends_with(b"FINAL_BYTE"));
                assert!(matches!(
                    end,
                    Some(AttachEndReason::AgentExited { exit_code: Some(3) })
                ));
            }
            drop(listener);
            assert!(!socket.exists(), "listener removes its owned socket");
        }));
    }

    impl Drop for AttachChildCleanup {
        fn drop(&mut self) {
            use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
            if matches!(
                waitpid(self.0, Some(WaitPidFlag::WNOHANG)),
                Ok(WaitStatus::StillAlive)
            ) {
                let _ = nix::sys::signal::kill(self.0, Signal::SIGKILL);
                let _ = waitpid(self.0, None);
            }
        }
    }

    fn run_handshake_failure(case: usize) {
        // The interval reader needs the fixture runtime's timer-bearing spawn
        // handle, never the process-global first block_on handle.
        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .build()
            .expect("handshake fixture runtime");
        let handle = runtime.handle();
        let fixture_handle = handle.clone();
        runtime.block_on(handle.spawn(check_handshake_failure(case, fixture_handle)));
    }

    async fn check_handshake_failure(case: usize, handle: asupersync::runtime::RuntimeHandle) {
        let timeout_case = case >= 5;
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            if timeout_case {
                "echo HANDSHAKE_OBSERVED; exec sleep 30"
            } else {
                "read line; echo HANDSHAKE_OBSERVED; sleep 0.1; exit 42"
            }
            .to_string(),
        ];
        let process = pty::spawn(&command, 24, 80).expect("spawn real handshake child");
        let _child_cleanup = AttachChildCleanup(process.pid);
        let mut agent = Agent::new(
            "handshake".into(),
            command,
            None,
            vec![],
            timeout_case.then_some(crate::protocol::ResourceLimits {
                timeout: Some(1),
                max_output: None,
            }),
            process,
            24,
            80,
            false,
            false,
        );
        if case == 2 || case == 4 {
            agent.screen_cleared_at = Some(Instant::now());
        }
        if case == 7 {
            agent.attached = true;
        }
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        manager.lock().await.add(agent);
        let socket = std::env::temp_dir().join(format!(
            "vessel-handshake-{}-{case}.sock",
            std::process::id()
        ));
        let listener = crate::runtime::net::bind_unix_listener(&socket)
            .await
            .expect("handshake listener");
        let mut client = UnixStream::connect(&socket).await.expect("handshake peer");
        let (server, _) = listener.accept().await.expect("accept handshake peer");
        let (reader, writer) = server.into_split();
        let (tx, mut rx) = broadcast::channel(16);
        let error = if case == 5 || case == 6 {
            // A real closed peer exercises the production writer, not injection.
            if case == 6 {
                client
                    .write_all(b"queued unread attach input")
                    .await
                    .expect("queue peer input before close");
            }
            drop(client);
            handle_attach(
                "handshake".into(),
                false,
                None,
                reader,
                writer,
                &manager,
                &tx,
            )
            .await
        } else {
            let injected = HandshakeFailureWriter {
                writes: 0,
                fail_write: if case <= 2 || case == 7 {
                    Some(if case == 0 || case == 7 { 1 } else { 2 })
                } else {
                    None
                },
                fail_flush: case == 3 || case == 4,
                release: None,
                stall_at_write: None,
                captured: None,
            };
            handle_attach(
                "handshake".into(),
                false,
                None,
                reader,
                injected,
                &manager,
                &tx,
            )
            .await
        }
        .expect_err("handshake must report its original write failure");
        assert!(
            matches!(&error, ServerError::Io(io) if io.kind() == std::io::ErrorKind::BrokenPipe
                || ((case == 5 || case == 6) && io.kind() == std::io::ErrorKind::ConnectionReset)),
            "unexpected handshake failure for case {case}: {error:?}"
        );
        if case < 5 || case == 7 {
            assert!(
                matches!(&error, ServerError::Io(io) if io.to_string() == if case <= 2 || case == 7 {
                "injected handshake write" } else { "injected handshake flush" })
            );
        }
        assert_eq!(
            manager
                .lock()
                .await
                .get("handshake")
                .expect("owned agent remains")
                .attached,
            case == 7,
            "only the attempt that acquired attached may release it"
        );
        assert!(
            crate::runtime::time::timeout(Duration::from_millis(30), rx.recv())
                .await
                .is_err(),
            "handshake failure must not publish a fake exit"
        );
        if case == 7 {
            // The original live owner retains the observation flag. This
            // failing second handler neither detaches it nor fabricates exit.
            assert!(
                manager
                    .lock()
                    .await
                    .get("handshake")
                    .expect("original attached owner")
                    .is_running()
            );
            drop(listener);
            assert!(!socket.exists());
            return;
        }
        let background_manager = manager.clone();
        let background_tx = tx.clone();
        let (stop_tx, mut stop_rx) = broadcast::channel(1);
        let background = handle.spawn(async move {
            crate::runtime::select! {
                () = pty_reader_task(background_manager, background_tx) => {}
                stop = stop_rx.recv() => { stop.expect("explicit reader stop"); }
            }
        });
        if !timeout_case {
            let mgr = manager.lock().await;
            nix::unistd::write(
                &mgr.get("handshake")
                    .expect("write original child")
                    .pty
                    .master,
                b"go\n",
            )
            .expect("release real child after failed handshake");
        }
        let expected_code = if timeout_case { 143 } else { 42 };
        {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "background observation and reaping resume"
                );
                // Short probes let the fixture runtime service its reader
                // interval; the independent wall-clock deadline is total.
                let Ok(event) =
                    crate::runtime::time::timeout(Duration::from_millis(10), rx.recv()).await
                else {
                    continue;
                };
                let event = event.expect("background lifecycle event");
                if let Event::AgentExited { exit_code, .. } = event.event {
                    assert_eq!(exit_code, Some(expected_code));
                    break;
                }
            }
            let mgr = manager.lock().await;
            let agent = mgr
                .get("handshake")
                .expect("terminal child remains recorded");
            assert_eq!(agent.exit_code(), Some(expected_code));
            assert_eq!(
                agent.exit_reason,
                Some(if timeout_case {
                    crate::protocol::ExitReason::Timeout
                } else {
                    crate::protocol::ExitReason::Normal
                })
            );
            assert!(
                String::from_utf8_lossy(&agent.transcript.all_bytes())
                    .contains("HANDSHAKE_OBSERVED")
            );
            drop(mgr);
            assert!(
                crate::runtime::time::timeout(Duration::from_millis(50), rx.recv())
                    .await
                    .is_err(),
                "terminal exit must be published exactly once"
            );
        }
        stop_tx.send(()).expect("stop owned background reader");
        wall_bounded_fixture(background, Duration::from_secs(2))
            .await
            .expect("bounded background reader drain");
        drop(listener);
        assert!(!socket.exists());
    }

    #[test]
    fn failed_handshake_writes_resume_real_child_observation() {
        // AttachStarted, full screen write/flush, clear screen write/flush.
        for case in 0..5 {
            run_handshake_failure(case);
        }
    }

    #[test]
    fn closed_handshake_peer_resumes_timeout_reaping() {
        run_handshake_failure(5);
        run_handshake_failure(6);
    }

    #[test]
    fn failed_second_handshake_retains_original_attach_flag() {
        run_handshake_failure(7);
    }

    crate::async_test! {
        async fn failed_handshake_cannot_detach_replacement_owner() {
            let manager = Arc::new(Mutex::new(AgentManager::new()));
            let command = vec!["sleep".to_string(), "30".to_string()];
            let old_process = pty::spawn(&command, 24, 80).expect("spawn original handshake child");
            let _old_cleanup = AttachChildCleanup(old_process.pid);
            manager.lock().await.add(Agent::new("replaced".into(), command.clone(), None,
                vec![], None, old_process, 24, 80, false, false));
            let socket = std::env::temp_dir().join(format!("vessel-handshake-replacement-{}.sock", std::process::id()));
            let listener = crate::runtime::net::bind_unix_listener(&socket).await.expect("replacement handshake listener");
            let _client = UnixStream::connect(&socket).await.expect("replacement handshake client");
            let (server, _) = listener.accept().await.expect("replacement handshake connection");
            let (reader, _writer) = server.into_split();
            let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let injected = HandshakeFailureWriter { writes: 0, fail_write: Some(1), fail_flush: false, release: Some(release.clone()), stall_at_write: None, captured: None };
            let (tx, mut rx) = broadcast::channel(2);
            let attach_manager = manager.clone();
            let attach_tx = tx.clone();
            let cx = asupersync::Cx::current().expect("replacement test runtime owner");
            let mut attach = cx.spawn(move |_| async move {
                handle_attach("replaced".into(), false, None, reader, injected, &attach_manager, &attach_tx).await
            }).expect("spawn attach in current test runtime");
            crate::runtime::time::timeout(Duration::from_secs(3), async {
                loop {
                    if manager.lock().await.get("replaced").expect("original registered").attached { break; }
                    crate::runtime::time::sleep(Duration::from_millis(1)).await;
                }
            }).await.expect("original marked before blocked write");
            let new_process = pty::spawn(&command, 24, 80).expect("spawn replacement handshake child");
            let _new_cleanup = AttachChildCleanup(new_process.pid);
            let mut replacement = Agent::new("replaced".into(), command, None, vec![], None,
                new_process, 24, 80, false, false);
            replacement.attached = true;
            let new_incarnation = replacement.incarnation;
            manager.lock().await.add(replacement);
            release.store(true, std::sync::atomic::Ordering::Release);
            let result = crate::runtime::time::timeout(Duration::from_secs(3), attach.join(&cx)).await
                .expect("failed original handshake finishes").expect("owned attach joins");
            assert!(matches!(result, Err(ServerError::Io(io)) if io.to_string() == "injected handshake write"));
            let mgr = manager.lock().await;
            let current = mgr.get("replaced").expect("replacement retained");
            assert_eq!(current.incarnation, new_incarnation);
            assert!(current.attached, "old handshake cannot detach new owner");
            drop(mgr);
            assert!(crate::runtime::time::timeout(Duration::from_millis(30), rx.recv()).await.is_err(),
                "failed original handshake cannot fabricate replacement exit");
            drop(listener);
            assert!(!socket.exists());
        }
    }

    fn lifecycle_fixture(id: &str) -> Agent {
        let (_reader, master) = nix::unistd::pipe().expect("create lifecycle fixture descriptor");
        Agent::new(
            id.into(),
            vec![],
            None,
            vec![],
            None,
            pty::PtyProcess {
                master,
                pid: nix::unistd::Pid::from_raw(1),
                size: nix::pty::Winsize {
                    ws_row: 24,
                    ws_col: 80,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                },
            },
            24,
            80,
            false,
            false,
        )
    }

    async fn finish_event_fixture(
        mut stream: asupersync::runtime::TaskHandle<Result<(), ServerError>>,
        cx: &asupersync::Cx,
        tx: &broadcast::Sender<AgentEvent>,
        disconnect_event: AgentEvent,
    ) {
        // Idle streams observe peer closure only on a write. Keep triggering
        // that real error until joined; a single queued frame is not a drain.
        let completed = {
            let mut join = std::pin::pin!(stream.join(cx));
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if Instant::now() >= deadline {
                    break None;
                }
                crate::runtime::select! {
                    result = &mut join => { break Some(result); }
                    () = crate::runtime::time::sleep(Duration::from_millis(10)) => {
                        let _ = tx.send(disconnect_event.clone());
                    }
                }
            }
        };
        match completed {
            Some(result) => result
                .expect("owned event stream joins")
                .expect("event stream result"),
            None => {
                stream.abort();
                let _ = wall_bounded_fixture(stream.join(cx), Duration::from_secs(2)).await;
                panic!("event stream did not finish within its owned cleanup deadline");
            }
        }
    }

    crate::async_test! {
        async fn lifecycle_stream_replays_and_recovers_lost_exit() {
            use crate::runtime::io::{AsyncBufReadExt, BufReader};
            let socket = std::env::temp_dir().join(format!("vessel-event-replay-{}.sock", std::process::id()));
            let listener = crate::runtime::net::bind_unix_listener(&socket).await.expect("event replay fixture");
            let client = UnixStream::connect(&socket).await.expect("event replay fixture");
            let (server, _) = listener.accept().await.expect("event replay fixture");
            let (_, writer) = server.into_split();
            let manager = Arc::new(Mutex::new(AgentManager::new()));
            {
                let mut mgr = manager.lock().await;
                for id in ["ready", "later"] {
                    let mut agent = lifecycle_fixture(id);
                    if id == "ready" { agent.state = InternalAgentState::Exited { code: 42 }; }
                    mgr.add(agent);
                }
            }
            let (tx, _) = broadcast::channel(2);
            let ready_incarnation = manager.lock().await.get("ready").expect("ready fixture").incarnation;
            let later_incarnation = manager.lock().await.get("later").expect("later fixture").incarnation;
            let stream_manager = manager.clone();
            let stream_tx = tx.clone();
            let cx = asupersync::Cx::current().expect("lifecycle stream runtime owner");
            let stream = cx.spawn(move |_| async move {
                handle_events(vec!["ready".into(), "later".into()], true, true, writer, &stream_tx, &stream_manager).await
            }).expect("spawn lifecycle stream in current runtime");
            let mut reader = BufReader::new(client);
            let mut line = String::new();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("event replay fixture").expect("event replay fixture");
            assert!(matches!(serde_json::from_str::<Response>(&line).expect("event replay fixture"), Response::Event(Event::AgentExited { id, exit_code: Some(42) }) if id == "ready"));

            // A frame larger than the socket buffer blocks the writer. Reading
            // its first byte proves the stream consumed it before we overflow
            // the receiver, so the lost exit is deterministic.
            tx.send(AgentEvent::new(later_incarnation, Event::AgentOutput { id: "later".into(), data: vec![b'x'; 2 * 1024 * 1024] })).expect("event replay fixture");
            let mut first = [0_u8; 1];
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_exact(&mut first)).await.expect("event replay fixture").expect("event replay fixture");
            {
                let mut mgr = manager.lock().await;
                mgr.get_mut("later").expect("event replay fixture").state = InternalAgentState::Exited { code: 17 };
                tx.send(AgentEvent::new(later_incarnation, Event::AgentExited { id: "later".into(), exit_code: Some(17) })).expect("event replay fixture");
                for _ in 0..8 {
                    tx.send(AgentEvent::new(later_incarnation, Event::AgentOutput { id: "unrelated".into(), data: vec![] })).expect("event replay fixture");
                }
            }
            line.clear();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("event replay fixture").expect("event replay fixture"); // remainder of output
            line.clear();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("event replay fixture").expect("event replay fixture");
            // ready must not be replayed twice when recovering from lag.
            assert!(matches!(serde_json::from_str::<Response>(&line).expect("event replay fixture"), Response::Event(Event::AgentExited { id, exit_code: Some(17) }) if id == "later"));
            // Reuse an already-credited name while the writer is blocked. Both
            // the new Spawned and Exited are lost, leaving only state resync.
            tx.send(AgentEvent::new(later_incarnation, Event::AgentOutput { id: "later".into(), data: vec![b'x'; 2 * 1024 * 1024] })).expect("block stream for reuse");
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_exact(&mut first)).await.expect("reuse frame deadline").expect("reuse frame first byte");
            let reused_incarnation = {
                let mut mgr = manager.lock().await;
                let mut agent = lifecycle_fixture("ready");
                agent.state = InternalAgentState::Exited { code: 43 };
                let incarnation = agent.incarnation;
                mgr.add(agent);
                tx.send(AgentEvent::new(incarnation, Event::AgentSpawned { id: "ready".into(), pid: 123, command: vec!["true".into()], labels: vec![] })).expect("reused spawn");
                tx.send(AgentEvent::new(incarnation, Event::AgentExited { id: "ready".into(), exit_code: Some(43) })).expect("reused exit");
                for _ in 0..8 {
                    tx.send(AgentEvent::new(incarnation, Event::AgentOutput { id: "unrelated".into(), data: vec![] })).expect("force reuse lag");
                }
                incarnation
            };
            line.clear();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("event replay fixture").expect("event replay fixture");
            line.clear();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("event replay fixture").expect("event replay fixture");
            assert!(matches!(serde_json::from_str::<Response>(&line).expect("reuse snapshot"), Response::Event(Event::AgentExited { id, exit_code: Some(43) }) if id == "ready"));

            // A late old attach callback and duplicate new exit must both be
            // suppressed; marker output proves the receiver processed each.
            for incarnation in [ready_incarnation, reused_incarnation] {
                tx.send(AgentEvent::new(incarnation, Event::AgentExited { id: "ready".into(), exit_code: Some(42) })).expect("stale or duplicate exit");
                tx.send(AgentEvent::new(later_incarnation, Event::AgentOutput { id: "later".into(), data: b"marker".to_vec() })).expect("dedup marker");
                line.clear();
                crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("dedup deadline").expect("dedup marker line");
                assert!(matches!(serde_json::from_str::<Response>(&line).expect("dedup response"), Response::Event(Event::AgentOutput { data, .. }) if data == b"marker"));
            }
            // Even a delayed old Spawned must not reset the credited identity.
            tx.send(AgentEvent::new(ready_incarnation, Event::AgentSpawned { id: "ready".into(), pid: 123, command: vec![], labels: vec![] })).expect("old spawn");
            line.clear();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("old spawn deadline").expect("old spawn line");
            assert!(matches!(serde_json::from_str::<Response>(&line).expect("old spawn response"), Response::Event(Event::AgentSpawned { .. })));
            tx.send(AgentEvent::new(ready_incarnation, Event::AgentExited { id: "ready".into(), exit_code: Some(42) })).expect("old exit after old spawn");
            tx.send(AgentEvent::new(later_incarnation, Event::AgentOutput { id: "later".into(), data: b"marker".to_vec() })).expect("old spawn marker");
            line.clear();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("old spawn marker deadline").expect("old spawn dedup marker line");
            assert!(matches!(serde_json::from_str::<Response>(&line).expect("old spawn dedup response"), Response::Event(Event::AgentOutput { .. })));

            let next_incarnation = {
                let mut mgr = manager.lock().await;
                let mut agent = lifecycle_fixture("ready");
                agent.state = InternalAgentState::Exited { code: 44 };
                let incarnation = agent.incarnation;
                mgr.add(agent);
                incarnation
            };
            tx.send(AgentEvent::new(next_incarnation, Event::AgentExited { id: "ready".into(), exit_code: Some(44) })).expect("next live exit");
            line.clear();
            crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("next exit deadline").expect("next live exit line");
            assert!(matches!(serde_json::from_str::<Response>(&line).expect("next response"), Response::Event(Event::AgentExited { id, exit_code: Some(44) }) if id == "ready"));
            drop(reader);
            tx.send(AgentEvent::new(later_incarnation, Event::AgentOutput { id: "later".into(), data: vec![b'x'] })).expect("event replay fixture");
            finish_event_fixture(stream, &cx, &tx, AgentEvent::new(later_incarnation,
                Event::AgentOutput { id: "later".into(), data: vec![b'x'] })).await;
            drop(listener);
            assert!(!socket.exists());
        }
    }

    crate::async_test! {
        async fn stale_attach_completion_keeps_original_incarnation() {
            let manager = Arc::new(Mutex::new(AgentManager::new()));
            let old = lifecycle_fixture("reused");
            let old_incarnation = old.incarnation;
            let mut replacement = lifecycle_fixture("reused");
            let replacement_incarnation = replacement.incarnation;
            replacement.attached = true;
            manager.lock().await.add(old);
            manager.lock().await.add(replacement);
            let (tx, mut rx) = broadcast::channel(2);
            complete_attach("reused", old_incarnation, &AttachEndReason::AgentExited { exit_code: Some(9) }, &manager, &tx).await;
            let notification = rx.recv().await.expect("old attach exit notification");
            assert_eq!(notification.incarnation, old_incarnation);
            assert!(matches!(notification.event, Event::AgentExited { exit_code: Some(9), .. }));
            let mgr = manager.lock().await;
            let current = mgr.get("reused").expect("replacement remains registered");
            assert_eq!(current.incarnation, replacement_incarnation);
            assert!(current.attached, "old completion cannot detach replacement");
            drop(mgr);

            let socket = std::env::temp_dir().join(format!("vessel-stale-attach-{}.sock", std::process::id()));
            let listener = crate::runtime::net::bind_unix_listener(&socket).await.expect("stale attach listener");
            let _client = UnixStream::connect(&socket).await.expect("stale attach client");
            let (server, _) = listener.accept().await.expect("stale attach connection");
            let (mut reader, mut writer) = server.into_split();
            let reason = crate::runtime::time::timeout(Duration::from_secs(5), run_attach_bridge("reused", old_incarnation, false, None, &mut reader, &mut writer, &manager)).await.expect("stale bridge deadline").expect("stale bridge result");
            assert!(matches!(reason.reason, AttachEndReason::Error { .. }));
            assert!(manager.lock().await.get("reused").expect("replacement survives bridge").attached);
            drop(listener);
            assert!(!socket.exists());
        }
    }

    crate::async_test! {
        async fn legacy_events_keep_wire_shape_and_delivery() {
            use crate::runtime::io::{AsyncBufReadExt, BufReader};
            let socket = std::env::temp_dir().join(format!("vessel-legacy-events-{}.sock", std::process::id()));
            let listener = crate::runtime::net::bind_unix_listener(&socket).await.expect("legacy event listener");
            let client = UnixStream::connect(&socket).await.expect("legacy event client");
            let (server, _) = listener.accept().await.expect("legacy event connection");
            let (_, writer) = server.into_split();
            let manager = Arc::new(Mutex::new(AgentManager::new()));
            let mut agent = lifecycle_fixture("legacy");
            let incarnation = agent.incarnation;
            agent.state = InternalAgentState::Exited { code: 7 };
            manager.lock().await.add(agent);
            let (tx, _) = broadcast::channel(2);
            let stream_tx = tx.clone();
            let stream_manager = manager.clone();
            let cx = asupersync::Cx::current().expect("legacy stream runtime owner");
            let stream = cx.spawn(move |_| async move {
                handle_events(vec![], false, false, writer, &stream_tx, &stream_manager).await
            }).expect("spawn legacy stream in current runtime");
            let mut reader = BufReader::new(client);
            // No snapshot and no dedup for dashboards/all-ID legacy streams.
            for _ in 0..2 {
                crate::runtime::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if tx.send(AgentEvent::new(incarnation, Event::AgentExited { id: "legacy".into(), exit_code: Some(7) })).is_ok() { break; }
                        crate::runtime::time::sleep(Duration::from_millis(1)).await;
                    }
                }).await.expect("legacy subscription deadline");
                let mut line = String::new();
                crate::runtime::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.expect("legacy event deadline").expect("legacy event line");
                let expected = serde_json::to_string(&Response::Event(Event::AgentExited { id: "legacy".into(), exit_code: Some(7) })).expect("legacy wire encoding");
                assert_eq!(line.trim_end(), expected);
            }
            drop(reader);
            tx.send(AgentEvent::new(incarnation, Event::AgentExited { id: "legacy".into(), exit_code: Some(7) })).expect("disconnect legacy stream");
            finish_event_fixture(stream, &cx, &tx, AgentEvent::new(incarnation,
                Event::AgentExited { id: "legacy".into(), exit_code: Some(7) })).await;
            drop(listener);
            assert!(!socket.exists());
        }
    }

    #[test]
    fn duplicated_descriptor_survives_agent_drop() {
        // A pipe makes descriptor lifetime observable without spawning a PTY
        // child: dropping the agent closes its original write descriptor.
        let (reader, master) = nix::unistd::pipe().expect("create descriptor lifetime test pipe");
        let agent = Agent::new(
            "fd-lifetime".to_string(),
            vec![],
            None,
            vec![],
            None,
            crate::pty::PtyProcess {
                master,
                pid: nix::unistd::Pid::from_raw(1),
                size: nix::pty::Winsize {
                    ws_row: 24,
                    ws_col: 80,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                },
            },
            24,
            80,
            false,
            false,
        );
        let duplicate =
            dup_pty_fd(&agent).expect("duplicate agent descriptor before dropping owner");
        nix::unistd::write(&agent.pty.master, b"a").expect("write through original descriptor");
        drop(agent);
        nix::unistd::write(&duplicate, b"b").expect("write through duplicate after owner drop");
        drop(duplicate);
        let mut bytes = [0; 2];
        assert_eq!(
            nix::unistd::read(&reader, &mut bytes).expect("read both descriptor writes"),
            2
        );
        assert_eq!(&bytes, b"ab");
        assert_eq!(
            nix::unistd::read(&reader, &mut bytes).expect("read EOF after both descriptors close"),
            0
        );
    }

    #[test]
    fn wraps_text_in_paste_markers() {
        let out = wrap_bracketed_paste("line one\nline two");
        assert!(out.starts_with(PASTE_START));
        assert!(out.ends_with(PASTE_END));

        // The newline survives inside the envelope: that is the whole point,
        // it becomes a line in the composer rather than a submission.
        let inner = &out[PASTE_START.len()..out.len() - PASTE_END.len()];
        assert_eq!(inner, b"line one\nline two");
    }

    #[test]
    fn empty_text_still_produces_a_well_formed_envelope() {
        let out = wrap_bracketed_paste("");
        assert_eq!(out, [PASTE_START, PASTE_END].concat());
    }

    #[test]
    fn strips_embedded_paste_terminator() {
        // A prompt that quotes ESC[201~ must not be able to close the bracket
        // early and have its remainder delivered as live keystrokes.
        let text = "before\x1b[201~after";
        let out = wrap_bracketed_paste(text);

        let inner = &out[PASTE_START.len()..out.len() - PASTE_END.len()];
        assert_eq!(inner, b"beforeafter");

        // Exactly one terminator in the whole payload: the one we appended.
        let count = out
            .windows(PASTE_END.len())
            .filter(|w| *w == PASTE_END)
            .count();
        assert_eq!(count, 1, "payload must contain exactly one terminator");
    }

    #[test]
    fn strips_repeated_and_adjacent_terminators() {
        let out = wrap_bracketed_paste("a\x1b[201~\x1b[201~b");
        let inner = &out[PASTE_START.len()..out.len() - PASTE_END.len()];
        assert_eq!(inner, b"ab");
    }

    #[test]
    fn leaves_the_paste_introducer_alone() {
        // Only the terminator can break out of the envelope; a quoted
        // introducer is inert, so it is passed through unchanged.
        let out = wrap_bracketed_paste("a\x1b[200~b");
        let inner = &out[PASTE_START.len()..out.len() - PASTE_END.len()];
        assert_eq!(inner, b"a\x1b[200~b");
    }
}
