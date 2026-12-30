//! One bounded plot schema per open port. Unlike the raw output ring, this
//! stays valid when a sketch sends a header once and runs for hours.
use super::{OUTPUT_BUFFER_CAP, PortOutputBuffer, SharedSerialManager};
use std::collections::VecDeque;

impl PortOutputBuffer {
    pub(super) fn new() -> Self {
        Self {
            buffer: std::sync::Mutex::new(VecDeque::with_capacity(OUTPUT_BUFFER_CAP)),
            plot_header: std::sync::Mutex::new(None),
            total_bytes_read: Default::default(),
            last_read_at_ms: Default::default(),
        }
    }

    pub(super) fn remember_plot_header(&self, line: &str) {
        // Never parse ordinary log lines or every sample in a high-rate stream.
        if !line.trim_start().starts_with('{')
            || !line.contains("\"header\"")
            || line.encode_utf16().take(8193).count() > 8192
        {
            return;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        if !valid_header(&record) {
            return;
        }
        if let Ok(mut header) = self.plot_header.lock() {
            *header = Some(line.to_owned());
        }
    }
}

// Mirror PlotStream.schema so a rejected update cannot poison late readers.
fn valid_header(record: &serde_json::Value) -> bool {
    fn label(value: &serde_json::Value) -> bool {
        value
            .as_str()
            .is_some_and(|s| s.encode_utf16().count() <= 80 && !s.chars().any(|c| c < ' '))
    }
    let Some(names) = record["names"].as_array() else {
        return false;
    };
    record["plot"] == "header"
        && (1..=32).contains(&names.len())
        && names.iter().enumerate().all(|(i, name)| {
            label(name)
                && name.as_str().is_some_and(|s| !s.trim().is_empty())
                && !names[..i].contains(name)
        })
        && record.get("title").is_none_or(label)
        && record
            .get("interval_ms")
            .is_none_or(|ms| ms.as_f64().is_some_and(|v| v > 0.0))
        && record.get("units").is_none_or(|units| {
            units
                .as_array()
                .is_some_and(|a| a.len() == names.len() && a.iter().all(label))
        })
        && record.get("digital").is_none_or(|flags| {
            flags.as_array().is_some_and(|a| {
                a.len() == names.len() && a.iter().all(serde_json::Value::is_boolean)
            })
        })
}

impl SharedSerialManager {
    /// Snapshot the current schema for an attached plotter. Never replay data
    /// into the shared broadcaster or the raw stream of another client.
    pub fn plot_header(&self, port: &str) -> Option<String> {
        let buffer = self.output_buffers.get(&self.resolve_port_key(port))?;
        let header = buffer.plot_header.lock().ok()?;
        header.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::SerialStreamEvent;
    use std::sync::Arc;
    use tokio::sync::broadcast;

    #[test]
    fn independent_readers_share_one_schema_until_port_close() {
        let manager = SharedSerialManager::new();
        let port = "COM3";
        let output = Arc::new(PortOutputBuffer::new());
        manager.output_buffers.insert(port.into(), output.clone());
        let (tx, _) = broadcast::channel(8);
        manager.broadcasters.insert(port.into(), tx.clone());
        let mut first = manager.attach_reader(port, "first", None).unwrap();
        let header = r#"{"plot":"header","names":["PIR"]}"#;
        output.remember_plot_header(header);
        for other in [
            "log",
            r#"{"plot":"row","values":[1]}"#,
            r#"{"plot":"header","names":[]}"#,
            r#"{"plot":"header","names":["A","A"]}"#,
            r#"{"plot":"header","names":["X"],"units":[]}"#,
            r#"{"plot":"header","names":["X"],"digital":[1]}"#,
            r#"{"plot":"header","names":["X"],"interval_ms":0}"#,
        ] {
            output.remember_plot_header(other);
        }
        let mut late = manager.attach_reader(port, "late", None).unwrap();
        assert_eq!(manager.plot_header(port).as_deref(), Some(header));
        assert!(manager.plot_header("COM4").is_none());
        assert_eq!(tx.send(SerialStreamEvent::Data("1".into())).unwrap(), 2);
        for rx in [&mut first, &mut late] {
            assert!(matches!(rx.try_recv(), Ok(SerialStreamEvent::Data(line)) if line == "1"));
        }
        drop(first);
        let next = r#"{"plot":"header","names":["IR"]}"#;
        output.remember_plot_header(next);
        assert_eq!(manager.plot_header(port).as_deref(), Some(next));
        assert_eq!(tx.send(SerialStreamEvent::Data("2".into())).unwrap(), 1);
        assert!(matches!(late.try_recv(), Ok(SerialStreamEvent::Data(line)) if line == "2"));
        manager.output_buffers.remove(port);
        assert!(manager.plot_header(port).is_none());
    }
}
