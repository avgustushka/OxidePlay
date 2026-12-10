//! Latest-frame overwrite mailbox for zero-queue-lag capture and rendering.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug)]
struct Inner<T> {
    slot: Mutex<Option<T>>,
    cv: Condvar,
    closed: AtomicBool,
    dropped: AtomicU64,
}

/// Thread-safe single-slot mailbox that keeps only the newest item.
///
/// Pushing a new item while an older item has not been consumed yet overwrites
/// the unread item and increments the drop counter so latency never accumulates.
#[derive(Debug)]
pub struct FrameMailbox<T> {
    inner: Arc<Inner<T>>,
}

impl<T> Clone for FrameMailbox<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Default for FrameMailbox<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> FrameMailbox<T> {
    /// Creates an open, empty mailbox.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                slot: Mutex::new(None),
                cv: Condvar::new(),
                closed: AtomicBool::new(false),
                dropped: AtomicU64::new(0),
            }),
        }
    }

    /// Pushes `item` as the latest value, dropping any unread older item.
    ///
    /// Returns `true` if accepted, or `false` if the mailbox is already closed.
    pub fn push(&self, item: T) -> bool {
        self.push_returning_evicted(item).0
    }

    /// Pushes `item` as the latest value and returns `(accepted, evicted_previous_item)`.
    pub fn push_returning_evicted(&self, item: T) -> (bool, Option<T>) {
        if self.inner.closed.load(Ordering::Acquire) {
            return (false, None);
        }
        let mut guard = match self.inner.slot.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if self.inner.closed.load(Ordering::Acquire) {
            return (false, None);
        }
        let evicted = guard.replace(item);
        if evicted.is_some() {
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.cv.notify_one();
        (true, evicted)
    }

    /// Returns `true` if a frame is currently waiting in the mailbox without consuming it.
    pub fn has_pending(&self) -> bool {
        let guard = match self.inner.slot.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.is_some()
    }

    /// Waits up to `timeout` for the latest item.
    ///
    /// Returns `None` on timeout or if the mailbox was closed while empty.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<T> {
        let mut guard = match self.inner.slot.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(item) = guard.take() {
            return Some(item);
        }
        let (mut guard, _) = match self
            .inner
            .cv
            .wait_timeout_while(guard, timeout, |slot| {
                slot.is_none() && !self.inner.closed.load(Ordering::Acquire)
            }) {
            Ok(res) => res,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.take()
    }

    /// Non-blocking pop of the latest item, if any.
    pub fn try_recv(&self) -> Option<T> {
        let mut guard = match self.inner.slot.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.take()
    }

    /// Closes the mailbox, drops any buffered item, and wakes all waiters.
    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        let mut guard = match self.inner.slot.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = None;
        self.inner.cv.notify_all();
    }

    /// Returns `true` if [`FrameMailbox::close`] has been called.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// Returns total overwritten (dropped) items since creation.
    pub fn dropped_count(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn mailbox_overwrites_old_items_and_tracks_drops() {
        let mb = FrameMailbox::new();
        assert!(mb.push(1));
        assert!(mb.push(2));
        assert!(mb.push(3));
        assert_eq!(mb.dropped_count(), 2);
        assert!(mb.has_pending());
        assert_eq!(mb.try_recv(), Some(3));
        assert!(!mb.has_pending());
        assert_eq!(mb.try_recv(), None);

        let (accepted, evicted) = mb.push_returning_evicted(10);
        assert!(accepted);
        assert_eq!(evicted, None);
        let (accepted2, evicted2) = mb.push_returning_evicted(20);
        assert!(accepted2);
        assert_eq!(evicted2, Some(10));
    }

    #[test]
    fn mailbox_close_wakes_waiter_and_rejects_pushes() {
        let mb = FrameMailbox::<u32>::new();
        let mb_wait = mb.clone();
        let handle = thread::spawn(move || mb_wait.recv_timeout(Duration::from_secs(5)));
        thread::sleep(Duration::from_millis(20));
        mb.close();
        assert_eq!(handle.join().expect("thread joined"), None);
        assert!(!mb.push(42));
        assert!(mb.is_closed());
    }
}
