// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold executor returns only. Senders link prepared records. The one
//! embedding consumer checks the queue after installing its notification.
use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use trames_shared::{
    queue::{Record, Records},
    state::Slot,
    time::Instant,
    EmbeddingWait, Readiness,
};

struct State<T> {
    open: bool,
    items: Records<Slot<Option<T>>>,
}
struct Channel<T> {
    state: Slot<State<T>>,
    writers: AtomicUsize,
    changed: Arc<Readiness>,
}
pub(crate) struct Sender<T>(Arc<Channel<T>>);
pub(crate) struct Receiver<T>(Arc<Channel<T>>);
pub(crate) enum RecvTimeoutError {
    Timeout,
    Disconnected,
}
pub(crate) fn channel<T>() -> (Sender<T>, Receiver<T>) {
    let queue = Arc::new(Channel {
        state: Slot::new(State {
            open: true,
            items: Records::default(),
        }),
        writers: AtomicUsize::new(1),
        changed: Arc::default(),
    });
    (Sender(queue.clone()), Receiver(queue))
}
impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.0.writers.fetch_add(1, Ordering::Relaxed);
        Self(self.0.clone())
    }
}
impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if self.0.writers.fetch_sub(1, Ordering::Release) == 1 {
            self.0.changed.notify_atomic();
        }
    }
}
impl<T> Sender<T> {
    pub(crate) fn send(&self, value: T) -> Result<(), ()> {
        let mut node = Some(Record::new(Slot::new(Some(value))));
        self.0.state.with(|state| {
            if state.open {
                state.items.push(node.take().unwrap());
            }
        });
        if node.is_some() {
            return Err(());
        }
        self.0.changed.notify_atomic();
        Ok(())
    }
}
impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let remaining = self.0.state.with(|state| {
            state.open = false;
            core::mem::take(&mut state.items)
        });
        drop(remaining);
    }
}
impl<T> Receiver<T> {
    pub(crate) fn recv(&self) -> Result<T, RecvTimeoutError> {
        self.until(None)
    }
    pub(crate) fn recv_timeout(&self, duration: Duration) -> Result<T, RecvTimeoutError> {
        self.until(Instant::now().checked_add(duration))
    }
    fn take(&self) -> Result<Option<T>, RecvTimeoutError> {
        let node = self.0.state.with(|state| {
            let node = state.items.pop();
            if node.is_none() && self.0.writers.load(Ordering::Acquire) == 0 {
                return Err(RecvTimeoutError::Disconnected);
            }
            Ok(node)
        })?;
        Ok(node.map(|n| n.target.take().expect("original executor event")))
    }
    fn until(&self, deadline: Option<Instant>) -> Result<T, RecvTimeoutError> {
        if let Some(value) = self.take()? {
            return Ok(value);
        }
        let mut wait = EmbeddingWait::new().map_err(|_| RecvTimeoutError::Disconnected)?;
        loop {
            wait.begin();
            wait.retain([self.0.changed.subscribe(wait.signal())]);
            if let Some(value) = self.take()? {
                return Ok(value);
            }
            if let Some(at) = deadline {
                if at <= Instant::now() {
                    return Err(RecvTimeoutError::Timeout);
                }
                wait.until(at);
            }
            wait.wait().map_err(|_| RecvTimeoutError::Disconnected)?;
        }
    }
}
