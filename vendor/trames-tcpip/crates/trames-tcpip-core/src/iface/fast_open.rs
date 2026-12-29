//! Client-side Fast Open state. Only explicitly requested opens use it.
use super::*;
use crate::{time::Duration, wire::transport::FastOpen};
use alloc::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Path {
    pub source: IpAddr,
    pub peer: SocketAddr,
    pub device: u32,
    pub mark: u32,
}

struct Entry {
    path: Path,
    // A negative entry suppresses both requests and data on this path.
    value: Option<(FastOpen, usize)>,
    retry_after: Instant,
    until: Instant,
}

pub(super) struct Cache {
    limit: usize,
    entries: VecDeque<Entry>,
}
impl Default for Cache {
    fn default() -> Self {
        Self {
            limit: 64,
            entries: VecDeque::new(),
        }
    }
}
impl Interface {
    /// Maximum paths for [crate::socket::tcp::Socket::connect_fast_open].
    /// The default is 64, populated lazily. Zero forces ordinary handshakes.
    /// Changing the limit or calling this again clears previously learned paths.
    pub fn set_fast_open_cache_limit(&mut self, entries: usize) {
        self.cx.fast_open.limit = entries;
        self.cx.fast_open.entries = VecDeque::new();
    }
    /// Forget learned cookies and negative responses after a network change.
    pub fn clear_fast_open_cache(&mut self) {
        self.cx.fast_open.entries.clear();
    }
}
impl Context {
    pub(crate) fn fast_offer(&mut self, path: Path) -> Option<(FastOpen, usize)> {
        let cache = &mut self.fast_open;
        if cache.limit == 0 {
            return None;
        }
        if let Some(i) = cache.entries.iter().position(|e| e.path == path) {
            let entry = cache.entries.remove(i).unwrap();
            if self.now < entry.until {
                let offer = if self.now >= entry.retry_after {
                    entry.value
                } else {
                    None
                };
                cache.entries.push_front(entry);
                return offer;
            }
        }
        Some((FastOpen::REQUEST, 0))
    }
    pub(crate) fn fast_learn(
        &mut self,
        path: Path,
        value: Option<(FastOpen, usize)>,
        rejected: bool,
    ) {
        let cache = &mut self.fast_open;
        if cache.limit == 0 {
            return;
        }
        if let Some(i) = cache.entries.iter().position(|e| e.path == path) {
            cache.entries.remove(i);
        } else if cache.entries.len() == cache.limit {
            cache.entries.pop_back();
        }
        let ttl = if value.is_some() { 3600 } else { 60 };
        cache.entries.push_front(Entry {
            path,
            value,
            // A replacement cookie can accompany a rejection. Keep the
            // replacement but allow the path to recover before using it.
            retry_after: self.now + Duration::from_secs(if rejected { 60 } else { 0 }),
            until: self.now + Duration::from_secs(ttl),
        });
    }
}
