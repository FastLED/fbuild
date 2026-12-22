//! Shared WebSocket message types and type aliases used by the
//! synchronous and asynchronous SerialMonitor implementations.

use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite;

pub(crate) type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
pub(crate) type WsSink = futures::stream::SplitSink<WsStream, tungstenite::Message>;
pub(crate) type WsSource = futures::stream::SplitStream<WsStream>;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ClientMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
}

impl ClientMetadata {
    pub(crate) fn current() -> Self {
        Self {
            pid: Some(std::process::id()),
            exe: fbuild_core::platform::executable::current_image()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
            cwd: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
            argv: Some(std::env::args().collect()),
        }
    }
}

/// Messages we receive from the daemon (subset we care about).
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ServerMessage {
    Attached {
        success: bool,
        message: String,
        #[allow(dead_code)]
        writer_pre_acquired: bool,
    },
    Data {
        lines: Vec<String>,
        #[allow(dead_code)]
        current_index: u64,
    },
    WriteAck {
        #[allow(dead_code)]
        success: bool,
        bytes_written: usize,
        #[allow(dead_code)]
        message: Option<String>,
    },
    /// Reply to `ClientMessage::GetInWaiting` — the number of buffered
    /// lines this client's broadcast receiver has not yet observed.
    /// See FastLED/fbuild#605.
    InWaiting {
        count: usize,
    },
    Preempted {
        #[allow(dead_code)]
        reason: String,
        #[allow(dead_code)]
        preempted_by: String,
    },
    Reconnected {
        #[allow(dead_code)]
        message: String,
    },
    PortDisconnected {
        #[allow(dead_code)]
        port: String,
        #[allow(dead_code)]
        reason: String,
        #[allow(dead_code)]
        message: String,
    },
    PortRenumbered {
        #[allow(dead_code)]
        port: String,
        #[allow(dead_code)]
        new_port: String,
        #[allow(dead_code)]
        reason: String,
        #[allow(dead_code)]
        serial: Option<String>,
    },
    PortReattached {
        #[allow(dead_code)]
        port: String,
        #[allow(dead_code)]
        previous_port: String,
    },
    PortRebindFailed {
        #[allow(dead_code)]
        port: String,
        #[allow(dead_code)]
        new_port: String,
        #[allow(dead_code)]
        reason: String,
        #[allow(dead_code)]
        message: String,
    },
    Error {
        message: String,
    },
    #[serde(other)]
    Other,
}

/// Client message to send to the daemon.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClientMessage {
    Attach {
        client_id: String,
        port: String,
        baud_rate: u32,
        open_if_needed: bool,
        pre_acquire_writer: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        client_metadata: Option<ClientMetadata>,
        /// Workflow lease the session operates under, if any. The daemon
        /// refuses the attach when another client holds the exclusive lease
        /// on this port, so a Python workflow that took a lease must present
        /// it here or its own session is rejected (FastLED/fbuild#1864).
        #[serde(skip_serializing_if = "Option::is_none")]
        lease_id: Option<String>,
    },
    Detach,
    /// Drop buffered serial-line data on the daemon side. Matches
    /// pyserial's `Serial.reset_input_buffer()`. See FastLED/fbuild#605.
    ClearBuffer,
    /// Ask the daemon for the count of buffered lines this client has
    /// not yet observed. Maps to pyserial's `Serial.in_waiting`. The
    /// daemon replies with `ServerMessage::InWaiting`. See FastLED/fbuild#605.
    GetInWaiting,
}

impl ClientMessage {
    /// Encode a `write` message directly into a single pre-sized JSON buffer.
    ///
    /// Standard RFC 4648 base64 (`[A-Za-z0-9+/=]`) contains no JSON-escapable
    /// bytes, so writing the prefix, base64 payload, and suffix directly into
    /// one `String` produces byte-identical JSON to `serde_json::to_string`
    /// while avoiding a second heap allocation and byte-by-byte escape scan
    /// over large payloads (FastLED/fbuild#2559).
    pub(crate) fn encode_write(data: &[u8]) -> String {
        const PREFIX: &str = r#"{"type":"write","data":""#;
        const SUFFIX: &str = r#""}"#;
        let encoded_len = base64::encoded_len(data.len(), true)
            .expect("fbuild-python: write payload size overflows base64 length");
        let mut out = String::with_capacity(PREFIX.len() + encoded_len + SUFFIX.len());
        out.push_str(PREFIX);
        base64::Engine::encode_string(&base64::engine::general_purpose::STANDARD, data, &mut out);
        out.push_str(SUFFIX);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_write_matches_serde_json_wire_format() {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum WireRef {
            Write { data: String },
        }

        let all_bytes: Vec<u8> = (0u8..=255).collect();
        let samples: &[&[u8]] = &[b"", b"a", b"ab", b"abc", b"REMOTE:{\"id\":1}\n", &all_bytes];
        for sample in samples {
            let actual = ClientMessage::encode_write(sample);
            let encoded =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, sample);
            let expected = serde_json::to_string(&WireRef::Write { data: encoded }).unwrap();
            assert_eq!(actual, expected, "mismatch for len={}", sample.len());
        }
    }
}
