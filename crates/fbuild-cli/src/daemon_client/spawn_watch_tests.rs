//! Unit tests for the spawned-child watchdog. Held in their own file so the
//! module they cover stays readable.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::time::Duration;

use super::{SpawnWait, wait_for_spawned_daemon};
use crate::daemon_client::DaemonClient;

/// A port nothing listens on: a bind that is closed again gives the number
/// back while every later connect is refused at once.
fn closed_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

/// The case FastLED/fbuild#2640 reported: a spawned daemon that gives up at
/// once must not consume the readiness budget of its attempt.
#[tokio::test]
async fn a_child_that_exited_ends_the_wait_long_before_the_budget() {
    let client = DaemonClient::with_port(closed_port());
    let started = tokio::time::Instant::now();
    // PID 0 never existed and is what `pid_is_alive` fails closed on.
    let outcome = wait_for_spawned_daemon(&client, 0, Duration::from_secs(10))
        .await
        .expect("watching a dead child is not an error");
    assert_eq!(outcome, SpawnWait::Exited);
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_secs(2),
        "a child that is already gone must not burn the budget, waited {waited:?}"
    );
}

/// A child that is still alive keeps the whole budget: a slow start is not
/// this watchdog's business (`wait_until_healthy` stretches it while the
/// daemon reports `starting`).
#[tokio::test]
async fn a_live_child_waits_out_the_budget() {
    let client = DaemonClient::with_port(closed_port());
    let budget = Duration::from_millis(300);
    let started = tokio::time::Instant::now();
    let outcome = wait_for_spawned_daemon(&client, std::process::id(), budget)
        .await
        .expect("watching a live child is not an error");
    assert_eq!(outcome, SpawnWait::TimedOut);
    let waited = started.elapsed();
    assert!(
        waited >= budget && waited < Duration::from_secs(5),
        "a live child must hold the wait for the budget, waited {waited:?}"
    );
}

/// A daemon another invocation spawned may own the endpoint after our child
/// exited (a spawn race, FastLED/fbuild#1010): a vanished child is only a
/// failure when nothing answers.
#[tokio::test]
async fn a_gone_child_still_adopts_an_endpoint_that_answers() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    let server = std::thread::spawn(move || {
        // The cancelled health poll of the exited child may still have opened
        // a connection, so answer whatever arrives until the `/health` probe
        // that decides the outcome shows up.
        let mut answered = 0_usize;
        while answered == 0 {
            let (mut stream, _) = listener.accept().expect("accept a probe");
            let mut request = [0_u8; 2048];
            let count = stream.read(&mut request).expect("read the request");
            let text = String::from_utf8_lossy(&request[..count]);
            if !text.contains("/health") {
                continue;
            }
            answered += 1;
            let body = r#"{"status":"healthy","uptime_seconds":1.0,"version":"2.5.60","pid":42}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(reply.as_bytes()).expect("write the reply");
        }
    });

    let client = DaemonClient::with_port(port);
    let outcome = wait_for_spawned_daemon(&client, 0, Duration::from_secs(5))
        .await
        .expect("adopting a live endpoint is not an error");
    assert_eq!(outcome, SpawnWait::Healthy);
    server.join().expect("fake daemon thread");
}
