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

struct MockMonitorServer {
    ws_url: String,
    received: JoinHandle<Vec<SerialClientMessage>>,
}

impl MockMonitorServer {
    async fn start(events: Vec<SerialServerMessage>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral monitor port");
        let port = listener.local_addr().expect("local addr").port();
        let ws_url = format!("ws://127.0.0.1:{port}/ws/serial-monitor");

        let received = tokio::spawn(async move {
            let mut client_messages = Vec::new();
            let Ok((stream, _)) = listener.accept().await else {
                return client_messages;
            };
            let Ok(mut ws) = accept_async(stream).await else {
                return client_messages;
            };

            if let Some(Ok(Message::Text(text))) = ws.next().await {
                if let Ok(msg) = serde_json::from_str::<SerialClientMessage>(&text) {
                    client_messages.push(msg);
                }
            }

            for event in events {
                let payload = serde_json::to_string(&event).expect("serialize server event");
                if ws.send(Message::Text(payload.into())).await.is_err() {
                    break;
                }
            }

            while let Some(Ok(frame)) = ws.next().await {
                match frame {
                    Message::Text(text) => {
                        if let Ok(msg) = serde_json::from_str::<SerialClientMessage>(&text) {
                            let is_detach = matches!(msg, SerialClientMessage::Detach);
                            client_messages.push(msg);
                            if is_detach {
                                break;
                            }
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }

            client_messages
        });

        Self { ws_url, received }
    }

    async fn finish(self) -> Vec<SerialClientMessage> {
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
