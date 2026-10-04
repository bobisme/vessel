//! Actual-binary socket selection and auto-start isolation regressions.

use assert_cmd::Command;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use vessel::{Request, Response};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct IsolatedServer {
    root: PathBuf,
    socket: PathBuf,
    explicit: bool,
    child: Option<Child>,
}

impl IsolatedServer {
    fn new(explicit: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "vessel-isolation-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).expect("create isolated fixture directory");
        std::fs::create_dir(root.join("bin")).expect("create shim directory");
        let shim = root.join("bin/systemd-run");
        std::fs::write(
            &shim,
            r#"#!/bin/sh
if [ "$1" = --version ]; then exit 0; fi
printf '%s\n' "$@" >> "${0%/*}/../systemd.argv"
for arg in "$@"; do
    case "$arg" in --unit=vessel-server*) exit 91;; esac
done
while [ "$#" -gt 0 ]; do
    if [ "$1" = -- ]; then shift; exec "$@"; fi
    shift
done
exit 92
"#,
        )
        .expect("write recording systemd shim");
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700))
            .expect("make shim executable");
        let socket = root.join(if explicit {
            "explicit.sock"
        } else {
            "vessel.sock"
        });
        Self {
            root,
            socket,
            explicit,
            child: None,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vessel"));
        // Per-child environment only: neither an inherited VESSEL_SOCKET nor
        // the host user bus can redirect this fixture or its spawned workers.
        cmd.env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("XDG_RUNTIME_DIR", &self.root)
            .timeout(Duration::from_secs(10));
        if self.explicit {
            cmd.arg("--socket").arg(&self.socket);
        }
        cmd
    }

    fn request(&self, request: &Request) -> Response {
        let mut stream = UnixStream::connect(&self.socket).expect("connect to selected socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set IPC timeout");
        serde_json::to_writer(&mut stream, request).expect("encode IPC request");
        stream.write_all(b"\n").expect("send IPC frame");
        let mut line = String::new();
        BufReader::new(stream)
            .read_line(&mut line)
            .expect("read IPC response");
        serde_json::from_str(&line).expect("decode IPC response")
    }

    fn assert_no_server_scope(&self) {
        let argv = std::fs::read_to_string(self.root.join("systemd.argv")).unwrap_or_default();
        assert!(
            !argv.contains("--unit=vessel-server"),
            "isolated daemon escaped via systemd: {argv}"
        );
    }
}

impl Drop for IsolatedServer {
    fn drop(&mut self) {
        // Do not invoke the auto-start client during cleanup. Only connect to
        // the exact socket owned by this fixture, and shut down that server.
        if let Ok(mut stream) = UnixStream::connect(&self.socket) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.write_all(b"{\"type\":\"shutdown\"}\n");
            // Shutdown is broadcast only after the response write succeeds.
            let _ = BufReader::new(stream).read_line(&mut String::new());
        }
        let deadline = Instant::now() + Duration::from_secs(7);
        while self.socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(mut child) = self.child.take() {
            while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
            // This exact child is reaped, so any remaining fixture socket is
            // stale and safe to remove.
            let _ = std::fs::remove_file(&self.socket);
        }
        // Keep failed cleanup visible instead of hiding a surviving daemon by
        // unlinking its socket. The parent owns this unique fixture directory.
        if !self.socket.exists() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
        if !std::thread::panicking() {
            assert!(
                !self.socket.exists(),
                "isolated server cleanup must remove its socket"
            );
        }
    }
}

#[test]
fn explicit_and_xdg_auto_start_are_independent() {
    let explicit = IsolatedServer::new(true);
    let xdg = IsolatedServer::new(false);
    for server in [&explicit, &xdg] {
        server
            .command()
            .args(["list", "--format", "json"])
            .assert()
            .success();
        assert!(
            server.socket.exists(),
            "auto-start must bind the selected socket"
        );
        assert!(matches!(server.request(&Request::Ping), Response::Pong));
        server.assert_no_server_scope();
    }
    explicit
        .command()
        .args(["spawn", "--name", "only-explicit", "--", "sleep", "2"])
        .assert()
        .success();
    assert!(
        matches!(xdg.request(&Request::List { labels: vec![] }), Response::Agents { agents } if agents.is_empty())
    );
    explicit
        .command()
        .args(["wait", "--exited", "only-explicit", "--timeout", "5"])
        .assert()
        .success();
    explicit.assert_no_server_scope();
    let argv = std::fs::read_to_string(explicit.root.join("systemd.argv"))
        .expect("agent launch must exercise recording systemd shim");
    assert!(argv.contains("--unit=vessel-agent-only-explicit"));
    assert!(
        !explicit.root.join("vessel.sock").exists(),
        "explicit selection must override XDG default"
    );
}

#[test]
fn isolated_daemon_does_not_reexec_into_shared_scope() {
    let mut server = IsolatedServer::new(true);
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_vessel"));
    let child = cmd
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", server.root.join("bin").display()),
        )
        .env("XDG_RUNTIME_DIR", &server.root)
        .arg("--socket")
        .arg(&server.socket)
        .args(["server", "--daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start isolated daemon child");
    server.child = Some(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server.socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(matches!(server.request(&Request::Ping), Response::Pong));
    server
        .command()
        .args(["list", "--format", "json"])
        .assert()
        .success();
    server.assert_no_server_scope();
}

#[test]
fn missing_absolute_xdg_directory_stays_isolated() {
    let mut server = IsolatedServer::new(false);
    let runtime = server.root.join("not-created-yet");
    server.socket = runtime.join("vessel.sock");
    assert!(!runtime.exists());
    server
        .command()
        .env("XDG_RUNTIME_DIR", &runtime)
        .args(["list", "--format", "json"])
        .assert()
        .success();
    assert!(
        server.socket.exists(),
        "missing XDG directory must not redirect startup to the user socket"
    );
    assert!(matches!(server.request(&Request::Ping), Response::Pong));
    server.assert_no_server_scope();
}
