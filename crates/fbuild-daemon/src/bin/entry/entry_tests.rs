//! Daemon entry tests: single-flight listener detection and PID liveness.
//!
//! The "nothing is listening" half of the single-flight test must tolerate a
//! parallel daemon test grabbing the released ephemeral port in the
//! bind→drop→probe gap (FastLED/fbuild#2286), so it retries a handful of
//! freshly released ports instead of asserting on the first one.
use super::*;

#[tokio::test]
async fn another_daemon_is_listening_detects_a_live_listener() {
    // FastLED/fbuild#1010: a live listener on the endpoint → yield (true);
    // a free port → retry (false).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bound = listener.local_addr().unwrap();
    assert!(
        another_daemon_is_listening(&bound).await,
        "should detect the live listener we just bound"
    );

    // A port with nothing listening → false. Releasing a listener returns its
    // number to the ephemeral pool, and any concurrently running daemon test
    // can bind it before our probe runs; that read as "owned" and ejected
    // merge_group run 47702451935 (#2286). Retry over fresh ports so only a
    // probe that reports EVERY released port as live can fail.
    let mut found_silent = false;
    for _ in 0..8 {
        let free = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
            // `l` dropped here → port no longer listening.
        };
        if !another_daemon_is_listening(&free).await {
            found_silent = true;
            break;
        }
    }
    assert!(
        found_silent,
        "eight freshly released ports all read as owned: a free port must not be reported as owned"
    );
}

#[test]
fn is_pid_alive_returns_true_for_self() {
    // Our own PID must always be reported alive — this confirms the
    // OpenProcess/kill probe is wired up correctly on each platform.
    assert!(
        is_pid_alive(std::process::id()),
        "is_pid_alive(self) must return true"
    );
}

#[test]
fn is_pid_alive_returns_false_for_obviously_dead_pid() {
    // PID 0 is reserved (Windows: System Idle Process; Unix: kernel
    // task scheduler) and the OpenProcess / kill(0,0) probes both
    // refuse to operate on it. Use a very large PID instead, well
    // outside any plausible PID range.
    let likely_dead: u32 = 4_000_000_000;
    assert!(
        !is_pid_alive(likely_dead),
        "is_pid_alive({}) must return false",
        likely_dead
    );
}
