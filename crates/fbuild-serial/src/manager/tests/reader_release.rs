//! A background reader that loses its device must give up the OS handle at
//! once. Split from `manager/tests.rs` to keep it under the 1000-LOC gate.

use super::super::*;
use super::FakeSerialPort;

/// Linux frees a `ttyACM` number only when the last descriptor on it closes. A
/// native-USB chip that re-enumerates while the daemon still holds the dead one
/// comes back under a new number, and a client using the old path then fails.
#[tokio::test]
async fn reader_releases_the_port_on_a_read_error_without_waiting_for_close() {
    let manager = SharedSerialManager::new();
    let port = "COM_HANGUP";
    let (tx, mut events) = broadcast::channel(BROADCAST_CHANNEL_SIZE);
    manager.broadcasters.insert(port.to_string(), tx);
    let mut session = SerialSession::new(port.to_string(), 115200);
    session.is_open = true;
    manager.sessions.insert(port.to_string(), session);

    let released = Arc::new(AtomicBool::new(false));
    let (mut fake, _writes) = FakeSerialPort::new(port);
    fake.hangup_released = Some(Arc::clone(&released));
    manager
        .rebind_port_session_to_handle(
            port,
            port,
            Arc::new(Mutex::new(Some(Box::new(fake)))),
            "test",
            None,
        )
        .await
        .unwrap();

    let reader = manager
        .sessions
        .get_mut(port)
        .and_then(|mut session| session.reader_handle.take())
        .expect("reader running");
    reader.await.expect("reader task");

    // The client is told, and has not closed or reopened anything yet.
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, SerialStreamEvent::PortDisconnected { .. }))
    );
    assert!(manager.sessions.contains_key(port));
    assert!(
        released.load(Ordering::SeqCst),
        "the dead OS handle is still held"
    );
}
