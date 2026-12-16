// SPDX-License-Identifier: GPL-3.0-or-later
//! Endpoint ownership for one external device session. Hosted sockets
//! continue to use Endpoint directly. Never use guest handles as OS fds.
use super::*;
use core::sync::atomic::{AtomicU64, Ordering};
use parking_lot::RwLock;
use trames_shared::collections::HashMap;

struct Entry {
    endpoint: Arc<Endpoint>,
    ready: Arc<Readiness>,
}

#[derive(Default)]
pub struct Host {
    endpoints: RwLock<HashMap<u64, Entry>>,
    quota: Arc<Quota>,
}

impl Host {
    fn retain(&self, id: u64) -> Result<Arc<Endpoint>> {
        self.endpoints
            .read()
            .get(&id)
            .map(|e| e.endpoint.clone())
            .ok_or(NetError(9))
    }

    fn publish(&self, endpoint: Arc<Endpoint>) -> Result<Opened> {
        // Allocate only at creation. Even a late completion from a destroyed
        // session cannot wake a different endpoint after descriptor reuse.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .map_err(|_| NetError(23))?;
        let opened = Opened {
            id,
            ready: Arc::default(),
            dedicated_echo: endpoint.dedicated_echo(),
            error_queue: endpoint.error_queue(),
        };
        let entry = Entry {
            endpoint,
            ready: opened.ready.clone(),
        };
        let mut table = self.endpoints.write();
        table.try_reserve(1).map_err(|_| NetError(105))?;
        table.insert(id, entry);
        Ok(opened)
    }

    /// Register this observer with the existing event executor. Sample
    /// poll_epoch when draining, then notify the matching session handle.
    pub fn observer(&self, id: u64) -> Result<trames_platform::fd::OwnedFd> {
        self.retain(id)?.poll_event_fd().map_err(from_io)
    }

    pub fn notify(&self, id: u64) -> Result<()> {
        let signal = self
            .endpoints
            .read()
            .get(&id)
            .map(|e| e.ready.clone())
            .ok_or(NetError(9))?;
        signal.notify_atomic();
        Ok(())
    }
}

macro_rules! dispatch {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $result:ty;)*) => {
        $(fn $name(&self, id: u64, $($arg: $ty),*) -> Result<$result> {
            self.retain(id)?.$name($($arg),*)
        })*
    };
}
impl Device for Host {
    fn primary(&self) -> Option<crate::NetworkInfo> {
        crate::interfaces::primary()
    }
    fn open(&self, family: u32, request: Internet) -> Result<Opened> {
        use crate::admission::Transport;
        let kind = match request.transport {
            Transport::Tcp => 1,
            Transport::Udp | Transport::Ping => 2,
            Transport::Raw => 3,
        };
        if Internet::new(family, kind, u32::from(request.protocol))? != request {
            return Err(NetError(93));
        }
        self.publish(Endpoint::open(family, request, self.quota.reserve()?)?)
    }
    fn accept(&self, id: u64) -> Result<(Opened, SocketAddr)> {
        let (child, peer) = self.retain(id)?.accept(self.quota.reserve()?)?;
        Ok((self.publish(child)?, peer))
    }
    fn close(&self, id: u64) {
        // Release the observer, descriptor and reservation outside the table.
        let entry = self.endpoints.write().remove(&id);
        if let Some(entry) = entry {
            entry.ready.notify_atomic();
        }
    }
    fn discard_echo(&self, id: u64) {
        if let Ok(endpoint) = self.retain(id) {
            endpoint.discard_echo();
        }
    }
    fn poll_epoch(&self, id: u64) -> Option<[u64; 2]> {
        self.retain(id).ok()?.poll_epoch()
    }
    fn ready_many(&self, sockets: &[(u64, u16)]) -> Vec<u16> {
        // Some hosts report readiness only on the last occurrence of
        // a repeated descriptor. Sample one union and project each mask.
        let mut positions = HashMap::<u64, usize>::default();
        positions.reserve(sockets.len());
        let mut live: Vec<(Arc<Endpoint>, u16)> = Vec::with_capacity(sockets.len());
        {
            let table = self.endpoints.read();
            for &(id, mask) in sockets {
                if let Some(&i) = positions.get(&id) {
                    live[i].1 |= mask;
                } else if let Some(entry) = table.get(&id) {
                    positions.insert(id, live.len());
                    live.push((entry.endpoint.clone(), mask));
                }
            }
        }
        let levels = host_io::sample_many(live.iter().map(|(e, m)| (e.as_ref(), *m)));
        if live.len() == sockets.len() {
            return levels;
        }
        sockets
            .iter()
            .map(|(id, mask)| {
                positions
                    .get(id)
                    .map_or(32, |&i| levels[i] & (mask | 8 | 16 | 32))
            })
            .collect()
    }
    operations!(dispatch);
}
