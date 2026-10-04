//! Agent representation.

use super::screen::Screen;
use super::transcript::Transcript;
use crate::protocol::{ExitReason, RecordedCommand, ResourceLimits};
use crate::pty::PtyProcess;
use crate::runtime::sync::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

// Streams do not survive a server process restart. Within the process, never
// reuse or wrap an incarnation, even when an agent name or PID is reused.
static NEXT_INCARNATION: AtomicU64 = AtomicU64::new(1);

/// Internal agent state (different from `protocol::AgentState` for internal tracking).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Running,
    Exited { code: i32 },
}

/// An agent running in a PTY.
// The bool fields track independent runtime state flags (attached, sigterm_sent,
// no_resize, recording); collapsing them into an enum would not model the
// orthogonal states correctly.
#[allow(clippy::struct_excessive_bools)]
pub struct Agent {
    /// Immutable identity for internal lifecycle delivery; not a wire field.
    pub(super) incarnation: u64,
    /// Unique agent ID (e.g., "rusty-nail").
    pub id: String,
    /// The command that was spawned.
    pub command: Vec<String>,
    /// Canonical absolute working directory requested for the process.
    pub cwd: Option<String>,
    /// Labels for grouping agents.
    pub labels: Vec<String>,
    /// The PTY process.
    pub pty: PtyProcess,
    /// Current state.
    pub state: AgentState,
    /// Why the agent exited (if exited).
    pub exit_reason: Option<ExitReason>,
    /// When the agent was started.
    pub started_at: Instant,
    /// Transcript buffer.
    pub transcript: Transcript,
    /// Virtual screen.
    pub screen: Screen,
    /// Whether a client is currently attached to this agent.
    /// When attached, the bridge owns PTY I/O and reaping. The background
    /// `pty_reader_task` still enforces the timeout and signal grace period.
    pub attached: bool,
    /// Resource limits for this agent.
    pub limits: Option<ResourceLimits>,
    /// Whether SIGTERM has been sent (for timeout grace period).
    pub sigterm_sent: bool,
    /// When SIGTERM was sent (for tracking grace period).
    pub sigterm_sent_at: Option<Instant>,
    /// Last time the screen was cleared (for resize with `clear_transcript`).
    /// Used to avoid sending stale initial renders in attach.
    pub screen_cleared_at: Option<Instant>,
    /// Whether this agent is immune to auto-resize from view.
    pub no_resize: bool,
    /// Whether command recording is enabled for this agent.
    pub recording: bool,
    /// Recorded commands (populated when `recording` is true).
    pub recorded_commands: Vec<RecordedCommand>,
    /// Serializes writes to this agent's PTY.
    ///
    /// A `send` can take a while — a payload larger than the PTY input buffer
    /// needs several `write(2)` calls, and `--enter` deliberately pauses before
    /// the submit key. That work must happen with the manager lock released,
    /// or the PTY reader task cannot drain output and a child that blocks
    /// writing its echo will never read the rest of our payload. This lock
    /// keeps concurrent senders from interleaving bytes into each other's
    /// payloads once the manager lock is gone.
    pub write_lock: Arc<Mutex<()>>,
}

impl Agent {
    /// Create a new agent.
    ///
    /// # Panics
    ///
    /// Panics if the process exhausts its u64 incarnation space.
    // Constructor mirrors the agent's distinct configuration inputs; grouping
    // them into a params struct would only add indirection here.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        id: String,
        command: Vec<String>,
        cwd: Option<String>,
        labels: Vec<String>,
        limits: Option<ResourceLimits>,
        pty: PtyProcess,
        rows: u16,
        cols: u16,
        no_resize: bool,
        record: bool,
    ) -> Self {
        // Use max_output limit for transcript size, or default to 1MB
        let transcript_size = limits
            .and_then(|l| l.max_output)
            .map_or(1024 * 1024, |m| m as usize);

        Self {
            incarnation: NEXT_INCARNATION
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .expect("agent incarnation space exhausted"),
            id,
            command,
            cwd,
            labels,
            pty,
            state: AgentState::Running,
            exit_reason: None,
            started_at: Instant::now(),
            transcript: Transcript::new(transcript_size),
            screen: Screen::new(rows, cols),
            attached: false,
            limits,
            sigterm_sent: false,
            sigterm_sent_at: None,
            screen_cleared_at: None,
            no_resize,
            recording: record,
            recorded_commands: Vec::new(),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Record a command if recording is enabled.
    pub fn record_command(&mut self, command: impl Into<String>, payload: impl Into<String>) {
        if self.recording {
            self.recorded_commands
                .push(RecordedCommand::new(command, payload));
        }
    }

    /// Check if the agent has exceeded its timeout.
    /// The timeout fires when elapsed time is at least the configured duration.
    #[must_use]
    pub fn is_timed_out(&self) -> bool {
        timeout_elapsed(
            self.started_at.elapsed(),
            self.limits.and_then(|limits| limits.timeout),
        )
    }

    /// Check if SIGKILL should be sent (SIGTERM grace period expired).
    /// Grace period is 5 seconds after SIGTERM.
    #[must_use]
    pub fn should_sigkill(&self) -> bool {
        if let Some(sent_at) = self.sigterm_sent_at {
            // 5 second grace period in millis for precision
            return sent_at.elapsed().as_millis() >= 5000;
        }
        false
    }

    /// Check if the agent has all the specified labels.
    #[must_use]
    pub fn has_labels(&self, labels: &[String]) -> bool {
        labels.iter().all(|l| self.labels.contains(l))
    }

    /// Get the process ID.
    #[must_use]
    #[allow(clippy::cast_sign_loss)] // PIDs are always positive
    #[allow(clippy::missing_const_for_fn)] // as_raw() isn't const
    pub fn pid(&self) -> u32 {
        self.pty.pid.as_raw() as u32
    }

    /// Check if the agent is still running.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self.state, AgentState::Running)
    }

    /// Get the exit code if the agent has exited.
    #[must_use]
    pub const fn exit_code(&self) -> Option<i32> {
        match self.state {
            AgentState::Exited { code } => Some(code),
            AgentState::Running => None,
        }
    }

    /// Record a reaped exit with the same reason for either PTY reader.
    pub const fn record_exit(&mut self, code: i32) {
        self.state = AgentState::Exited { code };
        self.exit_reason = Some(if self.sigterm_sent && (code == 143 || code == 137) {
            ExitReason::Timeout
        } else {
            ExitReason::Normal
        });
    }
}

fn timeout_elapsed(elapsed: Duration, timeout_secs: Option<u64>) -> bool {
    timeout_secs.is_some_and(|seconds| elapsed >= Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::timeout_elapsed;
    use std::time::Duration;

    #[test]
    fn maximum_timeout_does_not_overflow_or_expire_early() {
        assert!(!timeout_elapsed(Duration::ZERO, Some(u64::MAX)));
    }

    #[test]
    fn zero_timeout_expires_immediately() {
        assert!(timeout_elapsed(Duration::ZERO, Some(0)));
    }

    #[test]
    fn missing_timeout_never_expires() {
        assert!(!timeout_elapsed(Duration::from_secs(u64::MAX), None));
    }

    #[test]
    fn ordinary_timeout_expires_at_deadline() {
        let deadline = Duration::from_secs(12);
        let just_before_deadline = Duration::from_secs(11) + Duration::from_nanos(999_999_999);
        assert!(!timeout_elapsed(just_before_deadline, Some(12)));
        assert!(timeout_elapsed(deadline, Some(12)));
        assert!(timeout_elapsed(
            deadline + Duration::from_nanos(1),
            Some(12)
        ));
    }
}
