//! Integration tests for vessel server/client IPC.
//!
//! Each test uses a unique socket path to avoid conflicts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use vessel::protocol::{AgentState, AttachEndReason};
use vessel::runtime;
use vessel::{Client, Request, Response, Server};

static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

const SERVER_READY_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

/// Wait for a real Ping/Pong exchange without triggering Client auto-start.
async fn wait_for_server_ready(socket_path: &Path) {
    use runtime::io::{AsyncReadExt, AsyncWriteExt};

    let deadline = runtime::time::Instant::now() + SERVER_READY_TIMEOUT;
    let mut request = serde_json::to_vec(&Request::Ping).expect("serialize Ping");
    request.push(b'\n');
    let mut expected = serde_json::to_vec(&Response::Pong).expect("serialize Pong");
    expected.push(b'\n');
    loop {
        let remaining = deadline.saturating_duration_since(runtime::time::Instant::now());
        if remaining.is_zero() {
            panic!("server did not answer Ping within {SERVER_READY_TIMEOUT:?}");
        }
        let probe_timeout = SERVER_PROBE_TIMEOUT.min(remaining);
        let probe = async {
            let mut stream = runtime::net::UnixStream::connect(socket_path)
                .await
                .map_err(|error| error.to_string())?;

            stream
                .write_all(&request)
                .await
                .map_err(|error| error.to_string())?;

            // Read only the exact size of the serialized Pong frame, never an
            // arbitrary newline-delimited response.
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

        match runtime::time::timeout(probe_timeout, probe).await {
            Ok(Ok(())) => return,
            Ok(Err(error)) if runtime::time::Instant::now() >= deadline => panic!(
                "server did not answer Ping within {SERVER_READY_TIMEOUT:?}; last probe: {error}"
            ),
            Ok(Err(_)) => {}
            Err(_) if runtime::time::Instant::now() >= deadline => panic!(
                "server did not answer Ping within {SERVER_READY_TIMEOUT:?}; last probe exceeded {probe_timeout:?}"
            ),
            Err(_) => {}
        }
        let pause = Duration::from_millis(25)
            .min(deadline.saturating_duration_since(runtime::time::Instant::now()));
        runtime::time::sleep(pause).await;
    }
}

/// Generate a unique socket path for each test.
fn unique_socket_path() -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    PathBuf::from(format!("/tmp/vessel-test-{pid}-{id}.sock"))
}

/// Helper to clean up socket after test.
struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

vessel::async_test! {
    async fn test_server_ping_pong() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server in background
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        // Connect and ping
        let mut client = Client::new(socket_path);
        let response = client.request(Request::Ping)
            .await
            .expect("request failed");

        assert!(matches!(response, Response::Pong));

        // Shutdown
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_spawn_and_list() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        let mut client = Client::new(socket_path);

        // Spawn an agent
        let response = client
            .request(Request::Spawn {
                cmd: vec!["sleep".into(), "10".into()],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, pid } => {
                assert!(pid > 0);
                id
            }
            other => panic!("expected Spawned, got {:?}", other),
        };

        // List agents
        let response = client.request(Request::List { labels: vec![] }).await.expect("list failed");

        match response {
            Response::Agents { agents } => {
                assert_eq!(agents.len(), 1);
                assert_eq!(agents[0].id, agent_id);
                assert_eq!(agents[0].command, vec!["sleep", "10"]);
                assert_eq!(agents[0].cwd, None);
            }
            other => panic!("expected Agents, got {:?}", other),
        }

        // Kill the agent
        let response = client
            .request(Request::Kill {
                id: Some(agent_id),
                labels: vec![],
                all: false,
                signal: 15,
                proc_filter: None,
            })
            .await
            .expect("kill failed");

        assert!(matches!(response, Response::Ok));

        // Shutdown
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_spawn_send_snapshot() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        let mut client = Client::new(socket_path);

        // Spawn bash
        let response = client
            .request(Request::Spawn {
                cmd: vec!["bash".into()],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, .. } => id,
            other => panic!("expected Spawned, got {:?}", other),
        };

        // Give bash time to start
        runtime::time::sleep(Duration::from_millis(200)).await;

        // Send a command
        let response = client
            .request(Request::Send {
                id: Some(agent_id.clone()),
                labels: Vec::new(),
                all: false,
                proc_filter: None,
                data: "echo VESSEL_TEST_OUTPUT".into(),
                newline: true,
                enter: false,
                submit_delay_ms: None,
                paste: false,
            })
            .await
            .expect("send failed");

        assert!(matches!(response, Response::Ok));

        // Wait for command to execute
        runtime::time::sleep(Duration::from_millis(300)).await;

        // Get snapshot
        let response = client
            .request(Request::Snapshot {
                id: agent_id.clone(),
                strip_colors: true,
            })
            .await
            .expect("snapshot failed");

        match response {
            Response::Snapshot { content, .. } => {
                assert!(
                    content.contains("VESSEL_TEST_OUTPUT"),
                    "snapshot should contain our output: {}",
                    content
                );
            }
            other => panic!("expected Snapshot, got {:?}", other),
        }

        // Kill and shutdown
        let _ = client
            .request(Request::Kill {
                id: Some(agent_id),
                labels: vec![],
                all: false,
                signal: 9,
                proc_filter: None,
            })
            .await;
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_agent_not_found() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        let mut client = Client::new(socket_path);

        // Try to snapshot a non-existent agent
        let response = client
            .request(Request::Snapshot {
                id: "nonexistent-agent".into(),
                strip_colors: true,
            })
            .await
            .expect("request failed");

        match response {
            Response::Error { message } => {
                assert!(message.contains("not found"));
            }
            other => panic!("expected Error, got {:?}", other),
        }

        // Shutdown
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_screen_cursor_movement() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        let mut client = Client::new(socket_path);

        // Spawn a shell that does cursor movement
        // \r moves cursor to beginning of line, so "ABC\rX" becomes "XBC"
        let response = client
            .request(Request::Spawn {
                cmd: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf "ABC\rX"; sleep 10"#.into(),
                ],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, .. } => id,
            other => panic!("expected Spawned, got {:?}", other),
        };

        // Wait for output
        runtime::time::sleep(Duration::from_millis(200)).await;

        // Get snapshot
        let response = client
            .request(Request::Snapshot {
                id: agent_id.clone(),
                strip_colors: true,
            })
            .await
            .expect("snapshot failed");

        match response {
            Response::Snapshot { content, .. } => {
                assert!(
                    content.contains("XBC"),
                    "cursor movement should produce XBC: {}",
                    content
                );
            }
            other => panic!("expected Snapshot, got {:?}", other),
        }

        // Cleanup
        let _ = client
            .request(Request::Kill {
                id: Some(agent_id),
                labels: vec![],
                all: false,
                signal: 9,
                proc_filter: None,
            })
            .await;
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_transcript_tail() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        let mut client = Client::new(socket_path);

        // Spawn something that produces output
        let response = client
            .request(Request::Spawn {
                cmd: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo LINE_ONE; echo LINE_TWO; sleep 10".into(),
                ],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, .. } => id,
            other => panic!("expected Spawned, got {:?}", other),
        };

        // Wait for output
        runtime::time::sleep(Duration::from_millis(200)).await;

        // Get tail
        let response = client
            .request(Request::Tail {
                id: agent_id.clone(),
                lines: 10,
                follow: false,
            })
            .await
            .expect("tail failed");

        match response {
            Response::Output { data, .. } => {
                let text = String::from_utf8_lossy(&data);
                assert!(text.contains("LINE_ONE"), "should contain LINE_ONE: {}", text);
                assert!(text.contains("LINE_TWO"), "should contain LINE_TWO: {}", text);
            }
            other => panic!("expected Output, got {:?}", other),
        }

        // Cleanup
        let _ = client
            .request(Request::Kill {
                id: Some(agent_id),
                labels: vec![],
                all: false,
                signal: 9,
                proc_filter: None,
            })
            .await;
        let _ = client.request(Request::Shutdown).await;
    }
}

// ============================================================================
// Attach mode tests
// ============================================================================

vessel::async_test! {
    async fn test_attach_and_detach() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        // Spawn an agent using regular client
        let mut client = Client::new(socket_path.clone());
        let response = client
            .request(Request::Spawn {
                cmd: vec!["bash".into()],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, .. } => id,
            other => panic!("expected Spawned, got {:?}", other),
        };

        runtime::time::sleep(Duration::from_millis(100)).await;

        // Now connect directly for attach (bypassing Client wrapper)
        let mut stream = runtime::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect failed");

        // Send attach request
        let attach_req = Request::Attach {
            id: agent_id.clone(),
            readonly: false,
            framing: None,
        };
        let mut json = serde_json::to_string(&attach_req).unwrap();
        json.push('\n');

        use runtime::io::AsyncWriteExt;
        stream.write_all(json.as_bytes()).await.expect("write failed");

        // Read AttachStarted response
        use runtime::io::AsyncBufReadExt;
        let mut reader = runtime::io::BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read failed");

        let response: Response = serde_json::from_str(&line).expect("parse failed");
        match response {
            Response::AttachStarted { id, size, framing: None } => {
                assert_eq!(id, agent_id);
                assert_eq!(size, (24, 80));
            }
            other => panic!("expected AttachStarted, got {:?}", other),
        }

        // Detach by closing the connection (simulates client disconnect)
        drop(reader);
        drop(stream);

        // Give server time to process detach
        runtime::time::sleep(Duration::from_millis(100)).await;

        // Verify agent is still running (detach shouldn't kill it)
        let response = client.request(Request::List { labels: vec![] }).await.expect("list failed");
        match response {
            Response::Agents { agents } => {
                assert_eq!(agents.len(), 1);
                assert_eq!(agents[0].id, agent_id);
            }
            other => panic!("expected Agents, got {:?}", other),
        }

        // Cleanup
        let _ = client
            .request(Request::Kill {
                id: Some(agent_id),
                labels: vec![],
                all: false,
                signal: 9,
                proc_filter: None,
            })
            .await;
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_attach_readonly_mode() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        // Spawn an agent that produces output
        let mut client = Client::new(socket_path.clone());
        let response = client
            .request(Request::Spawn {
                cmd: vec!["sh".into(), "-c".into(), "echo HELLO; sleep 10".into()],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, .. } => id,
            other => panic!("expected Spawned, got {:?}", other),
        };

        runtime::time::sleep(Duration::from_millis(200)).await;

        // Connect for readonly attach
        let mut stream = runtime::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect failed");

        let attach_req = Request::Attach {
            id: agent_id.clone(),
            readonly: true,
            framing: None,
        };
        let mut json = serde_json::to_string(&attach_req).unwrap();
        json.push('\n');

        use runtime::io::AsyncWriteExt;
        use runtime::io::AsyncReadExt;
        stream.write_all(json.as_bytes()).await.expect("write failed");

        // Read AttachStarted (may include initial screen data after the JSON)
        let mut buf = vec![0u8; 65536];
        let n = stream.read(&mut buf).await.expect("read failed");
        // Find the newline that terminates the JSON response
        let newline_pos = buf[..n].iter().position(|&b| b == b'\n').expect("no newline");
        let response: Response = serde_json::from_slice(&buf[..newline_pos]).expect("parse failed");

        assert!(matches!(response, Response::AttachStarted { .. }));

        // In readonly mode, we should still receive PTY output
        // The agent already printed "HELLO", so we may or may not see it depending on timing
        // Just verify we can read without error

        // Close connection
        drop(stream);

        // Cleanup
        let _ = client
            .request(Request::Kill {
                id: Some(agent_id),
                labels: vec![],
                all: false,
                signal: 9,
                proc_filter: None,
            })
            .await;
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_attach_nonexistent_agent() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        // Connect and try to attach to non-existent agent
        let mut stream = runtime::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect failed");

        let attach_req = Request::Attach {
            id: "nonexistent-agent".into(),
            readonly: false,
            framing: None,
        };
        let mut json = serde_json::to_string(&attach_req).unwrap();
        json.push('\n');

        use runtime::io::AsyncWriteExt;
        stream.write_all(json.as_bytes()).await.expect("write failed");

        // Should get error response
        use runtime::io::AsyncBufReadExt;
        let mut reader = runtime::io::BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read failed");

        let response: Response = serde_json::from_str(&line).expect("parse failed");
        match response {
            Response::Error { message } => {
                assert!(message.contains("not found"));
            }
            other => panic!("expected Error, got {:?}", other),
        }

        // Cleanup
        let mut client = Client::new(socket_path);
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_attach_receives_output() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        // Spawn agent
        let mut client = Client::new(socket_path.clone());
        let response = client
            .request(Request::Spawn {
                cmd: vec!["bash".into()],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, .. } => id,
            other => panic!("expected Spawned, got {:?}", other),
        };

        runtime::time::sleep(Duration::from_millis(100)).await;

        // Connect for attach
        let mut stream = runtime::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect failed");

        let attach_req = Request::Attach {
            id: agent_id.clone(),
            readonly: false,
            framing: None,
        };
        let mut json = serde_json::to_string(&attach_req).unwrap();
        json.push('\n');

        use runtime::io::AsyncWriteExt;
        use runtime::io::AsyncReadExt;
        stream.write_all(json.as_bytes()).await.expect("write failed");

        // Read AttachStarted
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await.expect("read failed");
        let line_end = buf[..n].iter().position(|&b| b == b'\n').unwrap_or(n);
        let response: Response = serde_json::from_slice(&buf[..line_end]).expect("parse failed");
        assert!(matches!(response, Response::AttachStarted { .. }));

        // Send a command through the attach connection
        let cmd = b"echo ATTACH_TEST_OUTPUT\n";
        stream.write_all(cmd).await.expect("write failed");

        // Read output - may come in multiple chunks
        let mut output = Vec::new();
        let deadline = runtime::time::Instant::now() + Duration::from_secs(2);

        while runtime::time::Instant::now() < deadline {
            // Poll with a short sleep instead of timeout
            runtime::time::sleep(Duration::from_millis(50)).await;
            // Try a non-blocking-ish read
            let mut chunk = vec![0u8; 4096];
            match runtime::time::timeout(Duration::from_millis(50), stream.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => {
                    output.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&output);
                    if text.contains("ATTACH_TEST_OUTPUT") {
                        break;
                    }
                }
                _ => {}
            }
        }

        let text = String::from_utf8_lossy(&output);
        assert!(
            text.contains("ATTACH_TEST_OUTPUT"),
            "should receive command output through attach: {}",
            text
        );

        // Cleanup
        drop(stream);
        let _ = client
            .request(Request::Kill {
                id: Some(agent_id),
                labels: vec![],
                all: false,
                signal: 9,
                proc_filter: None,
            })
            .await;
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_attach_agent_exit() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        // Spawn agent that will exit quickly
        let mut client = Client::new(socket_path.clone());
        let response = client
            .request(Request::Spawn {
                cmd: vec!["sh".into(), "-c".into(), "sleep 0.5; exit 42".into()],
                rows: 24,
                cols: 80,
                name: None,
                labels: vec![],
                timeout: None,
                max_output: None,
                env: vec![],
                cwd: None,
                no_resize: false,
                record: false,
                memory_limit: None,
            })
            .await
            .expect("spawn failed");

        let agent_id = match response {
            Response::Spawned { id, .. } => id,
            other => panic!("expected Spawned, got {:?}", other),
        };

        // Connect for attach before agent exits
        let mut stream = runtime::net::UnixStream::connect(&socket_path)
            .await
            .expect("connect failed");

        let attach_req = Request::Attach {
            id: agent_id.clone(),
            readonly: false,
            framing: None,
        };
        let mut json = serde_json::to_string(&attach_req).unwrap();
        json.push('\n');

        use runtime::io::AsyncWriteExt;
        use runtime::io::AsyncReadExt;
        stream.write_all(json.as_bytes()).await.expect("write failed");

        // Read AttachStarted
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await.expect("read failed");
        let line_end = buf[..n].iter().position(|&b| b == b'\n').unwrap_or(n);
        let response: Response = serde_json::from_slice(&buf[..line_end]).expect("parse failed");
        assert!(matches!(response, Response::AttachStarted { .. }));

        // Wait for agent to exit and receive AttachEnded
        let mut received_end = false;
        let deadline = runtime::time::Instant::now() + Duration::from_secs(3);

        while runtime::time::Instant::now() < deadline && !received_end {
            match runtime::time::timeout(Duration::from_millis(100), stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    // Try to parse as JSON (AttachEnded message)
                    if buf[0] == b'{' {
                        if let Ok(response) = serde_json::from_slice::<Response>(&buf[..n]) {
                            if let Response::AttachEnded { reason } = response {
                                match reason {
                                    AttachEndReason::AgentExited { exit_code } => {
                                        assert_eq!(exit_code, Some(42));
                                        received_end = true;
                                    }
                                    other => panic!("expected AgentExited, got {:?}", other),
                                }
                            }
                        }
                    }
                }
                Ok(Ok(0)) => break, // Connection closed
                _ => {}
            }
        }

        assert!(received_end, "should receive AttachEnded when agent exits");

        // Cleanup
        drop(stream);
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_kill_all() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        let mut client = Client::new(socket_path);

        // Spawn multiple agents
        for i in 0..3 {
            let response = client
                .request(Request::Spawn {
                    cmd: vec!["sleep".into(), "10".into()],
                    rows: 24,
                    cols: 80,
                    name: Some(format!("agent-{i}")),
                    labels: vec![],
                    timeout: None,
                    max_output: None,
                    env: vec![],
                    cwd: None,
                    no_resize: false,
                    record: false,
                    memory_limit: None,
                })
                .await
                .expect("spawn failed");

            assert!(matches!(response, Response::Spawned { .. }));
        }

        // Verify we have 3 agents
        let response = client.request(Request::List { labels: vec![] }).await.expect("list failed");
        match &response {
            Response::Agents { agents } => {
                assert_eq!(agents.len(), 3, "should have 3 agents");
            }
            other => panic!("expected Agents, got {:?}", other),
        }

        // Kill all agents
        let response = client
            .request(Request::Kill {
                id: None,
                labels: vec![],
                all: true,
                signal: 9,
                proc_filter: None,
            })
            .await
            .expect("kill --all failed");

        assert!(matches!(response, Response::Ok));

        // Give agents time to exit
        runtime::time::sleep(Duration::from_millis(200)).await;

        // Verify all agents are gone (or exited)
        let response = client.request(Request::List { labels: vec![] }).await.expect("list failed");
        match response {
            Response::Agents { agents } => {
                let running: Vec<_> = agents.iter().filter(|a| a.state == AgentState::Running).collect();
                assert!(running.is_empty(), "no agents should be running after kill --all, got: {:?}", running);
            }
            other => panic!("expected Agents, got {:?}", other),
        }

        // Shutdown
        let _ = client.request(Request::Shutdown).await;
    }
}

vessel::async_test! {
    async fn test_kill_all_no_agents() {
        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        // Start server
        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });

        wait_for_server_ready(&socket_path).await;

        let mut client = Client::new(socket_path);

        // Kill all when there are no agents - should return error
        let response = client
            .request(Request::Kill {
                id: None,
                labels: vec![],
                all: true,
                signal: 9,
                proc_filter: None,
            })
            .await
            .expect("request failed");

        match response {
            Response::Error { message } => {
                assert!(message.contains("no running agents"), "should say no running agents: {}", message);
            }
            other => panic!("expected Error, got {:?}", other),
        }

        // Shutdown
        let _ = client.request(Request::Shutdown).await;
    }
}

// A client that streams a frame larger than the IPC cap (with no newline, so it
// is never a valid request) must be rejected without dispatching a request, and
// the server must keep serving other clients (CWE-400).
vessel::async_test! {
    async fn test_oversized_frame_rejected_without_dispatch() {
        use vessel::runtime::io::{AsyncReadExt, AsyncWriteExt};
        use vessel::runtime::net::UnixStream;

        let socket_path = unique_socket_path();
        let _cleanup = SocketCleanup(socket_path.clone());

        let server_socket = socket_path.clone();
        runtime::task::spawn(async move {
            let mut server = Server::new(server_socket);
            let _ = server.run().await;
        });
        wait_for_server_ready(&socket_path).await;

        // Stream 2 MiB with no newline: exceeds the 1 MiB frame cap.
        let mut stream = UnixStream::connect(&socket_path).await.expect("connect");
        let blob = vec![b'x'; 2 * 1024 * 1024];
        // The write may fail with a broken pipe once the server closes the
        // connection after tripping the cap; that is the expected outcome.
        let _ = stream.write_all(&blob).await;

        // Drain whatever the server sent before closing. If it replied at all,
        // it must be the size-limit error, never a dispatched result.
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp).await;
        if !resp.is_empty() {
            let text = String::from_utf8_lossy(&resp);
            assert!(
                text.contains("exceeds maximum size"),
                "unexpected response to oversized frame: {text}"
            );
        }
        drop(stream);

        // The server survived the flood (no OOM/crash) and still serves clients.
        let mut client = Client::new(socket_path);
        let response = client
            .request(Request::Ping)
            .await
            .expect("server should still respond after rejecting oversized frame");
        assert!(matches!(response, Response::Pong));

        let _ = client.request(Request::Shutdown).await;
    }
}
