//! Bounded UTF-8-preserving raw byte line buffer for `SharedSerialManager`.
//!
//! Serial UART / USB-CDC `read()` calls return arbitrary byte chunks that may
//! split multi-byte UTF-8 characters across reads, and misbehaving firmware or
//! baud-rate mismatches can stream megabytes without a newline. Buffering raw
//! bytes per line until `\n` (or a bounded cap flush that never splits an
//! incomplete trailing UTF-8 code point) solves both issues without unbounded
//! heap growth (FastLED/fbuild#2316).

/// Default maximum buffered partial-line length per serial port (64 KiB).
///
/// Well above normal serial telemetry and JSON-RPC frames while strictly
/// bounding per-port memory inside the long-lived daemon.
pub(crate) const MAX_LINE_BUFFER_BYTES: usize = 64 * 1024;

/// Minimum cap required to guarantee forward progress around any valid 4-byte
/// UTF-8 code point.
const MIN_LINE_BUFFER_BYTES: usize = 4;

/// Accumulates raw bytes from serial `read()` calls and emits decoded UTF-8
/// lines while preserving multi-byte sequences across chunk and cap boundaries.
#[derive(Debug)]
pub(crate) struct SerialLineBuffer {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl SerialLineBuffer {
    pub(crate) fn new() -> Self {
        Self::with_max_bytes(MAX_LINE_BUFFER_BYTES)
    }

    pub(crate) fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes: max_bytes.max(MIN_LINE_BUFFER_BYTES),
        }
    }

    /// Feed a raw byte chunk from `serial.read()` and return all completed (or
    /// cap-flushed) lines ready to broadcast and archive.
    pub(crate) fn push(&mut self, mut remaining: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        while !remaining.is_empty() {
            if let Some(nl_pos) = remaining.iter().position(|&b| b == b'\n') {
                let space = self.max_bytes.saturating_sub(self.buf.len());
                if nl_pos <= space {
                    self.buf.extend_from_slice(&remaining[..nl_pos]);
                    remaining = &remaining[nl_pos + 1..];
                    self.emit_complete_line(&mut lines);
                } else {
                    self.buf.extend_from_slice(&remaining[..space]);
                    remaining = &remaining[space..];
                    self.flush_at_cap(&mut lines);
                }
            } else {
                let space = self.max_bytes.saturating_sub(self.buf.len());
                if remaining.len() < space {
                    self.buf.extend_from_slice(remaining);
                    break;
                }
                self.buf.extend_from_slice(&remaining[..space]);
                remaining = &remaining[space..];
                self.flush_at_cap(&mut lines);
            }
        }
        lines
    }

    #[cfg(test)]
    pub(crate) fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    fn emit_complete_line(&mut self, out: &mut Vec<String>) {
        let decoded = String::from_utf8_lossy(&self.buf);
        let trimmed = decoded.trim_end();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
        self.buf.clear();
    }

    fn flush_at_cap(&mut self, out: &mut Vec<String>) {
        let tail_len = incomplete_utf8_tail_len(&self.buf);
        let split_at = self.buf.len().saturating_sub(tail_len);
        if split_at == 0 {
            return;
        }
        let decoded = String::from_utf8_lossy(&self.buf[..split_at]);
        let trimmed = decoded.trim_end_matches('\r');
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
        self.buf.drain(..split_at);
    }
}

/// Returns the number of trailing bytes (`0..=3`) in `bytes` that form a valid
/// prefix of an incomplete multi-byte UTF-8 code point.
///
/// Invalid sequences (overlong encodings, UTF-16 surrogates, lone continuation
/// bytes, `0xF5..=0xFF`) return `0` so they are flushed immediately as
/// `\u{FFFD}` rather than stalling the buffer.
fn incomplete_utf8_tail_len(bytes: &[u8]) -> usize {
    let tail_start = bytes.len().saturating_sub(3);
    let mut slice = &bytes[tail_start..];
    while !slice.is_empty() {
        match std::str::from_utf8(slice) {
            Ok(_) => return 0,
            Err(err) => match err.error_len() {
                None => return slice.len() - err.valid_up_to(),
                Some(invalid_len) => {
                    slice = &slice[err.valid_up_to() + invalid_len..];
                }
            },
        }
    }
    0
}
