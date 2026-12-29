// SPDX-License-Identifier: GPL-3.0-or-later
//! Select original wait sources once, independent of executor or device ABI.
use super::*;
/// One original native observer, with stable identity across repeated waits.
/// The handle keeps that identity allocated until its registration is retired.
#[derive(Clone)]
pub enum WaitSource {
    Native(Arc<native::Socket>),
    #[cfg(not(target_os = "none"))]
    Wire(Arc<WireSource>),
    Local(Arc<LinkSignal>),
}
impl WaitSource {
    pub fn identity(&self) -> usize {
        match self {
            Self::Native(s) => Arc::as_ptr(s) as usize,
            #[cfg(not(target_os = "none"))]
            Self::Wire(s) => Arc::as_ptr(s) as usize,
            Self::Local(s) => Arc::as_ptr(s) as usize,
        }
    }
    pub fn local(&self) -> Option<&Arc<trames_shared::Readiness>> {
        match self {
            Self::Local(s) => Some(&s.ready),
            #[cfg(target_os = "none")]
            Self::Native(s) => Some(s.native_readiness()),
            #[cfg(not(target_os = "none"))]
            _ => None,
        }
    }
}
impl Socket {
    /// Existing native edge observers and packet-stack timer for one retained
    /// operation. Drain old edges before the deciding retry; no service thread.
    pub fn wait_interests(&self) -> (Vec<WaitSource>, Option<Duration>) {
        let _operation = self.operation.observe();
        let (mut native, fabric) = match &self.backend {
            SocketBackend::Native(s) => (vec![s.clone()], None),
            SocketBackend::Hybrid(s) => {
                let (native, fabric) = s.waiters(5);
                (native.into_iter().map(|(s, _)| s).collect(), fabric)
            }
            SocketBackend::Virtual(s) => (Vec::new(), Some(s.fabric())),
            SocketBackend::Packet(_) | SocketBackend::Netlink(_) => (Vec::new(), None),
        };
        // With a protocol driver, the deciding socket retry only examines
        // socket queues. Draining the shared wire here would consume its
        // one-shot notification without pumping or rearming the link.
        let fabric = fabric.filter(|f| !f.driven());
        let delay = fabric.as_ref().map(|f| f.next_wait());
        let external = fabric.as_ref().and_then(|f| f.external_waiter());
        let dns = fabric.as_ref().and_then(Fabric::dns_wait);
        if let Some(fabric) = fabric {
            native.extend(fabric.native_waiters().into_iter().map(|(s, _)| s));
        }
        let delay = native
            .iter()
            .filter_map(|s| s.dns_delay())
            .chain(delay)
            .min();
        let mut sources: Vec<_> = native
            .into_iter()
            .flat_map(|socket| socket.wait_interests())
            .collect();
        // The protocol driver still owns control traffic and timers.
        // A parked data caller may resume directly on its queue's IRQ.
        let queue = match &self.backend {
            SocketBackend::Virtual(socket) => socket.queue_signal(),
            SocketBackend::Hybrid(socket) if socket.uses_guest_transport() => {
                socket.active_guest().and_then(|s| s.queue_signal())
            }
            _ => None,
        };
        if let Some(queue) = queue {
            sources.push(WaitSource::Local(queue));
        }
        if let Some(link) = external {
            match link {
                LinkWait::Local(s) => sources.push(WaitSource::Local(s)),
                #[cfg(not(target_os = "none"))]
                LinkWait::Wire(w) => sources.extend(w.sources().into_iter().map(WaitSource::Wire)),
            }
        }
        if let Some((queue, _)) = dns {
            sources.push(WaitSource::Local(queue));
        }
        (sources, delay)
    }
}

#[cfg(target_os = "none")]
impl WaitSource {
    pub(crate) fn protocol_source(
        &self,
    ) -> trames_shared::io::Result<trames_shared::ProtocolSource> {
        Ok(trames_shared::ProtocolSource::Local(
            self.readiness().clone(),
        ))
    }
    pub fn readiness(&self) -> &Arc<trames_shared::Readiness> {
        match self {
            Self::Native(s) => s.native_readiness(),
            Self::Local(s) => &s.ready,
        }
    }
}
#[cfg(target_os = "none")]
impl Socket {
    /// Subscribe before the deciding level retry. The bindings retain the
    /// local wake source without keeping an obsolete socket alive.
    pub fn subscribe_sources(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        subscriptions: &mut Vec<trames_shared::IoSubscription>,
    ) -> Option<Duration> {
        let (sources, delay) = self.wait_interests();
        subscriptions.extend(
            sources
                .into_iter()
                .map(|source| source.readiness().subscribe(signal)),
        );
        delay
    }
}
