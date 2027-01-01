//! A background reader that loses its device must give up the OS handle at
//! once. Split from `manager/tests.rs` to keep it under the 1000-LOC gate.

use super::super::*;
use serialport::{ClearBuffer, DataBits, FlowControl, Parity, StopBits};
use std::io::{Read, Write};

/// A port whose device is gone: every read fails. `released` is set when the
/// port (the OS descriptor, for a real one) is dropped.
struct HungUpSerialPort {
    released: Arc<AtomicBool>,
}

impl Drop for HungUpSerialPort {
    fn drop(&mut self) {
        self.released.store(true, Ordering::SeqCst);
    }
}

impl Read for HungUpSerialPort {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
}

impl Write for HungUpSerialPort {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl serialport::SerialPort for HungUpSerialPort {
    fn name(&self) -> Option<String> {
        None
    }
    fn baud_rate(&self) -> serialport::Result<u32> {
        Ok(115200)
    }
    fn data_bits(&self) -> serialport::Result<DataBits> {
        Ok(DataBits::Eight)
    }
    fn flow_control(&self) -> serialport::Result<FlowControl> {
        Ok(FlowControl::None)
    }
    fn parity(&self) -> serialport::Result<Parity> {
        Ok(Parity::None)
    }
    fn stop_bits(&self) -> serialport::Result<StopBits> {
        Ok(StopBits::One)
    }
    fn timeout(&self) -> Duration {
        Duration::from_millis(100)
    }
    fn set_baud_rate(&mut self, _baud_rate: u32) -> serialport::Result<()> {
        Ok(())
    }
    fn set_data_bits(&mut self, _data_bits: DataBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_flow_control(&mut self, _flow_control: FlowControl) -> serialport::Result<()> {
        Ok(())
    }
    fn set_parity(&mut self, _parity: Parity) -> serialport::Result<()> {
        Ok(())
    }
    fn set_stop_bits(&mut self, _stop_bits: StopBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_timeout(&mut self, _timeout: Duration) -> serialport::Result<()> {
        Ok(())
    }
    fn write_request_to_send(&mut self, _level: bool) -> serialport::Result<()> {
        Ok(())
    }
    fn write_data_terminal_ready(&mut self, _level: bool) -> serialport::Result<()> {
        Ok(())
    }
    fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn bytes_to_read(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn bytes_to_write(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn clear(&self, _buffer_to_clear: ClearBuffer) -> serialport::Result<()> {
        Ok(())
    }
    fn try_clone(&self) -> serialport::Result<Box<dyn serialport::SerialPort>> {
        Err(serialport::Error::new(
            serialport::ErrorKind::NoDevice,
            "hung up",
        ))
    }
    fn set_break(&self) -> serialport::Result<()> {
        Ok(())
    }
    fn clear_break(&self) -> serialport::Result<()> {
        Ok(())
    }
}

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
    let fake = HungUpSerialPort {
        released: Arc::clone(&released),
    };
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
