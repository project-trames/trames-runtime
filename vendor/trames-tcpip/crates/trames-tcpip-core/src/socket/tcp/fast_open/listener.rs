use super::*;
use core::hash::Hasher;
#[cfg(target_has_atomic = "ptr")]
use core::sync::atomic::{AtomicUsize as Counter, Ordering::Relaxed};
#[cfg(not(target_has_atomic = "ptr"))]
type Counter = core::cell::Cell<usize>;

/// Optional synchronous response to a complete, replay-safe request.
/// Arguments are the local and peer endpoints, the SYN payload and a
/// bounded reply buffer. Return Some(bytes_written) to consume the entire
/// request, or None to leave it for normal reads. An oversized result is
/// treated as None. Data may arrive before authentication or be replayed.
/// Do not block, perform irreversible actions or assume a full message.
pub type FastOpenResponder = fn(SocketAddr, SocketAddr, &[u8], &mut [u8]) -> Option<usize>;

struct Group {
    key: [u8; 16],
    pending: Counter,
    limit: usize,
}

/// Share a clone among the listening slots of one service. A pending
/// early open uses a permit until establishment, reset, recycling or drop.
/// Supply an independent random server secret, never the public flow seed.
#[derive(Clone)]
pub struct FastOpenListener {
    group: Shared<Group>,
    pub(super) responder: Option<FastOpenResponder>,
}
impl core::fmt::Debug for FastOpenListener {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FastOpenListener")
            .field("limit", &self.group.limit)
            .finish_non_exhaustive()
    }
}
impl FastOpenListener {
    /// Zero disables both cookie issuance and early data.
    pub fn new(key: [u8; 16], pending_limit: usize) -> Self {
        Self {
            group: Shared::new(Group {
                key,
                pending: Counter::new(0),
                limit: pending_limit,
            }),
            responder: None,
        }
    }
    /// Enable an immediate reply for replay-safe application protocols.
    pub fn with_responder(mut self, responder: FastOpenResponder) -> Self {
        self.responder = Some(responder);
        self
    }
    pub fn pending(&self) -> usize {
        #[cfg(target_has_atomic = "ptr")]
        {
            self.group.pending.load(Relaxed)
        }
        #[cfg(not(target_has_atomic = "ptr"))]
        {
            self.group.pending.get()
        }
    }
    pub(super) fn reserve(&self) -> Option<Permit> {
        let group = &self.group;
        // The permit bounds a count only. TCP state stays with its owner.
        #[cfg(target_has_atomic = "ptr")]
        #[allow(deprecated)] // Rust 1.88 predates AtomicUsize::try_update.
        group
            .pending
            .fetch_update(Relaxed, Relaxed, |v| (v < group.limit).then(|| v + 1))
            .ok()?;
        #[cfg(not(target_has_atomic = "ptr"))]
        {
            if self.pending() >= group.limit {
                return None;
            }
            group.pending.set(self.pending() + 1);
        }
        Some(Permit(self.clone()))
    }
    pub(super) fn full(&self) -> bool {
        self.pending() >= self.group.limit
    }
    pub(super) fn cookie(&self, local: SocketAddr, peer: SocketAddr, hour: u64) -> FastOpen {
        // Port changes on the next connection are expected. Bind the
        // cookie to the client address, server address and service port.
        let mut h = crate::iface::tuple_hash(&self.group.key, local, SocketAddr::new(peer.ip(), 0));
        h.write(b"trames/fast-open/v1");
        h.write(&hour.to_be_bytes());
        FastOpen::cookie(&h.finish().to_be_bytes()).unwrap()
    }
}

#[derive(Debug)]
pub(super) struct Permit(FastOpenListener);
impl Drop for Permit {
    fn drop(&mut self) {
        let n = &self.0.group.pending;
        #[cfg(target_has_atomic = "ptr")]
        n.fetch_sub(1, Relaxed);
        #[cfg(not(target_has_atomic = "ptr"))]
        n.set(n.get() - 1);
    }
}
