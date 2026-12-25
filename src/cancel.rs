//! Cooperative cancellation shared between the MCP layer and the engine.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// A cloneable flag that is set when the client cancels a request.
///
/// The engine checks it before every step and while it sleeps or polls, so a
/// cancelled plan stops before the next action is sent.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>, Option<Instant>, Option<Arc<AtomicBool>>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
            || self.1.is_some_and(|deadline| Instant::now() >= deadline)
            || self.2.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    pub(crate) fn until(&self, deadline: Instant) -> Self {
        Self(self.0.clone(), Some(self.1.map_or(deadline, |old| old.min(deadline))), self.2.clone())
    }

    pub(crate) fn or_cancelled(mut self, other: &Self) -> Self {
        self.2 = Some(other.0.clone());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_flag() {
        let a = CancelToken::new();
        let b = a.clone();
        assert!(!b.is_cancelled());
        a.cancel();
        assert!(b.is_cancelled());
    }
}
