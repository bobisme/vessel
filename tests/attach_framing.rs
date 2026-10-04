//! Actual executable/PTY output framing and keyboard delivery regressions.
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use vessel::protocol::AttachFraming;
use vessel::{Request, Response};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    socket: PathBuf,
    server: Child,
}

impl Fixture {
    fn new() -> Self {
        let socket = unique_socket();
        let server = Command::new(env!("CARGO_BIN_EXE_vessel"))
            .args(["--socket", socket.to_str().expect("socket path"), "server"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start server");
        let mut fixture = Self { socket, server };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(mut socket) = UnixStream::connect(&fixture.socket) {
                socket
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .expect("readiness bound");
                socket
                    .set_write_timeout(Some(Duration::from_millis(200)))
                    .expect("readiness write bound");
                if socket.write_all(b"{\"type\":\"ping\"}\n").is_ok() {
                    let mut line = String::new();
                    if BufReader::new(socket).read_line(&mut line).is_ok()
                        && matches!(serde_json::from_str::<Response>(&line), Ok(Response::Pong))
                    {
                        return fixture;
                    }
                }
            }
            assert!(
                fixture.server.try_wait().expect("poll server").is_none(),
                "server exited"
            );
            assert!(Instant::now() < deadline, "server readiness deadline");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn request(&self, request: &Request) -> Response {
        let mut socket = UnixStream::connect(&self.socket).expect("connect fixture");
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read deadline");
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .expect("write deadline");
        serde_json::to_writer(&mut socket, request).expect("encode request");
        socket.write_all(b"\n").expect("request delimiter");
        let mut line = String::new();
        BufReader::new(socket)
            .read_line(&mut line)
            .expect("response");
        serde_json::from_str(&line).expect("decode response")
    }

    fn spawn(&self, id: &str, script: &str) {
        assert!(matches!(
            self.request(&Request::Spawn {
                cmd: vec!["sh".into(), "-c".into(), script.into()],
                rows: 24,
                cols: 80,
                name: Some(id.into()),
                labels: vec![],
                timeout: Some(10),
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            }),
            Response::Spawned { .. }
        ));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(mut socket) = UnixStream::connect(&self.socket) {
            let _ = socket.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = socket.write_all(b"{\"type\":\"shutdown\"}\n");
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.server.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn unique_socket() -> PathBuf {
    std::env::temp_dir().join(format!(
        "vessel-framing-{}-{}.sock",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn accept_cli(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).expect("bounded mock accept");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match listener.accept() {
            Ok((peer, _)) => {
                peer.set_write_timeout(Some(Duration::from_secs(3)))
                    .expect("mock write deadline");
                return peer;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "mock accept deadline");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("mock accept: {error}"),
        }
    }
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(
        &u32::try_from(payload.len())
            .expect("test payload")
            .to_be_bytes(),
    );
    bytes.extend_from_slice(payload);
    bytes
}

struct Cli {
    child: Child,
    master: File,
    slave: File,
    original_termios: nix::sys::termios::Termios,
    bytes: Vec<u8>,
}

impl Cli {
    fn new(socket: &std::path::Path, id: &str) -> Self {
        let pty = nix::pty::openpty(None, None).expect("CLI terminal");
        let master = File::from(pty.master);
        let slave = File::from(pty.slave);
        let original_termios =
            nix::sys::termios::tcgetattr(&slave).expect("original terminal state");
        nix::fcntl::fcntl(
            &master,
            nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )
        .expect("nonblocking PTY");
        let child = Command::new(env!("CARGO_BIN_EXE_vessel"))
            .args([
                "--socket",
                socket.to_str().expect("socket path"),
                "attach",
                id,
            ])
            .stdin(slave.try_clone().expect("stdin PTY"))
            .stdout(slave.try_clone().expect("stdout PTY"))
            .stderr(slave.try_clone().expect("stderr PTY"))
            .spawn()
            .expect("start actual CLI");
        Self {
            child,
            master,
            slave,
            original_termios,
            bytes: Vec::new(),
        }
    }

    fn drain(&mut self) {
        let mut buf = [0; 4096];
        loop {
            match self.master.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => self.bytes.extend_from_slice(&buf[..n]),
            }
        }
        assert!(self.bytes.len() < 1024 * 1024, "bounded fixture output");
    }

    fn until(&mut self, marker: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.drain();
            if self
                .bytes
                .windows(marker.len())
                .any(|window| window == marker)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "missing marker {:?}: {:?}",
                marker,
                String::from_utf8_lossy(&self.bytes)
            );
            assert!(
                self.child.try_wait().expect("poll CLI").is_none(),
                "CLI exited before marker"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn finish(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.drain();
            if let Some(status) = self.child.try_wait().expect("poll CLI") {
                self.drain();
                assert_eq!(
                    nix::sys::termios::tcgetattr(&self.slave).expect("restored terminal"),
                    self.original_termios,
                    "raw mode restored"
                );
                return status;
            }
            assert!(Instant::now() < deadline, "CLI exit deadline");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn actual_cli_keyboard_across_output_and_final_byte_twenty_times() {
    let fixture = Fixture::new();
    for iteration in 0..20 {
        let id = format!("framed-{iteration}");
        // No exit until the keyboard trigger, so READY proves actual attachment.
        // Repeated output while stdin is pending must not create competing reads.
        fixture.spawn(&id, "echo READY; read start; i=0; while [ $i -lt 12 ]; do echo FRAME$i; i=$((i+1)); sleep 0.015; done; echo INPUT_NOW; read line; printf x; exit 3");
        let mut cli = Cli::new(&fixture.socket, &id);
        cli.until(b"READY");
        cli.master
            .write_all(b"start\n")
            .expect("first keyboard barrier");
        cli.until(b"INPUT_NOW");
        cli.master
            .write_all(b"trigger\n")
            .expect("real keyboard input");
        assert!(
            cli.finish().success(),
            "retain successful attach status policy"
        );
        let output = String::from_utf8_lossy(&cli.bytes);
        assert!(
            output
                .replace('\r', "")
                .contains(&format!("x\nAgent {id} exited with code 3")),
            "final output and real exit: {output:?}"
        );
        assert!(
            !output.contains("attach_ended"),
            "no control frame rendered"
        );
    }
}

#[test]
fn legacy_request_and_ack_keep_exact_wire_shape() {
    let request: Request = serde_json::from_str(r#"{"type":"attach","id":"old","readonly":true}"#)
        .expect("old request");
    assert_eq!(
        serde_json::to_string(&request).expect("old serialization"),
        r#"{"type":"attach","id":"old","readonly":true}"#
    );
    let response: Response =
        serde_json::from_str(r#"{"type":"attach_started","id":"old","size":[24,80]}"#)
            .expect("old ack");
    assert_eq!(
        serde_json::to_string(&response).expect("old serialization"),
        r#"{"type":"attach_started","id":"old","size":[24,80]}"#
    );
    let request = Request::Attach {
        id: "new".into(),
        readonly: false,
        framing: Some(AttachFraming::LengthPrefixedV1),
    };
    assert!(
        serde_json::to_string(&request)
            .expect("new serialization")
            .contains("length_prefixed_v1")
    );
}

#[test]
fn old_ack_is_rejected_before_raw_mode() {
    let socket = unique_socket();
    let listener = UnixListener::bind(&socket).expect("mock old server");
    let mut cli = Cli::new(&socket, "old");
    let mut peer = accept_cli(&listener);
    peer.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("request deadline");
    let mut request = String::new();
    BufReader::new(peer.try_clone().expect("peer reader"))
        .read_line(&mut request)
        .expect("new request");
    assert!(request.contains("length_prefixed_v1"));
    peer.write_all(b"{\"type\":\"attach_started\",\"id\":\"old\",\"size\":[24,80]}\nNOT_SCREEN")
        .expect("old ack");
    assert!(!cli.finish().success());
    let output = String::from_utf8_lossy(&cli.bytes);
    assert!(output.contains("did not acknowledge"));
    assert!(!output.contains("NOT_SCREEN"));
    std::fs::remove_file(socket).expect("remove own mock socket");
}

#[test]
fn actual_cli_preserves_coalesced_handshake_tail_and_fragmented_literal_json() {
    let socket = unique_socket();
    let listener = UnixListener::bind(&socket).expect("framed mock server");
    let mut cli = Cli::new(&socket, "framed");
    let mut peer = accept_cli(&listener);
    let literal = br#"{"type":"attach_ended","reason":{"agent_exited":{"exit_code":99}}}"#;
    let mut bytes = b"{\"type\":\"attach_started\",\"id\":\"framed\",\"size\":[24,80],\"framing\":\"length_prefixed_v1\"}\n".to_vec();
    bytes.extend(frame(1, literal));
    bytes.extend(frame(1, b"x"));
    let terminal = frame(2, br#"{"agent_exited":{"exit_code":3}}"#);
    // Ack and complete data frames share a write. Terminal header and payload
    // are then split bytewise, with no heuristic output/JSON boundary.
    peer.write_all(&bytes).expect("coalesced ack and data");
    for byte in terminal {
        // A broken implementation may already have treated literal DATA as
        // termination and closed its socket. Diagnose via the output oracle,
        // not an incidental mock writer BrokenPipe.
        if peer.write_all(&[byte]).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(cli.finish().success());
    let output = String::from_utf8_lossy(&cli.bytes);
    assert!(
        output.contains(std::str::from_utf8(literal).expect("literal UTF8")),
        "literal control JSON is DATA: {output:?}"
    );
    assert!(output.contains("Agent framed exited with code 3"));
    std::fs::remove_file(socket).expect("remove own mock socket");
}

#[test]
fn invalid_handshakes_reject_before_raw_mode() {
    for (reply, diagnostic) in [
        (b"{\"type\":\"attach_started\",\"id\":\"wrong\",\"size\":[24,80],\"framing\":\"length_prefixed_v1\"}\n".to_vec(), "did not acknowledge"),
        (vec![b'x'; 16 * 1024 + 1], "exceeds 16 KiB"),
    ] {
        let socket = unique_socket();
        let listener = UnixListener::bind(&socket).expect("invalid mock server");
        let mut cli = Cli::new(&socket, "requested");
        let mut peer = accept_cli(&listener);
        peer.write_all(&reply).expect("invalid handshake");
        assert!(!cli.finish().success());
        assert!(String::from_utf8_lossy(&cli.bytes).contains(diagnostic));
        std::fs::remove_file(socket).expect("remove own mock socket");
    }
}

#[test]
fn actual_cli_rejects_bad_frames_and_restores_terminal_on_eof() {
    for (wire, diagnostic) in [
        (frame(1, b"ordinary data"), "connection lost"),
        (vec![1, 0, 0], "truncated attach frame"),
        (vec![1, 0, 0, 0, 2, b'x'], "truncated attach frame"),
        (vec![9, 0, 0, 0, 0], "unknown attach frame tag"),
        (vec![1, 255, 255, 255, 255], "exceeds 64 KiB"),
        (frame(2, b"not json"), "invalid attach terminal frame"),
    ] {
        let socket = unique_socket();
        let listener = UnixListener::bind(&socket).expect("malformed mock server");
        let mut cli = Cli::new(&socket, "requested");
        let mut peer = accept_cli(&listener);
        let mut bytes = b"{\"type\":\"attach_started\",\"id\":\"requested\",\"size\":[24,80],\"framing\":\"length_prefixed_v1\"}\n".to_vec();
        bytes.extend(wire);
        peer.write_all(&bytes).expect("bad frame reply");
        // Drain the client's request before orderly write-side EOF, avoiding
        // reset-on-unread-input masking the intended decoder EOF diagnostic.
        peer.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("request deadline");
        let mut request = String::new();
        BufReader::new(peer.try_clone().expect("request reader"))
            .read_line(&mut request)
            .expect("read request");
        peer.shutdown(std::net::Shutdown::Write)
            .expect("server output EOF");
        assert!(!cli.finish().success());
        let output = String::from_utf8_lossy(&cli.bytes);
        assert!(
            output.contains(diagnostic),
            "expected {diagnostic}: {output:?}"
        );
        std::fs::remove_file(socket).expect("remove own mock socket");
    }
}
