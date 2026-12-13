//! Unit tests for the bounded NDJSON [`LineBuffer`] (FastLED/fbuild#2371).

use super::{LineBuffer, MAX_LINE_BYTES};

/// A character split across two reads must decode intact: the reader used to
/// decode each chunk on its own, turning `✓` into two replacement characters.
#[test]
fn a_multibyte_character_split_across_chunks_is_decoded_intact() {
    let mut buffer = LineBuffer::new();
    buffer
        .push(b"{\"type\":\"log\",\"message\":\"pass \xE2\x9C")
        .expect("first chunk fits");

    assert_eq!(
        buffer.next_line(),
        None,
        "an incomplete line must not be handed out"
    );

    buffer.push(b"\x93\"}\n").expect("second chunk fits");
    assert_eq!(
        buffer.next_line().as_deref(),
        Some("{\"type\":\"log\",\"message\":\"pass \u{2713}\"}")
    );
    assert_eq!(buffer.next_line(), None, "the buffer is drained");
}

/// One read can carry several complete lines plus a trailing partial one; the
/// partial line must be kept for the next read instead of being decoded early.
#[test]
fn complete_lines_are_split_out_and_a_trailing_partial_line_is_kept() {
    let mut buffer = LineBuffer::new();
    buffer
        .push(b"{\"type\":\"log\",\"message\":\"one\"}\n{\"type\":\"log\",\"message\":\"tw")
        .expect("chunk fits");

    assert_eq!(
        buffer.next_line().as_deref(),
        Some("{\"type\":\"log\",\"message\":\"one\"}")
    );
    assert_eq!(buffer.next_line(), None);

    buffer.push(b"o\"}\n").expect("chunk fits");
    assert_eq!(
        buffer.next_line().as_deref(),
        Some("{\"type\":\"log\",\"message\":\"two\"}")
    );
}

/// The line ceiling keeps a malformed or truncated stream from growing the
/// CLI's memory without bound.
#[test]
fn an_unterminated_line_past_the_ceiling_is_refused() {
    let mut buffer = LineBuffer::new();
    let error = buffer
        .push(&vec![b'x'; MAX_LINE_BYTES + 1])
        .expect_err("an unterminated over-long line must be refused");

    let message = error.to_string();
    assert!(
        message.contains("no newline") && message.contains(&MAX_LINE_BYTES.to_string()),
        "the error must name the ceiling: {message}"
    );
}

/// A line AT the ceiling is still legal - the cap is inclusive.
#[test]
fn a_line_at_the_ceiling_is_accepted() {
    let mut buffer = LineBuffer::new();
    buffer
        .push(&vec![b'y'; MAX_LINE_BYTES])
        .expect("at the cap");
    buffer.push(b"\n").expect("terminator fits");

    let line = buffer.next_line().expect("a complete line");
    assert_eq!(line.len(), MAX_LINE_BYTES);
}

/// A CRLF-terminated line loses both terminators.
#[test]
fn a_crlf_terminator_is_trimmed() {
    let mut buffer = LineBuffer::new();
    buffer.push(b"{\"type\":\"log\"}\r\n").expect("chunk fits");
    assert_eq!(buffer.next_line().as_deref(), Some("{\"type\":\"log\"}"));
}
