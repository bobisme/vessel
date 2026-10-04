//! Deadline enforcement over the real attach protocol and executable.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use vessel::protocol::AttachEndReason;
use vessel::{AgentState, Event, ExitReason, Request, Response};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    socket: PathBuf,
    server: Child,
}

impl Fixture {
    fn new() -> Self {
        let socket = std::env::temp_dir().join(format!(
            "vessel-attached-timeout-{}-{}.sock",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let server = Command::new(env!("CARGO_BIN_EXE_vessel"))
            .arg("--socket")
            .arg(&socket)
            .arg("server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start fixture server");
        let fixture = Self { socket, server };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(mut stream) = UnixStream::connect(&fixture.socket) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .expect("bound readiness read");
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .expect("bound readiness write");
                send(&mut stream, &Request::Ping);
                if matches!(response(&mut BufReader::new(stream)), Response::Pong) {
                    return fixture;
                }
            }
            assert!(
                Instant::now() < deadline,
                "fixture server must become ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn request(&self, request: &Request) -> Response {
        let mut stream = self.connect();
        send(&mut stream, request);
        response(&mut BufReader::new(stream))
    }

    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).expect("connect exact fixture socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(12)))
            .expect("bound socket reads");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("bound socket writes");
        stream
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(&self.socket) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = stream.write_all(b"{\"type\":\"shutdown\"}\n");
            let _ = BufReader::new(stream).read_line(&mut String::new());
        }
        let deadline = Instant::now() + Duration::from_secs(7);
        while self.server.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn send(stream: &mut UnixStream, request: &Request) {
    serde_json::to_writer(&mut *stream, request).expect("serialize protocol request");
    stream.write_all(b"\n").expect("send protocol frame");
}

fn response(reader: &mut BufReader<UnixStream>) -> Response {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read bounded response frame");
    serde_json::from_str(&line).expect("decode protocol response")
}

fn attach_ended(reader: &mut BufReader<UnixStream>) -> (Response, Vec<u8>) {
    let mut output = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let count = reader
            .read(&mut chunk)
            .expect("attach must end at timeout while connection stays open");
        assert!(count > 0, "attach must report terminal reason before EOF");
        output.extend_from_slice(&chunk[..count]);
        let marker = b"{\"type\":\"attach_ended\"";
        if let Some(index) = output
            .windows(marker.len())
            .position(|bytes| bytes == marker)
            && let Some(end) = output[index..].iter().position(|byte| *byte == b'\n')
        {
            let ended = serde_json::from_slice(&output[index..index + end])
                .expect("decode attach terminal frame");
            return (ended, output);
        }
        assert!(
            output.len() <= 64 * 1024,
            "fixture output must stay bounded"
        );
    }
}

fn check_attached_timeout(ignore_term: bool) {
    let fixture = Fixture::new();
    let id = "attached-deadline";
    let mut events = fixture.connect();
    send(
        &mut events,
        &Request::Events {
            replay_exits: false,
            filter: vec![id.into()],
            include_output: false,
        },
    );
    let mut events = BufReader::new(events);
    let script = if ignore_term {
        "trap '' TERM; echo ATTACHED_READY; while :; do sleep 0.05; done"
    } else {
        "echo ATTACHED_READY; exec sleep 30"
    };
    let started = Instant::now();
    assert!(matches!(
        fixture.request(&Request::Spawn {
            cmd: vec!["sh".into(), "-c".into(), script.into()],
            rows: 24,
            cols: 80,
            name: Some(id.into()),
            labels: vec![],
            timeout: Some(2),
            max_output: None,
            env: vec![],
            cwd: None,
            no_resize: false,
            record: false,
            memory_limit: None,
        }),
        Response::Spawned { .. }
    ));
    let mut attach = fixture.connect();
    send(
        &mut attach,
        &Request::Attach {
            id: id.into(),
            readonly: true,
            framing: None,
        },
    );
    let mut attach = BufReader::new(attach);
    assert!(matches!(
        response(&mut attach),
        Response::AttachStarted { .. }
    ));
    let expected_code = if ignore_term { 137 } else { 143 };
    let (ended, output) = attach_ended(&mut attach);
    assert!(
        String::from_utf8_lossy(&output).contains("ATTACHED_READY"),
        "child must initialize signal behavior before timeout"
    );
    assert!(
        matches!(ended, Response::AttachEnded { reason: AttachEndReason::AgentExited { exit_code: Some(code) } } if code == expected_code)
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(if ignore_term { 7 } else { 2 }),
        "timeout/grace must not fire early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(if ignore_term { 10 } else { 5 }),
        "attached deadline enforcement must remain prompt: {elapsed:?}"
    );
    loop {
        if let Response::Event(Event::AgentExited {
            id: exited_id,
            exit_code,
        }) = response(&mut events)
        {
            assert_eq!(exited_id, id);
            assert_eq!(exit_code, Some(expected_code));
            break;
        }
    }
    assert!(
        matches!(fixture.request(&Request::List { labels: vec![] }), Response::Agents { agents }
        if agents.len() == 1 && agents[0].state == AgentState::Exited
        && agents[0].exit_code == Some(expected_code) && agents[0].exit_reason == Some(ExitReason::Timeout))
    );
    events
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(150)))
        .expect("bound duplicate-event check");
    let error = events
        .read_line(&mut String::new())
        .expect_err("exactly one lifecycle exit event is published");
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ));
}

#[test]
fn attached_sleeping_child_obeys_timeout() {
    check_attached_timeout(false);
}

#[test]
fn attached_term_ignoring_child_obeys_five_second_grace() {
    check_attached_timeout(true);
}
