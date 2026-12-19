//! Hardware-free policy for a Link direct (ICE/STUN) attempt with bounded relay fallback (#2472).
//!
//! Pure state machine: the caller feeds elapsed time and events, and acts on the returned path.
//! Rules: a direct attempt that does not connect within `direct_timeout`, fails, or sees expired
//! signaling falls back to the authenticated relay; once the upload is committed to a path it
//! never switches, so an image cannot be delivered twice.
use std::time::Duration;

/// Default bound on how long a direct attempt may negotiate before the relay is used.
pub const DEFAULT_DIRECT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    Direct,
    Relay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    DirectConnected,
    DirectFailed,
    SignalingExpired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Negotiating,
    Chosen(Path),
    Committed(Path),
}

#[derive(Debug)]
pub struct Negotiation {
    direct_timeout: Duration,
    state: State,
}

impl Negotiation {
    pub fn new(direct_timeout: Duration) -> Self {
        Self {
            direct_timeout,
            state: State::Negotiating,
        }
    }

    /// Apply an event; ignored once a path is chosen.
    pub fn on_event(&mut self, event: Event) {
        if self.state == State::Negotiating {
            self.state = State::Chosen(match event {
                Event::DirectConnected => Path::Direct,
                Event::DirectFailed | Event::SignalingExpired => Path::Relay,
            });
        }
    }

    /// Advance the clock; a still-negotiating attempt past its bound falls back to relay.
    pub fn poll(&mut self, elapsed: Duration) -> Option<Path> {
        if self.state == State::Negotiating && elapsed >= self.direct_timeout {
            self.state = State::Chosen(Path::Relay);
        }
        self.path()
    }

    /// The chosen path, or `None` while still negotiating.
    pub fn path(&self) -> Option<Path> {
        match self.state {
            State::Negotiating => None,
            State::Chosen(p) | State::Committed(p) => Some(p),
        }
    }

    /// Commit the upload to the chosen path. Returns it exactly once; later calls return `None`
    /// so the same image is never sent over a second path.
    pub fn commit(&mut self) -> Option<Path> {
        match self.state {
            State::Chosen(p) => {
                self.state = State::Committed(p);
                Some(p)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const T: Duration = Duration::from_secs(5);

    #[test]
    fn times_out_to_relay() {
        let mut n = Negotiation::new(T);
        assert_eq!(n.poll(Duration::from_secs(4)), None);
        assert_eq!(n.poll(T), Some(Path::Relay));
    }

    #[test]
    fn connects_direct_before_timeout() {
        let mut n = Negotiation::new(T);
        n.on_event(Event::DirectConnected);
        assert_eq!(n.poll(Duration::from_secs(60)), Some(Path::Direct));
    }

    #[test]
    fn failure_and_expired_signaling_fall_back() {
        for e in [Event::DirectFailed, Event::SignalingExpired] {
            let mut n = Negotiation::new(T);
            n.on_event(e);
            assert_eq!(n.path(), Some(Path::Relay));
        }
    }

    #[test]
    fn late_direct_event_cannot_override_relay() {
        let mut n = Negotiation::new(T);
        n.poll(T);
        n.on_event(Event::DirectConnected);
        assert_eq!(n.path(), Some(Path::Relay));
    }

    #[test]
    fn commit_is_once_only_and_path_is_frozen() {
        let mut n = Negotiation::new(T);
        assert_eq!(n.commit(), None);
        n.on_event(Event::DirectConnected);
        assert_eq!(n.commit(), Some(Path::Direct));
        assert_eq!(n.commit(), None);
        n.on_event(Event::DirectFailed);
        assert_eq!(n.path(), Some(Path::Direct));
    }
}
