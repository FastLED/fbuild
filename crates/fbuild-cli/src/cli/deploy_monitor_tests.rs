//! Regression tests for FastLED/fbuild#2321: `fbuild monitor --halt-on-error`
//! must detach and return a non-zero `FbuildError::SerialError` rather than
//! exiting 0, and invalid regex / timeout options must fail up front with typed
//! errors instead of being silently ignored or panicking.

use super::{MonitorSessionOptions, run_monitor, run_monitor_session};
use fbuild_core::FbuildError;
use fbuild_serial::{SerialClientMessage, SerialServerMessage};
use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_tungstenite::{accept_async, tungstenite::Message};

/// What the mock daemon observed before the monitor socket closed.
struct MockOutcome {
    messages: Vec<SerialClientMessage>,
    close_seen: bool,
}

struct MockMonitorServer {
    ws_url: String,
    received: JoinHandle<MockOutcome>,
}

impl MockMonitorServer {
    async fn start(events: Vec<SerialServerMessage>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral monitor port");
        let port = listener.local_addr().expect("local addr").port();
        let ws_url = format!("ws://127.0.0.1:{port}/ws/serial-monitor");

        let received = tokio::spawn(async move {
            let mut outcome = MockOutcome {
                messages: Vec::new(),
                close_seen: false,
            };
            let Ok((stream, _)) = listener.accept().await else {
                return outcome;
            };
            let Ok(mut ws) = accept_async(stream).await else {
                return outcome;
            };

            if let Some(Ok(Message::Text(text))) = ws.next().await {
                if let Ok(msg) = serde_json::from_str::<SerialClientMessage>(&text) {
                    outcome.messages.push(msg);
                }
            }

            for event in events {
                let payload = serde_json::to_string(&event).expect("serialize server event");
                if ws.send(Message::Text(payload.into())).await.is_err() {
                    // The client may already be tearing the socket down; keep
                    // reading so a `Detach` still in flight is recorded.
                    break;
                }
            }

            // Read until the CLIENT closes. A `Detach` is evidence, not a stop
            // condition, and a read error must not swallow a later frame: a
            // reset that discards the `Detach` from this buffer is exactly the
            // FastLED/fbuild#2511 flake.
            while let Some(frame) = ws.next().await {
                match frame {
                    Ok(Message::Text(text)) => {
                        if let Ok(msg) = serde_json::from_str::<SerialClientMessage>(&text) {
                            outcome.messages.push(msg);
                        }
                    }
                    Ok(Message::Close(_)) => {
                        outcome.close_seen = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }

            outcome
        });

        Self { ws_url, received }
    }

    async fn finish(self) -> Vec<SerialClientMessage> {
        self.finish_outcome().await.messages
    }

    async fn finish_outcome(self) -> MockOutcome {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.received)
            .await
            .expect("mock monitor server did not finish in time")
            .expect("mock monitor server task panicked")
    }
}

fn attached_and_lines(lines: &[&str]) -> Vec<SerialServerMessage> {
    vec![
        SerialServerMessage::Attached {
            success: true,
            message: "attached".to_string(),
            writer_pre_acquired: false,
        },
        SerialServerMessage::Data {
            lines: lines.iter().map(|s| (*s).to_string()).collect(),
            current_index: 1,
        },
    ]
}

fn default_options() -> MonitorSessionOptions {
    MonitorSessionOptions {
        timeout: Some(5.0),
        halt_on_error: None,
        halt_on_success: None,
        expect: None,
        no_timestamp: true,
        lease_id: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn halt_on_error_detaches_and_returns_serial_error() {
    let server = MockMonitorServer::start(attached_and_lines(&[
        "boot ok",
        "Guru Meditation Error: PANIC",
    ]))
    .await;

    let mut options = default_options();
    options.halt_on_error = Some("PANIC".to_string());

    let result = run_monitor_session(&server.ws_url, "COM99".to_string(), 115200, options).await;
    let client_messages = server.finish().await;

    match result {
        Err(FbuildError::SerialError(msg)) => {
            assert!(
                msg.contains("PANIC"),
                "expected pattern name in error, got: {msg}"
            );
            assert!(
                msg.contains("Guru Meditation Error: PANIC"),
                "expected matched line in error, got: {msg}"
            );
        }
        other => panic!("expected Err(FbuildError::SerialError), got: {other:?}"),
    }

    assert!(
        client_messages
            .iter()
            .any(|msg| matches!(msg, SerialClientMessage::Attach { .. })),
        "expected client to send Attach, got: {client_messages:?}"
    );
    assert!(
        client_messages
            .iter()
            .any(|msg| matches!(msg, SerialClientMessage::Detach)),
        "expected client to send Detach on halt-on-error, got: {client_messages:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn halt_on_success_detaches_and_returns_ok() {
    let server = MockMonitorServer::start(attached_and_lines(&["booting...", "READY"])).await;

    let mut options = default_options();
    options.halt_on_success = Some("READY".to_string());

    let result = run_monitor_session(&server.ws_url, "COM99".to_string(), 115200, options).await;
    let client_messages = server.finish().await;

    assert!(
        result.is_ok(),
        "expected Ok(()) on halt-on-success, got: {result:?}"
    );
    assert!(
        client_messages
            .iter()
            .any(|msg| matches!(msg, SerialClientMessage::Detach)),
        "expected client to send Detach on halt-on-success, got: {client_messages:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn halt_on_error_takes_precedence_when_both_patterns_match_same_line() {
    let server =
        MockMonitorServer::start(attached_and_lines(&["READY: Guru Meditation Error: PANIC"]))
            .await;

    let mut options = default_options();
    options.halt_on_error = Some("PANIC".to_string());
    options.halt_on_success = Some("READY".to_string());

    let result = run_monitor_session(&server.ws_url, "COM99".to_string(), 115200, options).await;
    let client_messages = server.finish().await;

    assert!(
        matches!(result, Err(FbuildError::SerialError(_))),
        "expected halt-on-error to win over halt-on-success, got: {result:?}"
    );
    assert!(
        client_messages
            .iter()
            .any(|msg| matches!(msg, SerialClientMessage::Detach)),
        "expected client to send Detach, got: {client_messages:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_monitor_regexes_return_typed_error() {
    for (flag, configure) in [
        (
            "--halt-on-error",
            Box::new(|opts: &mut MonitorSessionOptions| {
                opts.halt_on_error = Some("[unclosed".to_string());
            }) as Box<dyn Fn(&mut MonitorSessionOptions)>,
        ),
        (
            "--halt-on-success",
            Box::new(|opts: &mut MonitorSessionOptions| {
                opts.halt_on_success = Some("[unclosed".to_string());
            }),
        ),
        (
            "--expect",
            Box::new(|opts: &mut MonitorSessionOptions| {
                opts.expect = Some("[unclosed".to_string());
            }),
        ),
    ] {
        let server = MockMonitorServer::start(attached_and_lines(&["hello"])).await;
        let mut options = default_options();
        options.timeout = Some(0.1);
        configure(&mut options);

        let result =
            run_monitor_session(&server.ws_url, "COM99".to_string(), 115200, options).await;
        let err = result.expect_err(&format!("expected error for invalid {flag} regex"));
        assert!(
            matches!(err, FbuildError::ConfigError(_)),
            "expected ConfigError for invalid {flag} regex, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(flag),
            "expected error for {flag} to mention flag name, got: {msg}"
        );
        server.received.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_timeout_values_return_typed_error_without_panicking() {
    for bad_timeout in [
        -1.0_f64,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MAX,
    ] {
        let server = MockMonitorServer::start(attached_and_lines(&["hello"])).await;
        let mut options = default_options();
        options.timeout = Some(bad_timeout);

        let result =
            run_monitor_session(&server.ws_url, "COM99".to_string(), 115200, options).await;
        let err = result.expect_err(&format!(
            "expected error for invalid --timeout {bad_timeout}"
        ));
        assert!(
            matches!(err, FbuildError::ConfigError(_)),
            "expected ConfigError for invalid --timeout {bad_timeout}, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("--timeout"),
            "expected error for timeout {bad_timeout} to mention --timeout, got: {msg}"
        );
        server.received.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_timeout_is_accepted_and_detaches_cleanly() {
    let server = MockMonitorServer::start(vec![SerialServerMessage::Attached {
        success: true,
        message: "attached".to_string(),
        writer_pre_acquired: false,
    }])
    .await;

    let mut options = default_options();
    options.timeout = Some(0.0);

    let result = run_monitor_session(&server.ws_url, "COM99".to_string(), 115200, options).await;
    let client_messages = server.finish().await;

    assert!(
        result.is_ok(),
        "expected Ok(()) for --timeout 0, got: {result:?}"
    );
    assert!(
        client_messages
            .iter()
            .any(|msg| matches!(msg, SerialClientMessage::Detach)),
        "expected client to send Detach on timeout, got: {client_messages:?}"
    );
}

/// FastLED/fbuild#2511: the daemon answers `Attach` with `Attached` and then
/// streams, so a detach normally happens with frames still unread. Closing the
/// socket on top of unread data is a RESET, and a reset discards the `Detach`
/// frame from the peer's receive buffer. `--timeout 0` detaches immediately, so
/// it is the widest window - assert both that the frame arrives AND that the
/// socket is closed with a close handshake instead of being dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_timeout_with_buffered_events_detaches_and_closes_cleanly() {
    const BUFFERED_EVENT_COUNT: usize = 128;
    let mut events = attached_and_lines(&[]);
    for _ in 0..BUFFERED_EVENT_COUNT {
        events.push(SerialServerMessage::Data {
            lines: vec!["tick".to_string()],
            current_index: 1,
        });
    }
    let server = MockMonitorServer::start(events).await;

    let mut options = default_options();
    options.timeout = Some(0.0);

    let result = run_monitor_session(&server.ws_url, "COM99".to_string(), 115200, options).await;
    let outcome = server.finish_outcome().await;

    assert!(
        result.is_ok(),
        "expected Ok(()) for --timeout 0, got: {result:?}"
    );
    assert!(
        outcome
            .messages
            .iter()
            .any(|msg| matches!(msg, SerialClientMessage::Detach)),
        "expected client to send Detach on timeout, got: {:?}",
        outcome.messages
    );
    assert!(
        outcome.close_seen,
        "expected the monitor to close the socket after Detach (a dropped socket \
         with unread frames resets the connection and can lose the Detach), got: {:?}",
        outcome.messages
    );
}

#[tokio::test]
async fn run_monitor_validates_options_before_daemon_or_port_access() {
    let bad_regex = run_monitor(
        ".".to_string(),
        None,
        None,
        None,
        None,
        Some("[unclosed".to_string()),
        None,
        None,
        true,
        None,
    )
    .await;
    assert!(
        matches!(bad_regex, Err(FbuildError::ConfigError(ref msg)) if msg.contains("--halt-on-error")),
        "expected ConfigError for invalid --halt-on-error, got: {bad_regex:?}"
    );

    let bad_timeout = run_monitor(
        ".".to_string(),
        None,
        None,
        None,
        Some(-5.0),
        None,
        None,
        None,
        true,
        None,
    )
    .await;
    assert!(
        matches!(bad_timeout, Err(FbuildError::ConfigError(ref msg)) if msg.contains("--timeout")),
        "expected ConfigError for negative --timeout, got: {bad_timeout:?}"
    );
}
