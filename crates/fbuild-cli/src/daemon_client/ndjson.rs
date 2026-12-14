//! Bounded NDJSON line decoding for the daemon's streaming responses.
//!
//! The daemon answers a streaming build with newline-delimited JSON over HTTP.
//! Raw socket reads split wherever TCP likes, so a read boundary can land in
//! the middle of a UTF-8 character: decoding each chunk on its own turned `✓`
//! into two replacement characters, and an unterminated stream grew the buffer
//! without bound (FastLED/fbuild#2371). This module buffers raw BYTES, decodes
//! each COMPLETE line losslessly, and refuses a line that grows past
//! [`MAX_LINE_BYTES`] without a newline.

use fbuild_core::FbuildError;

/// Largest single NDJSON line the CLI will buffer, in bytes.
///
/// A daemon status or log line is normally far under a KiB; this cap exists
/// only so a malformed or truncated stream fails with a clear error instead of
/// growing the CLI's memory until the process is killed.
pub(crate) const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Accumulates raw stream bytes and hands out complete, losslessly decoded lines.
#[derive(Debug, Default)]
pub(crate) struct LineBuffer {
    pending: Vec<u8>,
}

impl LineBuffer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Append one raw chunk, failing once an unterminated line exceeds the cap.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> fbuild_core::Result<()> {
        self.pending.extend_from_slice(chunk);
        if self.pending.len() > MAX_LINE_BYTES && !self.pending.contains(&b'\n') {
            return Err(FbuildError::DaemonError(format!(
                "daemon stream sent {} bytes with no newline (the {MAX_LINE_BYTES}-byte line \
                 limit); refusing to buffer it",
                self.pending.len()
            )));
        }
        Ok(())
    }

    /// Remove and return the next complete line, or `None` when the buffer holds
    /// only an incomplete one. The trailing newline (and a CR before it) is
    /// dropped; the line is decoded as UTF-8 so a character split across chunks
    /// stays intact.
    pub(crate) fn next_line(&mut self) -> Option<String> {
        let newline = self.pending.iter().position(|byte| *byte == b'\n')?;
        let tail = self.pending.split_off(newline + 1);
        let mut line = std::mem::replace(&mut self.pending, tail);
        line.truncate(newline);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(String::from_utf8_lossy(&line).into_owned())
    }
}

#[cfg(test)]
#[path = "ndjson_tests.rs"]
mod tests;
