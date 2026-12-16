// SPDX-License-Identifier: GPL-3.0-or-later
//! Native observers and standalone descriptor waits. Protocol turns use local
//! readiness directly, even if the executor also owns native sockets.
use super::*;
use trames_shared::{io, ProtocolSource};

pub(crate) struct Mirror(
    trames_platform::NotifyReceiver,
    trames_platform::NotifySender,
);
impl Mirror {
    pub(crate) fn wake(&self) {
        let _ = self.1.notify();
    }
}
impl LinkSignal {
    pub(crate) fn receiver(&self) -> io::Result<&trames_platform::NotifyReceiver> {
        if let Some(m) = self.mirror.get() {
            return Ok(&m.0);
        }
        let (rx, tx) = trames_platform::notification()?;
        // Close the gap between the caller's last level check and publication.
        // Only the winning initializer needs to schedule a recheck.
        let m = self.mirror.get_or_init(|| {
            let m = Mirror(rx, tx);
            m.wake();
            m
        });
        Ok(&m.0)
    }
    pub(crate) fn drain(&self) {
        if let Some(m) = self.mirror.get() {
            let _ = m.0.clear();
        }
    }
}
impl LinkWait {
    pub(crate) fn drain(&self) {
        match self {
            Self::Local(s) => s.drain(),
            Self::Wire(w) => w.drain(),
        }
    }
}

/// One original native observer, with stable identity across repeated waits.
/// The handle keeps that identity allocated until its registration is retired.
#[derive(Clone)]
pub enum WaitSource {
    Native(Arc<native::Socket>),
    Wire(Arc<WireSource>),
    Local(Arc<LinkSignal>),
}
impl WaitSource {
    pub fn identity(&self) -> usize {
        match self {
            Self::Native(s) => Arc::as_ptr(s) as usize,
            Self::Wire(s) => Arc::as_ptr(s) as usize,
            Self::Local(s) => Arc::as_ptr(s) as usize,
        }
    }
    pub fn drain(&self) {
        match self {
            Self::Native(s) => {
                let _ = s.poll_epoch();
            }
            Self::Wire(s) => s.drain(),
            Self::Local(s) => s.drain(),
        }
    }
    fn fd(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
        match self {
            Self::Native(s) => s.wait_event_fd(),
            Self::Local(s) => {
                use trames_platform::fd::AsFd;
                s.receiver()?.as_fd().try_clone_to_owned()
            }
            Self::Wire(s) => {
                #[cfg(unix)]
                {
                    use trames_platform::fd::AsFd;
                    s.as_fd().try_clone_to_owned()
                }
                #[cfg(windows)]
                s.fd()
            }
        }
    }
    pub fn local(&self) -> Option<&Arc<trames_shared::Readiness>> {
        match self {
            Self::Local(s) => Some(&s.ready),
            _ => None,
        }
    }
    pub(crate) fn protocol_source(&self) -> io::Result<ProtocolSource> {
        match self {
            Self::Local(s) => Ok(ProtocolSource::Local(s.ready.clone())),
            _ => Ok(ProtocolSource::Native(self.identity(), self.open()?)),
        }
    }
    pub fn open(&self) -> trames_shared::io::Result<trames_shared::HostFd> {
        let keep: Arc<dyn core::any::Any + Send + Sync> = match self {
            Self::Native(s) => Arc::new(Arc::downgrade(s)),
            Self::Wire(s) => s.clone(),
            Self::Local(s) => s.clone(),
        };
        Ok(trames_shared::HostFd::retained(self.fd()?, keep))
    }
}
impl Socket {
    /// Existing native edge observers and packet-stack timer for one retained
    /// operation. Drain old edges before the deciding retry; no service thread.
    pub fn wait_interests(&self) -> (Vec<WaitSource>, Option<Duration>) {
        let _operation = self.operation.read_recursive();
        let (mut native, fabric) = match &self.backend {
            SocketBackend::Native(s) => (vec![s.clone()], None),
            SocketBackend::Hybrid(s) => {
                let (native, fabric) = s.waiters(5);
                (native.into_iter().map(|(s, _)| s).collect(), fabric)
            }
            SocketBackend::Virtual(s) => (Vec::new(), Some(s.fabric())),
            SocketBackend::Packet(_) | SocketBackend::Netlink(_) => (Vec::new(), None),
        };
        let delay = fabric.as_ref().map(|f| f.next_wait());
        let external = fabric.as_ref().and_then(|f| f.external_waiter());
        let dns = fabric.as_ref().and_then(Fabric::dns_wait);
        if let Some(fabric) = fabric {
            native.extend(fabric.native_waiters().into_iter().map(|(s, _)| s));
        }
        let mut sources: Vec<_> = native
            .into_iter()
            .flat_map(|socket| socket.wait_interests())
            .collect();
        if let Some(link) = external {
            match link {
                LinkWait::Local(s) => sources.push(WaitSource::Local(s)),
                LinkWait::Wire(w) => sources.extend(w.sources().into_iter().map(WaitSource::Wire)),
            }
        }
        if let Some((queue, _)) = dns {
            sources.push(WaitSource::Local(queue));
        }
        (sources, delay)
    }
    /// Subscribe before the deciding retry. Local queues and wire events
    /// belong to the same wait but only native observers need descriptors.
    pub fn subscribe_sources(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
        subscriptions: &mut Vec<trames_shared::IoSubscription>,
    ) -> io::Result<(Vec<trames_platform::fd::OwnedFd>, Option<Duration>)> {
        let (sources, delay) = self.wait_interests();
        let mut fds = Vec::new();
        for source in sources {
            if let Some(local) = source.local() {
                subscriptions.push(local.subscribe(signal));
            } else {
                source.drain();
                fds.push(source.fd()?);
            }
        }
        Ok((fds, delay))
    }
    pub fn wait_sources(
        &self,
    ) -> trames_shared::io::Result<(Vec<trames_platform::fd::OwnedFd>, Option<Duration>)> {
        let (sources, delay) = self.wait_interests();
        let fds = sources
            .into_iter()
            .map(|source| {
                source.drain();
                source.fd()
            })
            .collect::<trames_shared::io::Result<Vec<_>>>()?;
        Ok((fds, delay))
    }
}
pub fn wait(sockets: &[(Arc<Socket>, u16)], timeout: Duration) -> Result<()> {
    wait_with_fds(sockets, &[], timeout)
}
/// Wait on native resources and network transports in the same idle executor.
pub fn wait_with_fds(
    sockets: &[(Arc<Socket>, u16)],
    fds: &[trames_platform::fd::BorrowedFd<'_>],
    timeout: Duration,
) -> Result<()> {
    let mut native = Vec::new();
    let mut fabrics: Vec<Fabric> = Vec::new();
    for (s, events) in sockets {
        match &s.backend {
            SocketBackend::Hybrid(s) => {
                let (n, f) = s.waiters(*events);
                if let Some(n) = n {
                    native.push(n);
                }
                if let Some(f) = f {
                    if !fabrics.iter().any(|other| other.same(&f)) {
                        fabrics.push(f);
                    }
                }
            }
            SocketBackend::Packet(_) | SocketBackend::Netlink(_) => {}
            SocketBackend::Native(s) => native.push((s.clone(), *events)),
            SocketBackend::Virtual(s) => {
                let f = s.fabric();
                if !fabrics.iter().any(|other| other.same(&f)) {
                    fabrics.push(f);
                }
            }
        }
    }
    let mut duration = timeout;
    for f in &fabrics {
        f.tick();
        duration = duration.min(f.next_wait());
        native.extend(f.native_waiters());
    }
    use trames_platform::fd::AsFd;
    let links: Vec<_> = fabrics
        .iter()
        .flat_map(|f| {
            f.external_waiter()
                .into_iter()
                .chain(f.dns_wait().map(|(q, _)| LinkWait::Local(q)))
        })
        .collect();
    let mut fds = fds.to_vec();
    #[cfg(windows)]
    let mut link_fds = Vec::new();
    for link in &links {
        match link {
            LinkWait::Local(s) => fds.push(s.receiver().map_err(|_| NetError(5))?.as_fd()),
            #[cfg(unix)]
            LinkWait::Wire(w) => fds.push(w.as_fd()),
            #[cfg(windows)]
            LinkWait::Wire(w) => {
                for source in w.sources() {
                    link_fds.push(source.fd().map_err(|_| NetError(5))?);
                }
            }
        }
    }
    #[cfg(windows)]
    fds.extend(link_fds.iter().map(AsFd::as_fd));
    if native.is_empty() && fds.is_empty() {
        std::thread::sleep(duration);
    } else {
        native::wait_with_fds(&native, &fds, duration)?;
    }
    for f in &fabrics {
        f.tick();
    }
    Ok(())
}

impl Fabric {
    pub(crate) fn drain_native(&self) {
        for (socket, _) in self.native_waiters() {
            for source in socket.wait_interests() {
                source.drain();
            }
        }
    }
    pub(crate) fn native_sources(&self, sources: &mut Vec<ProtocolSource>) -> io::Result<()> {
        for (socket, _) in self.native_waiters() {
            for source in socket.wait_interests() {
                sources.push(source.protocol_source()?);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standalone_descriptor_resamples_once_and_receives_later_local_edges() {
        let signal = Arc::<LinkSignal>::default();
        signal.wake();
        let source = WaitSource::Local(signal.clone());
        let fd = source.fd().unwrap();
        assert!(test_wait::readable(&fd, 100) > 0);
        source.drain();
        let other = source.fd().unwrap();
        assert_eq!(test_wait::readable(&other, 0), 0);
        signal.wake();
        assert!(test_wait::readable(&fd, 100) > 0);
        source.drain();
        assert_eq!(test_wait::readable(&other, 0), 0);
    }
}
