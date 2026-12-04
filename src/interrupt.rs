//! Cooperative cancellation for long-running archive operations.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// A cloneable flag that asks a running collection to stop at the next safe point.
///
/// Triggering it never aborts a write in progress: the run finishes the current
/// request, keeps every completed item, and returns a
/// [`Report`](crate::Report) whose `stop` is
/// [`Stop::Interrupted`](crate::Stop::Interrupted). Give it to a
/// sink with [`FolderSink::with_interrupt`](crate::FolderSink::with_interrupt)
/// or [`SiteSink::with_interrupt`](crate::SiteSink::with_interrupt) and trigger
/// it from a signal handler or another thread.
#[derive(Debug, Clone, Default)]
pub struct Interrupt(Arc<AtomicBool>);

impl Interrupt {
    /// Create an untriggered flag.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask every run sharing this flag to stop.
    pub fn trigger(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether a stop was requested.
    pub fn is_triggered(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_one_flag() {
        let flag = Interrupt::new();
        let handle = flag.clone();
        assert!(!flag.is_triggered());
        handle.trigger();
        assert!(flag.is_triggered());
    }
}
