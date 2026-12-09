//! UTF-8 multi-byte chunk assembly and bounded partial-line tests for
//! `SharedSerialManager` (FastLED/fbuild#2316). Split from `manager/tests.rs`
//! to keep it under the 1000-LOC gate.

use super::super::*;
use serialport::{ClearBuffer, DataBits, FlowControl, Parity, StopBits};
use std::io::{Read, Write};

/// Scripted `SerialPort` double that yields predefined raw byte chunks from
/// `read()` and sets `stop_flag` after serving the final chunk so
/// `SharedSerialManager::spawn_reader` terminates deterministically once all
/// scripted reads have been processed.
#[derive(Clone)]
struct ChunkedReadSerialPort {
    name: String,
    chunks: Arc<std::sync::Mutex<VecDeque<Vec<u8>>>>,
    stop_flag: Arc<AtomicBool>,
}

impl ChunkedReadSerialPort {
    fn new(name: &str, chunks: Vec<Vec<u8>>, stop_flag: Arc<AtomicBool>) -> Self {
        Self {
            name: name.to_string(),
            chunks: Arc::new(std::sync::Mutex::new(VecDeque::from(chunks))),
            stop_flag,
        }
    }
}

impl Read for ChunkedReadSerialPort {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut queue = self.chunks.lock().expect("chunks lock");
        let Some(mut chunk) = queue.pop_front() else {
            self.stop_flag.store(true, Ordering::Relaxed);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "no more chunks",
            ));
        };
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        if chunk.len() > n {
            queue.push_front(chunk.split_off(n));
        }
        if queue.is_empty() {
            self.stop_flag.store(true, Ordering::Relaxed);
        }
        Ok(n)
    }
}

impl Write for ChunkedReadSerialPort {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl serialport::SerialPort for ChunkedReadSerialPort {
    fn name(&self) -> Option<String> {
        Some(self.name.clone())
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
        Duration::from_millis(10)
    }
    fn set_baud_rate(&mut self, _: u32) -> serialport::Result<()> {
        Ok(())
    }
    fn set_data_bits(&mut self, _: DataBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_flow_control(&mut self, _: FlowControl) -> serialport::Result<()> {
        Ok(())
    }
    fn set_parity(&mut self, _: Parity) -> serialport::Result<()> {
        Ok(())
    }
    fn set_stop_bits(&mut self, _: StopBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_timeout(&mut self, _: Duration) -> serialport::Result<()> {
        Ok(())
    }
    fn write_request_to_send(&mut self, _: bool) -> serialport::Result<()> {
        Ok(())
    }
    fn write_data_terminal_ready(&mut self, _: bool) -> serialport::Result<()> {
        Ok(())
    }
    fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
        Ok(true)
    }
    fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
        Ok(true)
    }
    fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
        Ok(true)
    }
    fn bytes_to_read(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn bytes_to_write(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn clear(&self, _: ClearBuffer) -> serialport::Result<()> {
        Ok(())
    }
    fn try_clone(&self) -> serialport::Result<Box<dyn serialport::SerialPort>> {
        Ok(Box::new(self.clone()))
    }
    fn set_break(&self) -> serialport::Result<()> {
        Ok(())
    }
    fn clear_break(&self) -> serialport::Result<()> {
        Ok(())
    }
}

async fn run_spawn_reader_with_chunks(chunks: Vec<Vec<u8>>) -> (Vec<String>, Vec<String>) {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let port = ChunkedReadSerialPort::new("COM_TEST_UTF8", chunks, Arc::clone(&stop_flag));
    let serial_handle: Arc<Mutex<Box<dyn serialport::SerialPort>>> =
        Arc::new(Mutex::new(Box::new(port)));
    let (tx, mut rx) = broadcast::channel(BROADCAST_CHANNEL_SIZE);
    let port_buf = Arc::new(PortOutputBuffer {
        buffer: std::sync::Mutex::new(VecDeque::with_capacity(OUTPUT_BUFFER_CAP)),
        total_bytes_read: std::sync::atomic::AtomicU64::new(0),
        last_read_at_ms: std::sync::atomic::AtomicU64::new(0),
    });

    let handle = SharedSerialManager::spawn_reader(
        "COM_TEST_UTF8".to_string(),
        serial_handle,
        stop_flag,
        tx,
        Arc::clone(&port_buf),
    );
    handle.await.expect("spawn_reader task panicked");

    let mut broadcast_lines = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let SerialStreamEvent::Data(line) = event {
            broadcast_lines.push(line);
        }
    }
    let buffered_lines: Vec<String> = port_buf
        .buffer
        .lock()
        .expect("port_buf lock")
        .iter()
        .cloned()
        .collect();
    (broadcast_lines, buffered_lines)
}

/// FastLED/fbuild#2316: a 3-byte UTF-8 character (`✓` = `[0xE2, 0x9C, 0x93]`)
/// split across two serial `read()` chunks must decode losslessly to `"pass ✓"`
/// instead of being corrupted into `"pass \u{FFFD}\u{FFFD}"`.
#[tokio::test]
async fn spawn_reader_preserves_multibyte_utf8_split_across_read_chunks() {
    let chunks = vec![b"pass \xE2\x9C".to_vec(), b"\x93\n".to_vec()];
    let (broadcast_lines, buffered_lines) = run_spawn_reader_with_chunks(chunks).await;

    assert_eq!(broadcast_lines, vec!["pass ✓".to_string()]);
    assert_eq!(buffered_lines, vec!["pass ✓".to_string()]);
}

/// FastLED/fbuild#2316: streaming 256 KiB of bytes with no `\n` must flush
/// bounded chunks instead of buffering 256 KiB unboundedly in memory.
#[tokio::test]
async fn spawn_reader_flushes_bounded_chunks_for_unbounded_line_without_newline() {
    const TOTAL_BYTES: usize = 256 * 1024;
    const MAX_EXPECTED_CHUNK: usize = 64 * 1024;
    let chunks: Vec<Vec<u8>> = (0..(TOTAL_BYTES / 4096))
        .map(|_| vec![b'x'; 4096])
        .collect();

    let (broadcast_lines, buffered_lines) = run_spawn_reader_with_chunks(chunks).await;

    assert!(
        broadcast_lines.len() >= 4,
        "expected 256 KiB without newline to flush at least 4 bounded chunks, got {}",
        broadcast_lines.len()
    );
    assert_eq!(broadcast_lines, buffered_lines);
    for chunk in &broadcast_lines {
        assert!(
            chunk.len() <= MAX_EXPECTED_CHUNK,
            "flushed chunk exceeded 64 KiB cap: {} bytes",
            chunk.len()
        );
    }
    let reassembled: String = broadcast_lines.concat();
    assert_eq!(reassembled.len(), TOTAL_BYTES);
    assert!(reassembled.bytes().all(|b| b == b'x'));
}

/// FastLED/fbuild#2316: invalid UTF-8 bytes must degrade gracefully with
/// `\u{FFFD}` without wedging the stream or corrupting subsequent valid
/// multi-byte UTF-8 lines.
#[tokio::test]
async fn spawn_reader_degrades_invalid_utf8_without_wedging_stream() {
    let chunks = vec![
        b"bad \xFF\xFE ok\n".to_vec(),
        b"after \xE2\x9C".to_vec(),
        b"\x93\n".to_vec(),
    ];
    let (broadcast_lines, buffered_lines) = run_spawn_reader_with_chunks(chunks).await;

    let expected = vec!["bad \u{FFFD}\u{FFFD} ok".to_string(), "after ✓".to_string()];
    assert_eq!(broadcast_lines, expected);
    assert_eq!(buffered_lines, expected);
}

#[test]
fn line_buffer_preserves_2_3_and_4_byte_utf8_fed_one_byte_at_a_time() {
    let mut decoder = SerialLineBuffer::new();
    let payload = "café ✓ 🚀\r\n";
    let mut emitted = Vec::new();
    for &byte in payload.as_bytes() {
        emitted.extend(decoder.push(&[byte]));
    }
    assert_eq!(emitted, vec!["café ✓ 🚀".to_string()]);
    assert_eq!(decoder.buffered_len(), 0);
}

#[test]
fn line_buffer_cap_flush_never_splits_trailing_multibyte_utf8() {
    // Cap = 6 bytes:
    // - 2-byte `é` (0xC3 0xA9) starting at byte 5 -> flush 5 'a's, retain [0xC3]
    // - 3-byte `✓` (0xE2 0x9C 0x93) starting at byte 4 -> flush 4 'a's, retain [0xE2, 0x9C]
    // - 4-byte `🚀` (0xF0 0x9F 0x9A 0x80) starting at byte 3 -> flush 3 'a's, retain [0xF0, 0x9F, 0x9A]
    for (prefix, ch) in [("aaaaa", "é"), ("aaaa", "✓"), ("aaa", "🚀")] {
        let mut decoder = SerialLineBuffer::with_max_bytes(6);
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.extend_from_slice(ch.as_bytes());
        bytes.push(b'\n');

        let mut emitted = Vec::new();
        for &byte in &bytes {
            emitted.extend(decoder.push(&[byte]));
            assert!(
                decoder.buffered_len() <= 6,
                "buffered_len exceeded cap for {ch}"
            );
        }
        assert_eq!(emitted, vec![prefix.to_string(), ch.to_string()]);
        assert_eq!(decoder.buffered_len(), 0);
    }
}

#[test]
fn line_buffer_single_256k_push_without_newline_flushes_bounded_chunks() {
    let mut decoder = SerialLineBuffer::new();
    let payload = vec![b'x'; 256 * 1024];
    let emitted = decoder.push(&payload);

    assert_eq!(emitted.len(), 4);
    for chunk in &emitted {
        assert_eq!(chunk.len(), line_buffer::MAX_LINE_BUFFER_BYTES);
    }
    assert_eq!(decoder.buffered_len(), 0);
}

#[test]
fn line_buffer_flushes_invalid_utf8_at_cap_without_stalling() {
    // Overlong [0xF0, 0x80], UTF-16 surrogate [0xED, 0xA0], bare 0xFF, and
    // interrupted [0xE2, 0x9C] followed by a valid new lead [0xE2, 0x9C, 0x93].
    let mut decoder = SerialLineBuffer::with_max_bytes(6);
    let mut emitted = Vec::new();
    emitted.extend(decoder.push(b"abcd\xF0\x80"));
    assert_eq!(decoder.buffered_len(), 0);
    emitted.extend(decoder.push(b"abcd\xED\xA0"));
    assert_eq!(decoder.buffered_len(), 0);
    emitted.extend(decoder.push(b"abc\xE2\x9C\xE2"));
    assert_eq!(
        decoder.buffered_len(),
        1,
        "trailing valid lead byte 0xE2 must be retained across cap flush"
    );
    emitted.extend(decoder.push(b"\x9C\x93\n"));
    assert_eq!(decoder.buffered_len(), 0);

    assert_eq!(
        emitted,
        vec![
            "abcd\u{FFFD}\u{FFFD}".to_string(),
            "abcd\u{FFFD}\u{FFFD}".to_string(),
            "abc\u{FFFD}".to_string(),
            "✓".to_string(),
        ]
    );
}

#[test]
fn line_buffer_handles_crlf_empty_lines_and_multiple_lines_per_chunk() {
    let mut decoder = SerialLineBuffer::new();
    let emitted = decoder.push(b"\n\r\n   \nfirst\r\nsecond  \nthird");
    assert_eq!(emitted, vec!["first".to_string(), "second".to_string()]);
    assert_eq!(decoder.buffered_len(), 5);

    let rest = decoder.push(b" line\n");
    assert_eq!(rest, vec!["third line".to_string()]);
    assert_eq!(decoder.buffered_len(), 0);
}
