//! End-to-end CLI tests using assert_cmd.
//!
//! These tests run the actual vessel binary and verify stdout/stderr/exit codes.

use assert_cmd::Command;
use predicates::prelude::*;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use vessel::{Request, Response};

static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

#[test]
fn test_same_id_scopes_are_independent_across_servers_and_reuse() {
    let user_manager_available = vessel::has_systemd_run()
        && std::process::Command::new("systemctl")
            .args(["--user", "show", "--property=Version"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    if !user_manager_available {
        eprintln!("SKIP native scope isolation: systemd-run or user manager unavailable");
        return;
    }
    // Full CLI suite is run with the real user bus. Do not replace systemd-run
    // or disable wrapping: execution inside a .scope is the child assertion.
    let mut first = TestEnv::new();
    let mut second = TestEnv::new();
    first.start_server();
    second.start_server();
    let script =
        "grep -q vessel-agent- /proc/self/cgroup || exit 91; echo scope-ready; sleep 1; exit 42";
    for env in [&first, &second] {
        env.vessel()
            .args([
                "spawn",
                "--name",
                "shared-incarnation",
                "--",
                "sh",
                "-c",
                script,
            ])
            .assert()
            .success();
    }
    for env in [&first, &second] {
        env.vessel()
            .args([
                "wait",
                "shared-incarnation",
                "--contains",
                "scope-ready",
                "--timeout",
                "5",
            ])
            .assert()
            .success();
        env.vessel()
            .args(["wait", "--exited", "shared-incarnation", "--timeout", "5"])
            .assert()
            .code(42);
    }
    for env in [&first, &second] {
        env.vessel()
            .args([
                "spawn",
                "--name",
                "shared-incarnation",
                "--",
                "sh",
                "-c",
                script,
            ])
            .assert()
            .success();
    }
    for env in [&first, &second] {
        env.vessel()
            .args(["wait", "--exited", "shared-incarnation", "--timeout", "5"])
            .assert()
            .code(42);
    }
}

const SERVER_READY_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_PROBE_TIMEOUT: Duration = Duration::from_millis(100);
const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const SERVER_EXIT_GRACE: Duration = Duration::from_secs(6);

/// Generate a unique socket path for each test.
fn unique_socket_path() -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    PathBuf::from(format!("/tmp/vessel-cli-test-{pid}-{id}.sock"))
}

/// Check server readiness directly so the probe cannot auto-start a second
/// server through `Client::connect`.
async fn ping_server(socket_path: &Path, probe_timeout: Duration) -> Result<(), String> {
    direct_request(socket_path, Request::Ping, Response::Pong, probe_timeout).await
}

/// Send a bounded request to an exact socket without invoking Client auto-start.
async fn direct_request(
    socket_path: &Path,
    request: Request,
    expected_response: Response,
    probe_timeout: Duration,
) -> Result<(), String> {
    use vessel::runtime::io::{AsyncReadExt, AsyncWriteExt};

    let mut request = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    request.push(b'\n');
    let mut expected = serde_json::to_vec(&expected_response).map_err(|error| error.to_string())?;
    expected.push(b'\n');

    let probe = async {
        let mut stream = vessel::runtime::net::UnixStream::connect(socket_path)
            .await
            .map_err(|error| error.to_string())?;
        stream
            .write_all(&request)
            .await
            .map_err(|error| error.to_string())?;

        // The frame length is known from the serialized Pong response, so a
        // peer cannot make readiness checking allocate an unbounded line.
        let mut response = vec![0; expected.len()];
        let mut received = 0;
        while received < response.len() {
            let count = stream
                .read(&mut response[received..])
                .await
                .map_err(|error| error.to_string())?;
            if count == 0 {
                return Err("server closed before completing Pong frame".to_string());
            }
            received += count;
        }
        if response == expected {
            Ok(())
        } else {
            Err(format!("unexpected readiness frame: {response:?}"))
        }
    };

    vessel::runtime::time::timeout(probe_timeout, probe)
        .await
        .map_err(|_| format!("direct socket request exceeded {probe_timeout:?}"))?
}

async fn shutdown_server(socket_path: &Path) -> Result<(), String> {
    direct_request(
        socket_path,
        Request::Shutdown,
        Response::Ok,
        SERVER_SHUTDOWN_TIMEOUT,
    )
    .await
}

fn wait_for_child_exit(child: &mut std::process::Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return false,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

async fn wait_for_server_ready(
    socket_path: PathBuf,
    mut child: std::process::Child,
) -> Result<std::process::Child, (std::process::Child, String)> {
    let deadline = Instant::now() + SERVER_READY_TIMEOUT;
    let mut last_error = String::from("server has not answered Ping yet");
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err((
                    child,
                    format!(
                        "server exited before becoming ready (status {status}); last probe: {last_error}"
                    ),
                ));
            }
            Ok(None) => {}
            Err(error) => {
                return Err((child, format!("failed to inspect server process: {error}")));
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err((
                child,
                format!(
                    "server did not answer Ping within {SERVER_READY_TIMEOUT:?}; last probe: {last_error}"
                ),
            ));
        }
        match ping_server(&socket_path, SERVER_PROBE_TIMEOUT.min(remaining)).await {
            Ok(()) => return Ok(child),
            Err(error) => last_error = error,
        }
        if Instant::now() >= deadline {
            return Err((
                child,
                format!(
                    "server did not answer Ping within {SERVER_READY_TIMEOUT:?}; last probe: {last_error}"
                ),
            ));
        }
        let pause =
            Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now()));
        vessel::runtime::time::sleep(pause).await;
    }
}

struct SocketFileCleanup(PathBuf);

impl Drop for SocketFileCleanup {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

#[test]
fn test_ping_probe_times_out_on_stalled_server() {
    let socket_path = unique_socket_path();
    let _cleanup = SocketFileCleanup(socket_path.clone());
    let _listener = UnixListener::bind(&socket_path).expect("bind stalled readiness fixture");
    let started = Instant::now();

    let path_for_probe = socket_path.clone();
    let error = vessel::runtime::task::block_on(async move {
        ping_server(&path_for_probe, SERVER_PROBE_TIMEOUT).await
    })
    .expect_err("stalled server must not be considered ready");

    assert!(error.contains("exceeded"), "unexpected error: {error}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "stalled readiness probe exceeded its bound: {:?}",
        started.elapsed()
    );
}

/// Helper to clean up socket after test.
struct TestEnv {
    socket_path: PathBuf,
    server_process: Option<std::process::Child>,
}

struct TempDirCleanup(PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

impl TestEnv {
    fn new() -> Self {
        let socket_path = unique_socket_path();
        Self {
            socket_path,
            server_process: None,
        }
    }

    fn socket_arg(&self) -> String {
        format!("--socket={}", self.socket_path.display())
    }

    fn start_server(&mut self) {
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_vessel"))
            .arg(&self.socket_arg())
            .arg("server")
            .spawn()
            .expect("failed to start server");
        let result =
            vessel::runtime::task::block_on(wait_for_server_ready(self.socket_path.clone(), child));
        match result {
            Ok(child) => self.server_process = Some(child),
            Err((child, error)) => {
                self.server_process = Some(child);
                panic!("{error}");
            }
        }
    }

    fn vessel(&self) -> Command {
        let mut cmd = Command::cargo_bin("vessel").unwrap();
        cmd.arg(&self.socket_arg());
        cmd
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let Some(mut child) = self.server_process.take() else {
            return;
        };

        match child.try_wait() {
            Ok(Some(_)) => {
                // This fixture's exact child is gone; only now can its stale
                // socket path be removed safely.
                std::fs::remove_file(&self.socket_path).ok();
                return;
            }
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                if child.wait().is_ok() {
                    std::fs::remove_file(&self.socket_path).ok();
                }
                return;
            }
        }

        let socket_path = self.socket_path.clone();
        let shutdown =
            vessel::runtime::task::block_on(async move { shutdown_server(&socket_path).await });
        if shutdown.is_ok() && wait_for_child_exit(&mut child, SERVER_EXIT_GRACE) {
            // A graceful server shutdown unlinks its own socket.
            return;
        }

        // Fall back only to this fixture's owned server process. Do not target
        // process groups or unlink the socket until that child has been reaped.
        let _ = child.kill();
        if child.wait().is_ok() {
            std::fs::remove_file(&self.socket_path).ok();
        }
    }
}

#[test]
fn dropping_live_fixture_with_stalled_socket_is_bounded_and_reaps_child() {
    use std::io::Read;
    use std::sync::mpsc;

    let mut env = TestEnv::new();
    let listener = UnixListener::bind(&env.socket_path).expect("bind stalled shutdown fixture");
    let child = std::process::Command::new("sh")
        .args(["-c", "exec sleep 30"])
        .spawn()
        .expect("spawn owned cleanup child");
    let child_id = child.id();
    env.server_process = Some(child);
    let socket_path = env.socket_path.clone();

    let mut expected_request = serde_json::to_vec(&Request::Shutdown).unwrap();
    expected_request.push(b'\n');
    let peer_expected_request = expected_request.clone();
    let (request_tx, request_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let peer = std::thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("make stalled listener nonblocking");
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "Drop never connected to fixture socket"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept fixture Shutdown: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("bound fixture request read");
        let mut request = vec![0; peer_expected_request.len()];
        stream
            .read_exact(&mut request)
            .expect("read fixed-size Shutdown request");
        request_tx.send(request).expect("send captured request");
        // Stay silent for the whole probe. The test releases us after its
        // deadline (or after the bounded direct probe has already timed out).
        let _ = release_rx.recv_timeout(Duration::from_secs(4));
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });

    let started = Instant::now();
    let (drop_tx, drop_rx) = mpsc::channel();
    std::thread::spawn(move || {
        drop(env);
        let _ = drop_tx.send(started.elapsed());
    });
    let elapsed = match drop_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(elapsed) => elapsed,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Release a regression using the old CLI-based Drop path so it can
            // finish cleanup before this test reports its boundedness failure.
            release_tx
                .send(())
                .expect("release stalled peer after bound");
            drop_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("Drop did not finish after releasing stalled peer")
        }
        Err(error) => panic!("Drop worker failed: {error}"),
    };
    let _ = release_tx.send(());
    peer.join().expect("join bounded stalled peer");

    assert_eq!(request_rx.recv().unwrap(), expected_request);
    assert!(elapsed < Duration::from_secs(2), "Drop took {elapsed:?}");
    assert!(
        !std::path::Path::new(&format!("/proc/{child_id}")).exists(),
        "Drop must reap the exact owned child"
    );
    assert!(
        !socket_path.exists(),
        "socket is removed after owned child exits"
    );
}

#[test]
fn test_help() {
    Command::cargo_bin("vessel")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("PTY-based runtime"))
        .stdout(predicate::str::contains("spawn"))
        .stdout(predicate::str::contains("list"))
        .stdout(predicate::str::contains("kill"));
}

#[test]
fn test_version() {
    Command::cargo_bin("vessel")
        .unwrap()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("vessel"));
}

/// A fresh, empty directory for one test, removed when dropped.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("vessel-cli-gui-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A stand-in vessel-ui that prints its socket and arguments, and also writes
/// them to `ran` beside itself (a detached run has no stdout).
fn fake_vessel_ui(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("vessel-ui");
    std::fs::write(
        &bin,
        "#!/bin/sh\nline=\"socket=$VESSEL_SOCKET args=$*\"\necho \"$line\"\n\
         echo \"$line\" > \"$(dirname \"$0\")/ran\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The line the fake vessel-ui in `dir` recorded, waiting up to 10 s for it.
fn fake_vessel_ui_run(dir: &Path) -> String {
    let ran = dir.join("ran");
    for _ in 0..200 {
        if let Ok(line) = std::fs::read_to_string(&ran)
            && line.ends_with('\n')
        {
            return line.trim_end().to_string();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("vessel-ui was not started");
}

#[test]
fn test_gui_starts_vessel_ui_detached_with_our_socket_and_args() {
    let dir = TestDir::new();
    fake_vessel_ui(dir.path());
    let socket = dir.path().join("custom.sock");
    Command::cargo_bin("vessel")
        .unwrap()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("CARGO_HOME", dir.path().join("no-cargo"))
        .args([
            "--socket",
            socket.to_str().unwrap(),
            "gui",
            "-l",
            "project:x",
            "--zoom",
            "a",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Opened vessel-ui"))
        .stdout(predicate::str::contains("socket=").not());
    assert_eq!(
        fake_vessel_ui_run(dir.path()),
        format!("socket={} args=-l project:x --zoom a", socket.display())
    );
}

#[test]
fn test_gui_wait_runs_vessel_ui_in_the_foreground() {
    let dir = TestDir::new();
    fake_vessel_ui(dir.path());
    let socket = dir.path().join("custom.sock");
    Command::cargo_bin("vessel")
        .unwrap()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("CARGO_HOME", dir.path().join("no-cargo"))
        .args([
            "--socket",
            socket.to_str().unwrap(),
            "gui",
            "--wait",
            "-l",
            "x",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "socket={} args=-l x",
            socket.display()
        )));
}

#[test]
fn test_gui_keeps_vessel_ui_version_in_the_foreground() {
    let dir = TestDir::new();
    fake_vessel_ui(dir.path());
    Command::cargo_bin("vessel")
        .unwrap()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("CARGO_HOME", dir.path().join("no-cargo"))
        .args(["gui", "--", "--version"])
        .assert()
        .success()
        .stdout(predicate::str::contains("args=--version"));
}

#[test]
fn test_gui_finds_vessel_ui_in_cargo_bin_when_not_on_path() {
    let dir = TestDir::new();
    let cargo_bin = dir.path().join("cargo").join("bin");
    std::fs::create_dir_all(&cargo_bin).unwrap();
    fake_vessel_ui(&cargo_bin);
    Command::cargo_bin("vessel")
        .unwrap()
        .env("PATH", "/usr/bin:/bin")
        .env("CARGO_HOME", dir.path().join("cargo"))
        .args(["gui"])
        .assert()
        .success();
    assert!(fake_vessel_ui_run(&cargo_bin).starts_with("socket="));
}

#[test]
fn test_gui_without_vessel_ui_says_how_to_install_it() {
    let dir = TestDir::new();
    Command::cargo_bin("vessel")
        .unwrap()
        .env("PATH", dir.path())
        .env("CARGO_HOME", dir.path().join("no-cargo"))
        .args(["gui"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cargo install vessel-ui"));
}

#[test]
fn test_spawn_help() {
    Command::cargo_bin("vessel")
        .unwrap()
        .args(["spawn", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Spawn a new agent"))
        .stdout(predicate::str::contains("--rows"))
        .stdout(predicate::str::contains("--cols"));
}

#[test]
fn test_spawn_list_kill_workflow() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn an agent
    let output = env
        .vessel()
        .args(["spawn", "--", "sleep", "30"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success(), "spawn should succeed");
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(!agent_id.is_empty(), "should return agent ID");

    // List agents
    env.vessel()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains(&agent_id))
        .stdout(predicate::str::contains("sleep 30"))
        .stdout(predicate::str::contains("running"));

    // Kill the agent
    env.vessel()
        .args(["kill", &agent_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Signal sent"));

    // List should show exited (need --all to see exited agents)
    std::thread::sleep(Duration::from_millis(200));
    env.vessel()
        .args(["list", "--all"])
        .assert()
        .success()
        .stdout(predicate::str::contains("exited"));
}

#[test]
fn test_list_json_retains_resolved_cwd_after_exit() {
    let mut env = TestEnv::new();
    env.start_server();

    let unique = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let requested_cwd =
        std::env::temp_dir().join(format!("vessel cwd test {} {unique}", std::process::id()));
    std::fs::create_dir(&requested_cwd).expect("create temporary cwd");
    let _cleanup = TempDirCleanup(requested_cwd.clone());
    let expected_cwd = std::fs::canonicalize(&requested_cwd).expect("canonicalize temporary cwd");
    let requested_cwd = requested_cwd.to_str().expect("temporary cwd is UTF-8");

    let output = env
        .vessel()
        .args([
            "spawn",
            "--name",
            "cwd-metadata",
            "--cwd",
            requested_cwd,
            "--",
            "bash",
        ])
        .output()
        .expect("spawn agent with cwd");
    assert!(output.status.success(), "spawn should succeed");

    let assert_cwd = |output: std::process::Output, expected_state: &str| {
        assert!(output.status.success(), "list should succeed");
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("list should emit JSON");
        let agent = json["agents"]
            .as_array()
            .expect("agents should be an array")
            .iter()
            .find(|agent| agent["id"] == "cwd-metadata")
            .expect("cwd agent should be listed");
        assert_eq!(agent["state"], expected_state);
        assert_eq!(
            agent["cwd"],
            expected_cwd.to_str().expect("expected cwd is UTF-8")
        );
    };

    let running = env
        .vessel()
        .args(["list", "--format", "json"])
        .output()
        .expect("list running agents");
    assert_cwd(running, "running");

    env.vessel()
        .args([
            "send",
            "cwd-metadata",
            "exit",
            "--enter",
            "--submit-delay-ms",
            "0",
        ])
        .assert()
        .success();
    let _wait_output = env
        .vessel()
        .args(["wait", "cwd-metadata", "--exited"])
        .output()
        .expect("wait for cwd agent to exit");

    let exited = env
        .vessel()
        .args(["list", "--all", "--format", "json"])
        .output()
        .expect("list exited agents");
    assert_cwd(exited, "exited");
}

#[test]
fn test_send_and_snapshot() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn bash
    let output = env
        .vessel()
        .args(["spawn", "--", "bash"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    std::thread::sleep(Duration::from_millis(200));

    // Send a command
    env.vessel()
        .args([
            "send",
            &agent_id,
            "echo UNIQUE_TEST_STRING_12345",
            "--newline",
        ])
        .assert()
        .success();

    std::thread::sleep(Duration::from_millis(300));

    // Snapshot should contain our output
    env.vessel()
        .args(["snapshot", &agent_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("UNIQUE_TEST_STRING_12345"));

    // Clean up
    env.vessel().args(["kill", &agent_id]).assert().success();
}

// bn-1a0f: "-" reads the payload from stdin, so a long prompt does not have to
// be quoted onto the command line.
#[test]
fn test_send_reads_text_from_stdin() {
    let mut env = TestEnv::new();
    env.start_server();

    let output = env
        .vessel()
        .args(["spawn", "--", "bash"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    std::thread::sleep(Duration::from_millis(200));

    env.vessel()
        .args(["send", &agent_id, "-", "--newline"])
        .write_stdin("echo STDIN_SOURCED_PROMPT")
        .assert()
        .success();

    std::thread::sleep(Duration::from_millis(400));

    env.vessel()
        .args(["snapshot", &agent_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("STDIN_SOURCED_PROMPT"));

    env.vessel().args(["kill", &agent_id]).assert().success();
}

// bn-1dxu: --label fans out to every matching agent, and send-keys takes the
// same selectors. With a selector the agent ID is omitted, so every positional
// is payload.
#[test]
fn test_send_label_fans_out_to_matching_agents() {
    let mut env = TestEnv::new();
    env.start_server();

    let mut ids = Vec::new();
    for _ in 0..2 {
        let output = env
            .vessel()
            .args(["spawn", "--label", "fanout", "--", "bash"])
            .output()
            .expect("failed to run spawn");
        assert!(output.status.success());
        ids.push(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }

    // An agent outside the label, to prove the selector actually filters.
    let output = env
        .vessel()
        .args(["spawn", "--label", "excluded", "--", "bash"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());
    let outsider = String::from_utf8_lossy(&output.stdout).trim().to_string();

    std::thread::sleep(Duration::from_millis(300));

    // Note: no agent ID positional, because --label was given.
    env.vessel()
        .args([
            "send",
            "echo CLI_FANOUT_MARKER",
            "--label",
            "fanout",
            "--newline",
            "--submit-delay-ms",
            "0",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("  ok"));

    std::thread::sleep(Duration::from_millis(600));

    for id in &ids {
        env.vessel()
            .args(["snapshot", id])
            .assert()
            .success()
            .stdout(predicate::str::contains("CLI_FANOUT_MARKER"));
    }

    env.vessel()
        .args(["snapshot", &outsider])
        .assert()
        .success()
        .stdout(predicate::str::contains("CLI_FANOUT_MARKER").not());

    env.vessel().args(["kill", "--all"]).assert().success();
}

// bn-1dxu: a selector that matches nothing must fail loudly.
#[test]
fn test_send_label_no_match_exits_nonzero() {
    let mut env = TestEnv::new();
    env.start_server();

    env.vessel()
        .args(["send", "hello", "--label", "nobody-has-this", "--newline"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no agents match"));
}

// bn-1dxu: an explicit ID alongside a selector is ambiguous and is rejected
// rather than guessed at.
#[test]
fn test_send_rejects_id_together_with_selector() {
    let mut env = TestEnv::new();
    env.start_server();

    env.vessel()
        .args(["send", "some-agent", "hello", "--label", "batch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not both"));
}

// bn-1dxu: send-keys with a selector -- the variadic case, where the key that
// clap parked in the ID slot has to move back to the front of the key list.
#[test]
fn test_send_keys_label_fans_out() {
    let mut env = TestEnv::new();
    env.start_server();

    let mut ids = Vec::new();
    for _ in 0..2 {
        let output = env
            .vessel()
            .args(["spawn", "--label", "keyfan", "--", "bash"])
            .output()
            .expect("failed to run spawn");
        assert!(output.status.success());
        ids.push(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }

    std::thread::sleep(Duration::from_millis(300));

    // Type the text, then submit it -- two keys, no agent ID positional.
    env.vessel()
        .args(["send", "echo KEYFAN_MARKER", "--label", "keyfan"])
        .assert()
        .success();

    std::thread::sleep(Duration::from_millis(200));

    env.vessel()
        .args(["send-keys", "enter", "--label", "keyfan"])
        .assert()
        .success()
        .stdout(predicate::str::contains("  ok"));

    std::thread::sleep(Duration::from_millis(600));

    for id in &ids {
        env.vessel()
            .args(["snapshot", id])
            .assert()
            .success()
            .stdout(predicate::str::contains("KEYFAN_MARKER"));
    }

    env.vessel().args(["kill", "--all"]).assert().success();
}

#[test]
fn test_tail() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn something that produces output
    let output = env
        .vessel()
        .args([
            "spawn",
            "--",
            "sh",
            "-c",
            "echo FIRST_LINE; echo SECOND_LINE; sleep 30",
        ])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    std::thread::sleep(Duration::from_millis(300));

    // Tail should show the output
    env.vessel()
        .args(["tail", &agent_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("FIRST_LINE"))
        .stdout(predicate::str::contains("SECOND_LINE"));

    // Clean up
    env.vessel().args(["kill", &agent_id]).assert().success();
}

#[test]
fn test_agent_not_found() {
    let mut env = TestEnv::new();
    env.start_server();

    // Try to snapshot a non-existent agent
    env.vessel()
        .args(["snapshot", "nonexistent-agent"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not found"));
}

#[test]
fn test_spawn_requires_command() {
    Command::cargo_bin("vessel")
        .unwrap()
        .args(["spawn", "--"])
        .assert()
        .failure();
}

#[test]
fn test_send_bytes_hex() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn bash
    let output = env
        .vessel()
        .args(["spawn", "--", "bash"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    std::thread::sleep(Duration::from_millis(200));

    // Send "hi\n" as hex (68 69 0a)
    env.vessel()
        .args(["send-bytes", &agent_id, "68690a"])
        .assert()
        .success();

    // Clean up
    env.vessel().args(["kill", &agent_id]).assert().success();
}

#[test]
fn test_shutdown() {
    let mut env = TestEnv::new();
    env.start_server();

    // Shutdown should succeed
    env.vessel()
        .arg("shutdown")
        .assert()
        .success()
        .stdout(predicate::str::contains("shutting down"));

    // Mark server as None so Drop doesn't try to shut it down again
    env.server_process = None;
}

#[test]
fn test_wait_for_content() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn a program that outputs text after a delay
    let output = env
        .vessel()
        .args([
            "spawn",
            "--",
            "sh",
            "-c",
            "sleep 0.2; echo MARKER_READY; sleep 30",
        ])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    // Wait should succeed when the content appears
    env.vessel()
        .args([
            "wait",
            &agent_id,
            "--contains",
            "MARKER_READY",
            "--timeout",
            "5",
            "--print",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("MARKER_READY"));

    // Clean up
    env.vessel().args(["kill", &agent_id]).assert().success();
}

#[test]
fn test_wait_timeout() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn a program that never outputs the expected content
    let output = env
        .vessel()
        .args(["spawn", "--", "sleep", "30"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    // Wait should fail after timeout
    env.vessel()
        .args([
            "wait",
            &agent_id,
            "--contains",
            "NEVER_APPEARS",
            "--timeout",
            "1",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("timeout"));

    // Clean up
    env.vessel().args(["kill", &agent_id]).assert().success();
}

#[test]
fn test_spawn_with_custom_name() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn with custom name
    let output = env
        .vessel()
        .args(["spawn", "--name", "my-worker", "--", "sleep", "30"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success(), "spawn should succeed");
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(agent_id, "my-worker", "should return the custom name");

    // List should show the custom name
    env.vessel()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("my-worker"));

    // Clean up
    env.vessel().args(["kill", "my-worker"]).assert().success();
}

#[test]
fn test_spawn_duplicate_name_fails() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn first agent with custom name
    let output = env
        .vessel()
        .args(["spawn", "--name", "unique-name", "--", "sleep", "30"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success(), "first spawn should succeed");

    // Try to spawn second agent with same name - should fail
    env.vessel()
        .args(["spawn", "--name", "unique-name", "--", "sleep", "30"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already in use"));

    // Clean up
    env.vessel()
        .args(["kill", "unique-name"])
        .assert()
        .success();
}

#[test]
fn test_exec_command() {
    let mut env = TestEnv::new();
    env.start_server();

    // Execute a simple command
    env.vessel()
        .args(["exec", "--timeout", "5", "--", "echo", "EXEC_TEST_OUTPUT"])
        .assert()
        .success()
        .stdout(predicate::str::contains("EXEC_TEST_OUTPUT"));
}

#[test]
fn test_exec_multiline_output() {
    let mut env = TestEnv::new();
    env.start_server();

    // Execute a command with multiple lines of output
    env.vessel()
        .args([
            "exec",
            "--timeout",
            "5",
            "--",
            "echo first; echo second; echo third",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("first"))
        .stdout(predicate::str::contains("second"))
        .stdout(predicate::str::contains("third"));
}

#[test]
fn test_exec_exit_code_propagation() {
    let mut env = TestEnv::new();
    env.start_server();

    // Execute a failing command - should propagate exit code
    env.vessel()
        .args(["exec", "--timeout", "5", "--", "false"])
        .assert()
        .failure()
        .code(1);

    // Execute a command that fails with code 2
    env.vessel()
        .args(["exec", "--timeout", "5", "--", "ls /nonexistent_path_12345"])
        .assert()
        .failure()
        .code(2);
}

#[test]
fn test_kill_idempotent() {
    let mut env = TestEnv::new();
    env.start_server();

    // Killing a non-existent agent should succeed (like rm -f, pkill)
    env.vessel()
        .args(["kill", "nonexistent-agent"])
        .assert()
        .success();

    // Kill --all with no agents should also succeed
    env.vessel().args(["kill", "--all"]).assert().success();

    // Spawn an agent, kill it, then kill it again (should be idempotent)
    let output = env
        .vessel()
        .args(["spawn", "--", "sleep", "100"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    // First kill succeeds
    env.vessel().args(["kill", &agent_id]).assert().success();

    // Give it time to exit
    std::thread::sleep(Duration::from_millis(100));

    // Second kill should also succeed (idempotent)
    env.vessel().args(["kill", &agent_id]).assert().success();
}

#[test]
fn test_send_key() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn bash
    let output = env
        .vessel()
        .args(["spawn", "--", "bash"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    std::thread::sleep(Duration::from_millis(200));

    // Send single keys - should all succeed
    env.vessel()
        .args(["send-keys", &agent_id, "up"])
        .assert()
        .success();

    env.vessel()
        .args(["send-keys", &agent_id, "down"])
        .assert()
        .success();

    env.vessel()
        .args(["send-keys", &agent_id, "enter"])
        .assert()
        .success();

    env.vessel()
        .args(["send-keys", &agent_id, "tab"])
        .assert()
        .success();

    env.vessel()
        .args(["send-keys", &agent_id, "ctrl-c"])
        .assert()
        .success();

    // Send multiple keys at once
    env.vessel()
        .args(["send-keys", &agent_id, "up", "down", "enter"])
        .assert()
        .success();

    // Invalid key name should fail
    env.vessel()
        .args(["send-keys", &agent_id, "invalid-key"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown key"));

    // Clean up
    env.vessel().args(["kill", &agent_id]).assert().success();
}

#[test]
fn test_wait_combined_conditions() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn bash
    let output = env
        .vessel()
        .args(["spawn", "--", "bash"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

    std::thread::sleep(Duration::from_millis(300));

    // Test 1: Wait with --stable alone should work
    env.vessel()
        .args(["wait", &agent_id, "--stable", "100", "--timeout", "5"])
        .assert()
        .success();

    // Test 2: Send some output and wait for it with --contains alone
    env.vessel()
        .args(["send", &agent_id, "echo test123", "--newline"])
        .assert()
        .success();

    env.vessel()
        .args(["wait", &agent_id, "--contains", "test123", "--timeout", "5"])
        .assert()
        .success();

    // Test 3: Combined --stable AND --contains
    // Send a command and wait for both stable screen AND specific content
    env.vessel()
        .args(["send", &agent_id, "echo hello-combined", "--newline"])
        .assert()
        .success();

    env.vessel()
        .args([
            "wait",
            &agent_id,
            "--stable",
            "100",
            "--contains",
            "hello-combined",
            "--timeout",
            "5",
        ])
        .assert()
        .success();

    // Clean up
    env.vessel().args(["kill", &agent_id]).assert().success();
}

// ============================================================================
// wait --exited tests
// ============================================================================

#[test]
fn test_immediate_exits_and_dependencies() {
    let mut env = TestEnv::new();
    env.start_server();
    for index in 0..12 {
        let name = format!("immediate-{index}");
        env.vessel()
            .args(["spawn", "--name", &name, "--", "sh", "-c", "exit 42"])
            .assert()
            .success();
        env.vessel()
            .args(["wait", "--exited", &name, "--timeout", "5"])
            .timeout(Duration::from_secs(10))
            .assert()
            .code(42);
        let dependent = format!("dependent-{index}");
        let source = format!("after-source-{index}");
        env.vessel()
            .args([
                "spawn",
                "--name",
                &source,
                "--",
                "sh",
                "-c",
                "sleep 0.03; exit 42",
            ])
            .assert()
            .success();
        env.vessel()
            .args([
                "spawn", "--name", &dependent, "--after", &source, "--", "true",
            ])
            .timeout(Duration::from_secs(10))
            .assert()
            .success();
        env.vessel()
            .args(["wait", "--exited", &dependent, "--timeout", "5"])
            .timeout(Duration::from_secs(10))
            .assert()
            .success();
    }
}

#[test]
fn test_wait_exited() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn a short-lived command that exits 0
    let output = env
        .vessel()
        .args([
            "spawn",
            "--name",
            "exit-ok",
            "--",
            "sh",
            "-c",
            "echo hello; exit 0",
        ])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());

    // Wait for it to exit
    env.vessel()
        .args(["wait", "--exited", "exit-ok", "--timeout", "10"])
        .assert()
        .success()
        .code(0);
}

#[test]
fn test_wait_exited_nonzero() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn a command that exits with code 42
    let output = env
        .vessel()
        .args(["spawn", "--name", "exit-42", "--", "sh", "-c", "exit 42"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());

    // Wait for it to exit - should propagate exit code 42
    env.vessel()
        .args(["wait", "--exited", "exit-42", "--timeout", "10"])
        .assert()
        .failure()
        .code(42);
}

#[test]
fn test_wait_exited_already_exited() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn a very short-lived command
    let output = env
        .vessel()
        .args(["spawn", "--name", "already-done", "--", "true"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());

    // Wait a bit so it definitely exits
    std::thread::sleep(Duration::from_millis(500));

    // wait --exited should return immediately since it already exited
    env.vessel()
        .args(["wait", "--exited", "already-done", "--timeout", "5"])
        .assert()
        .success()
        .code(0);
}

#[test]
fn test_wait_exited_timeout() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn a long-running command
    let output = env
        .vessel()
        .args(["spawn", "--name", "long-run", "--", "sleep", "999"])
        .output()
        .expect("failed to run spawn");
    assert!(output.status.success());

    // Wait with a very short timeout - should fail
    env.vessel()
        .args(["wait", "--exited", "long-run", "--timeout", "1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("timeout"));

    // Clean up
    env.vessel().args(["kill", "long-run"]).assert().success();
}

#[test]
fn test_wait_exited_any_returns_first_exit_and_prints_id() {
    let mut env = TestEnv::new();
    env.start_server();

    env.vessel()
        .args([
            "spawn",
            "--name",
            "fast-exit",
            "--",
            "sh",
            "-c",
            "sleep 0.2; exit 0",
        ])
        .assert()
        .success();

    env.vessel()
        .args(["spawn", "--name", "slow-exit", "--", "sleep", "999"])
        .assert()
        .success();

    env.vessel()
        .args([
            "wait",
            "--exited",
            "--any",
            "fast-exit",
            "slow-exit",
            "--timeout",
            "10",
        ])
        .assert()
        .success()
        .stdout(predicate::str::diff("fast-exit\n"));

    env.vessel().args(["kill", "slow-exit"]).assert().success();
}

#[test]
fn test_wait_exited_any_reports_all_already_exited_agents() {
    let mut env = TestEnv::new();
    env.start_server();

    env.vessel()
        .args(["spawn", "--name", "done-ok", "--", "true"])
        .assert()
        .success();

    env.vessel()
        .args(["spawn", "--name", "done-bad", "--", "sh", "-c", "exit 7"])
        .assert()
        .success();

    std::thread::sleep(Duration::from_millis(500));

    env.vessel()
        .args([
            "wait",
            "--exited",
            "--any",
            "done-ok",
            "done-bad",
            "--timeout",
            "5",
        ])
        .assert()
        .failure()
        .code(7)
        .stdout(predicate::str::diff("done-ok\ndone-bad\n"));
}

#[test]
fn test_wait_any_requires_exited() {
    let mut env = TestEnv::new();
    env.start_server();

    env.vessel()
        .args([
            "spawn",
            "--name",
            "wait-any-no-exited",
            "--",
            "sleep",
            "999",
        ])
        .assert()
        .success();

    env.vessel()
        .args(["wait", "--any", "wait-any-no-exited", "--timeout", "1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--any requires --exited"));

    env.vessel()
        .args(["kill", "wait-any-no-exited"])
        .assert()
        .success();
}

// ============================================================================
// Slash in agent name tests
// ============================================================================

#[test]
fn test_spawn_slash_name() {
    let mut env = TestEnv::new();
    env.start_server();

    // Spawn with a slash in the name
    let output = env
        .vessel()
        .args(["spawn", "--name", "parent/child", "--", "sleep", "30"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success(), "spawn should succeed");
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(agent_id, "parent/child", "should return the slash name");

    // List should show the slash name
    env.vessel()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("parent/child"));

    // Kill by slash name should work
    env.vessel()
        .args(["kill", "parent/child"])
        .assert()
        .success();
}

#[test]
fn test_spawn_slash_name_invalid() {
    let mut env = TestEnv::new();
    env.start_server();

    // Leading slash should be rejected
    env.vessel()
        .args(["spawn", "--name", "/leading", "--", "sleep", "30"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("must not start/end with '/'"));

    // Trailing slash should be rejected
    env.vessel()
        .args(["spawn", "--name", "trailing/", "--", "sleep", "30"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("must not start/end with '/'"));

    // Double slash should be rejected
    env.vessel()
        .args(["spawn", "--name", "a//b", "--", "sleep", "30"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "must not start/end with '/' or contain '//'",
        ));
}

#[test]
fn test_spawn_multi_level_slash() {
    let mut env = TestEnv::new();
    env.start_server();

    // Multi-level slash names should work
    let output = env
        .vessel()
        .args(["spawn", "--name", "a/b/c", "--", "sleep", "30"])
        .output()
        .expect("failed to run spawn");

    assert!(output.status.success(), "spawn should succeed");
    let agent_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(agent_id, "a/b/c");

    // Snapshot should work with slash names
    std::thread::sleep(Duration::from_millis(200));
    env.vessel().args(["snapshot", "a/b/c"]).assert().success();

    // Clean up
    env.vessel().args(["kill", "a/b/c"]).assert().success();
}
