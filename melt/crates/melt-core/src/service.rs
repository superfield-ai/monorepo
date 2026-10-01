//! Service lifecycle. Health endpoints read [`State`]:
//! live is true once the process runs, ready only in `Ready`.

use crate::Result;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Starting = 0,
    Ready = 1,
    Draining = 2,
    Stopped = 3,
}

impl State {
    fn from_u8(v: u8) -> State {
        match v {
            0 => State::Starting,
            1 => State::Ready,
            2 => State::Draining,
            _ => State::Stopped,
        }
    }
}

/// Shared, lock-free lifecycle state. Clone the handle by wrapping it in an `Arc`.
#[derive(Debug)]
pub struct Lifecycle(AtomicU8);

impl Default for Lifecycle {
    fn default() -> Self {
        Lifecycle(AtomicU8::new(State::Starting as u8))
    }
}

impl Lifecycle {
    pub fn state(&self) -> State {
        State::from_u8(self.0.load(Ordering::SeqCst))
    }

    pub fn set(&self, s: State) {
        self.0.store(s as u8, Ordering::SeqCst);
    }

    pub fn is_ready(&self) -> bool {
        self.state() == State::Ready
    }
}

/// A long-running melt service, such as an API server or a worker.
pub trait Service {
    fn name(&self) -> &'static str;

    /// Acquire resources and start. Return only when the service is ready to serve.
    fn start(&mut self) -> Result<()>;

    /// Stop accepting work, finish in-flight work, then release resources.
    fn drain(&mut self) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_not_ready_and_tracks_changes() {
        let l = Lifecycle::default();
        assert_eq!(l.state(), State::Starting);
        assert!(!l.is_ready());
        l.set(State::Ready);
        assert!(l.is_ready());
        l.set(State::Draining);
        assert!(!l.is_ready());
    }
}
