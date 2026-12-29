// SPDX-License-Identifier: GPL-3.0-or-later
//! Root guest sockets retain the BSD fast path. Only guest-owned routes and
//! bridge listeners use the shared packet stack; no host route is modified.
use super::*;
use crate::shared_state::{Cell, State as SharedState};
use core::net::IpAddr;
#[derive(Clone, Copy, PartialEq, Eq)]
enum Path {
    Idle,
    Native,
    Guest,
    Both,
}
impl Path {
    fn decode(value: u8) -> Self {
        match value {
            0 => Self::Idle,
            1 => Self::Native,
            2 => Self::Guest,
            _ => Self::Both,
        }
    }
}
impl crate::shared_state::Value for Path {
    type Storage = <u8 as crate::shared_state::Value>::Storage;
    fn storage(v: Self) -> Self::Storage {
        <u8 as crate::shared_state::Value>::storage(v as u8)
    }
    fn load(s: &Self::Storage) -> Self {
        Self::decode(<u8 as crate::shared_state::Value>::load(s))
    }
    fn store(s: &Self::Storage, v: Self) {
        <u8 as crate::shared_state::Value>::store(s, v as u8);
    }
    fn swap(s: &Self::Storage, v: Self) -> Self {
        Self::decode(<u8 as crate::shared_state::Value>::swap(s, v as u8))
    }
    fn update(s: &Self::Storage, mut f: impl FnMut(Self) -> Self) -> Self {
        Self::decode(<u8 as crate::shared_state::Value>::update(s, |v| {
            f(Self::decode(v)) as u8
        }))
    }
}
pub(super) struct Socket {
    network: native::Network,
    namespace: Arc<netlink::Namespace>,
    family: u32,
    kind: u32,
    protocol: u32,
    native: SharedState<Option<Arc<native::Socket>>>,
    guest: SharedState<Option<Arc<virtualnet::Socket>>>,
    uid: Cell<u32>,
    path: Cell<Path>,
    poll_revision: Cell<u64>,
    bound: trames_shared::Published<SocketAddr>,
    peer: Cell<Option<SocketAddr>>,
    listening: Cell<bool>,
    options: native::SavedOptions,
}
impl Socket {
    pub fn new(
        network: native::Network,
        namespace: Arc<netlink::Namespace>,
        family: u32,
        kind: u32,
        protocol: u32,
    ) -> Result<Arc<Self>> {
        let mut native = network.socket(family, kind, protocol)?;
        native.attach_policy(namespace.clone());
        Ok(Arc::new(Self {
            network,
            namespace,
            family,
            kind,
            protocol,
            native: SharedState::new(Some(native)),
            guest: SharedState::new(None),
            uid: Cell::new(0),
            path: Cell::new(Path::Idle),
            poll_revision: Cell::new(0),
            bound: trames_shared::Published::new(),
            peer: Cell::new(None),
            listening: Cell::new(false),
            options: Default::default(),
        }))
    }
    fn native(&self) -> Result<Arc<native::Socket>> {
        if let Some(s) = self.native.borrow().as_ref() {
            return Ok(s.clone());
        }
        let mut branch = self.native.borrow_mut();
        if let Some(s) = branch.as_ref() {
            return Ok(s.clone());
        }
        let mut s = self.network.socket(self.family, self.kind, self.protocol)?;
        s.attach_policy(self.namespace.clone());
        self.options
            .replay(|level, name, value| s.set_option_bytes(level, name, value))?;
        *branch = Some(s.clone());
        self.poll_revision
            .update(|revision| revision.wrapping_add(1));
        Ok(s)
    }
    pub fn uses_guest_transport(&self) -> bool {
        self.path.get() == Path::Guest
    }
    pub fn subscribe_tcp_ready(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<trames_shared::IoSubscription> {
        self.guest.borrow().clone()?.subscribe_tcp_ready(signal)
    }
    pub fn subscribe_udp_readable(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Option<trames_shared::IoSubscription> {
        self.guest.borrow().clone()?.subscribe_udp_readable(signal)
    }

    pub fn set_owner_uid(&self, uid: u32) {
        let guest = self.guest.borrow();
        self.uid.set(uid);
        if let Some(socket) = guest.as_ref() {
            socket.set_owner_uid(uid);
        }
    }
    pub(super) fn active_guest(&self) -> Option<Arc<virtualnet::Socket>> {
        if self.path.get() == Path::Guest {
            self.guest.borrow().clone()
        } else {
            None
        }
    }
    fn guest(&self) -> Result<Arc<virtualnet::Socket>> {
        if let Some(s) = self.guest.borrow().as_ref() {
            return Ok(s.clone());
        }
        let stack = self.namespace.root_stack()?;
        let mut branch = self.guest.borrow_mut();
        if let Some(s) = branch.as_ref() {
            return Ok(s.clone());
        }
        let s = stack.socket(self.family, self.kind, self.protocol)?;
        s.set_owner_uid(self.uid.get());
        self.options
            .replay(|level, name, value| s.set_option_bytes(level, name, value))?;
        if let Some(&bound) = self.bound.get() {
            s.bind(bound)?;
        }
        *branch = Some(s.clone());
        Ok(s)
    }
    fn remember_native_binding(&self, native: &native::Socket) {
        if self.kind == 2 && self.bound.get().is_none() {
            if let Ok(a) = native.local_addr() {
                if a.port() != 0 {
                    let _ = self.bound.set(SocketAddr::new(
                        if self.family == 2 {
                            core::net::Ipv4Addr::UNSPECIFIED.into()
                        } else {
                            core::net::Ipv6Addr::UNSPECIFIED.into()
                        },
                        a.port(),
                    ));
                }
            }
        }
    }
    fn redirect(&self, peer: SocketAddr) -> bool {
        if !matches!(self.kind, 1 | 2) {
            return false;
        }
        let graph = self.namespace.graph.read().unwrap();
        if !graph
            .firewall(self.namespace.id())
            .read()
            .unwrap()
            .active(3)
        {
            return false;
        }
        let peer = trames_kernel_net::transport::unmapped(peer);
        let mark = self
            .native
            .borrow()
            .as_ref()
            .map_or(0, |socket| socket.mark.get());
        let Ok((mut source, _, _)) = graph.source_for(
            self.namespace.id(),
            peer.ip(),
            crate::netdev::RouteContext {
                mark,
                ..Default::default()
            },
        ) else {
            return false;
        };
        let bound = self
            .bound
            .get()
            .copied()
            .or_else(|| {
                self.native
                    .borrow()
                    .as_ref()
                    .and_then(|s| s.local_addr().ok())
            })
            .filter(|a| a.port() != 0);
        if let Some(a) = bound.filter(|a| !a.ip().is_unspecified()) {
            source = a.ip();
        }
        let mut p = crate::conntrack::message(
            SocketAddr::new(source, bound.map_or(0, |a| a.port())),
            peer,
            if self.kind == 1 { 6 } else { 17 },
            2,
            &[],
        );
        graph.output_redirect(self.namespace.id(), &mut p, bound.is_some(), mark)
    }
    fn internal(&self, address: IpAddr) -> bool {
        let address = match address {
            IpAddr::V6(v) => v.to_ipv4_mapped().map_or(address, IpAddr::V4),
            _ => address,
        };
        if address.is_loopback() {
            return false;
        }
        let graph = self.namespace.graph.read().unwrap();
        if graph.devices(self.namespace.id()).iter().any(|d| {
            matches!(
                d.kind,
                DeviceKind::Bridge | DeviceKind::Veth { .. } | DeviceKind::Tun
            ) && d.addresses.iter().any(|a| a.ip == address)
        }) {
            return true;
        }
        graph
            .source(self.namespace.id(), address)
            .ok()
            .and_then(|(_, index, _)| graph.device(self.namespace.id(), index).ok())
            .is_some_and(|d| {
                matches!(
                    d.kind,
                    DeviceKind::Bridge | DeviceKind::Veth { .. } | DeviceKind::Tun
                )
            })
    }
    pub fn quiescent_tcp(&self) -> bool {
        (self.idle_tcp() || self.path.get() == Path::Native)
            && self
                .native
                .borrow()
                .as_ref()
                .is_some_and(|s| s.quiescent_tcp())
    }
    pub fn idle_tcp(&self) -> bool {
        matches!(self.path.get(), Path::Idle | Path::Native)
            && !self.listening.get()
            && self.peer.get().is_none()
            && self.guest.borrow().is_none()
            && self.native.borrow().as_ref().is_some_and(|s| s.idle_tcp())
    }
    pub fn direct_control(&self) -> Option<DirectControl> {
        if !matches!(self.path.get(), Path::Idle | Path::Native) {
            return None;
        }
        let mut control = self.native.borrow().as_ref()?.direct_control()?;
        control.options = Some(self.options.clone());
        Some(control)
    }
    pub fn direct_tcp(&self) -> Option<DirectTcp> {
        if self.path.get() != Path::Native {
            return None;
        }
        self.native.try_borrow()?.as_ref()?.direct_tcp()
    }
    pub fn poll_epoch(&self) -> Option<[u64; 2]> {
        let mut epoch = if self.path.get() != Path::Guest {
            self.native().ok()?.poll_epoch()?
        } else {
            [0; 2]
        };
        if let Some(g) = self.guest.borrow().as_ref() {
            let e = g.poll_epoch();
            for i in 0..2 {
                epoch[i] = epoch[i].wrapping_add(e[i]);
            }
        }
        Some(epoch)
    }
    pub fn info(&self) -> SocketInfo {
        if self.path.get() == Path::Guest {
            return self.guest.borrow().as_ref().unwrap().info();
        }
        let mut info = self
            .native
            .borrow()
            .as_ref()
            .map(|s| s.info())
            .unwrap_or(SocketInfo {
                namespace_id: 0,
                family: self.family,
                kind: self.kind,
                protocol: match (self.kind, self.protocol) {
                    (1, _) => 6,
                    (2, 0 | 17) => 17,
                    (_, protocol) => protocol,
                },
                state: 7,
                local: None,
                peer: None,
                tx_queue: None,
                rx_queue: None,
            });
        if self.path.get() == Path::Both {
            if let Some(s) = self.guest.borrow().as_ref() {
                let g = s.info();
                info.tx_queue = info.tx_queue.zip(g.tx_queue).map(|(a, b)| a + b);
                info.rx_queue = info.rx_queue.zip(g.rx_queue).map(|(a, b)| a + b);
            }
        }
        info
    }
    pub fn address_size(&self) -> usize {
        if self.family == 2 {
            16
        } else {
            28
        }
    }
    pub fn bind(&self, address: SocketAddr) -> Result<()> {
        if self.bound.get().is_some() {
            return Err(NetError(22));
        }
        if self.internal(address.ip()) {
            let guest = self.guest()?;
            guest.bind(address)?;
            let _ = self.bound.set(guest.local_addr()?);
            self.path.set(Path::Guest);
            return Ok(());
        }
        #[cfg(windows)]
        if address.ip().is_unspecified() && address.port() != 0 && matches!(self.kind, 1 | 2) {
            // Reserve the guest's exact logical binding before touching WinSock.
            // A guest overlap must report EADDRINUSE even when Windows excludes
            // this same port from host binds. Roll back the actual guest branch
            // if the independent host bind fails; its option log remains owned.
            let native = self.native()?;
            self.guest()?.bind(address)?;
            if let Err(error) = native.bind(address) {
                self.guest.borrow_mut().take();
                self.poll_revision
                    .update(|revision| revision.wrapping_add(1));
                return Err(error);
            }
            let _ = self.bound.set(native.local_addr()?);
            self.path.set(Path::Both);
            return Ok(());
        }
        let native = self.native()?;
        native.bind(address)?;
        let actual = native.local_addr()?;
        if address.ip().is_unspecified() && matches!(self.kind, 1 | 2) {
            if let Err(error) = self.guest().and_then(|guest| guest.bind(actual)) {
                // Failed bind must leave the socket unbound, including its BSD
                // half. No guest/native poll waiter survives this syscall.
                drop(native);
                self.native.borrow_mut().take();
                self.poll_revision
                    .update(|revision| revision.wrapping_add(1));
                self.guest.borrow_mut().take();
                let _ = self.native();
                return Err(error);
            }
            self.path.set(Path::Both);
        } else {
            self.path.set(Path::Native);
        }
        let _ = self.bound.set(actual);
        Ok(())
    }
    pub fn listen(&self, backlog: u32) -> Result<()> {
        match self.path.get() {
            Path::Guest => self.guest()?.listen(backlog)?,
            Path::Both => {
                let guest = self.guest()?;
                guest.preflight_listen(backlog)?;
                // Validate the original guest endpoint before committing its
                // paired BSD listener.
                self.native()?.listen(backlog)?;
                guest.listen(backlog)?;
            }
            _ => self.native()?.listen(backlog)?,
        }
        self.listening.set(true);
        Ok(())
    }
    pub fn accept(&self) -> Result<(super::SocketBackend, SocketAddr)> {
        if !self.listening.get() {
            return Err(NetError(22));
        }
        if matches!(self.path.get(), Path::Guest | Path::Both) {
            match self.guest()?.accept() {
                Ok((s, p)) => return Ok((super::SocketBackend::Virtual(s), p)),
                Err(NetError(11)) if self.path.get() == Path::Both => {}
                Err(e) => return Err(e),
            }
        }
        let (s, p) = self.native()?.accept()?;
        Ok((super::SocketBackend::Native(s), p))
    }
    pub fn connect(&self, address: SocketAddr) -> Result<()> {
        if self.listening.get() {
            return Err(NetError(22));
        }
        let guest = if self.kind == 1 && self.peer.get().is_some() {
            self.path.get() == Path::Guest
        } else {
            self.internal(address.ip()) || self.redirect(address) || self.path.get() == Path::Guest
        };
        self.peer.set(Some(address));
        if guest {
            let s = self.guest()?;
            self.path.set(Path::Guest);
            s.connect(address)
        } else {
            self.path.set(Path::Native);
            let native = self.native()?;
            let result = native.connect(address);
            if result.is_ok() {
                self.remember_native_binding(&native);
            }
            result
        }
    }
    pub fn connect_complete(&self) -> Result<bool> {
        if self.path.get() == Path::Guest {
            self.guest()?.connect_complete()
        } else {
            self.native()?.connect_complete()
        }
    }
    pub fn resume_connect(&self) -> Result<bool> {
        if self.path.get() == Path::Guest {
            self.guest()?.resume_connect()
        } else {
            self.native()?.resume_connect()
        }
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        if self.path.get() == Path::Guest {
            self.guest()?.local_addr()
        } else {
            self.native()?.local_addr()
        }
    }
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        if self.path.get() == Path::Guest {
            self.guest()?.peer_addr()
        } else {
            self.native()?.peer_addr()
        }
    }
    pub fn shutdown(&self, how: u32) -> Result<()> {
        if self.path.get() == Path::Guest {
            self.guest()?.shutdown(how)
        } else {
            self.native()?.shutdown(how)
        }
    }
    pub(super) fn can_use_fabric(&self) -> bool {
        self.kind != 1 || matches!(self.path.get(), Path::Guest | Path::Both)
    }
    // The first datagram may publish both a real and a virtual port.
    // Only that transition needs the original socket's exclusive turn.
    // Once published the logical binding is retained until final close.
    pub(super) fn may_bind(&self) -> bool {
        self.kind == 2 && self.bound.get().is_none() && self.path.get() != Path::Guest
    }
    pub fn send(&self, bytes: &[u8], flags: u32, address: Option<SocketAddr>) -> Result<usize> {
        self.send_control(bytes, flags, address, Default::default())
    }
    pub fn send_control(
        &self,
        bytes: &[u8],
        flags: u32,
        address: Option<SocketAddr>,
        info: crate::DatagramControl,
    ) -> Result<usize> {
        if self.kind != 1
            && self.path.get() != Path::Guest
            && address
                .or(self.peer.get())
                .is_some_and(|a| self.internal(a.ip()) || self.redirect(a))
        {
            let s = self.guest()?;
            if self.kind == 3 {
                self.path.set(Path::Guest);
                return s.send_control(bytes, flags, address.or(self.peer.get()), info);
            }
            if self.bound.get().is_none() {
                let wildcard = SocketAddr::new(
                    if self.family == 2 {
                        core::net::Ipv4Addr::UNSPECIFIED.into()
                    } else {
                        core::net::Ipv6Addr::UNSPECIFIED.into()
                    },
                    0,
                );
                self.bind(wildcard)?;
            }
            self.path.set(Path::Both);
            return s.send_control(bytes, flags, address.or(self.peer.get()), info);
        }
        if self.path.get() == Path::Guest {
            self.guest()?.send_control(bytes, flags, address, info)
        } else {
            let native = self.native()?;
            let result = if info != Default::default() {
                native.send_datagram(bytes, flags, address, info)
            } else {
                native.send(bytes, flags, address)
            };
            if result.is_ok() {
                self.remember_native_binding(&native);
            }
            result
        }
    }
    pub fn recv(&self, count: usize, flags: u32) -> Result<Received> {
        if self.path.get() == Path::Guest {
            return self.guest()?.recv(count, flags);
        }
        if self.path.get() == Path::Both {
            let guest = self.guest()?;
            // A UDP sendto override does not change a connected socket's peer.
            for _ in 0..16 {
                match guest.recv(count, flags) {
                    Ok(r)
                        if self.kind == 2
                            && self.peer.get().is_some_and(|peer| r.address != Some(peer)) =>
                    {
                        if flags & MSG_PEEK != 0 {
                            let _ = guest.recv(count, flags & !MSG_PEEK);
                        }
                        continue;
                    }
                    Ok(r) => return Ok(r),
                    Err(NetError(11)) if self.path.get() == Path::Both => break,
                    Err(e) => return Err(e),
                }
            }
        }
        self.native()?.recv(count, flags)
    }
    pub fn poll(&self, events: u16) -> Result<u16> {
        let mut out = 0;
        if self.path.get() != Path::Guest {
            out |= self.native()?.poll(events)?;
        }
        if matches!(self.path.get(), Path::Guest | Path::Both) {
            out |= self.guest()?.poll(events)?;
        }
        Ok(out)
    }
    pub(crate) fn sample_poll(&self, events: u16, drive: bool) -> Result<(u16, [u64; 2])> {
        let path = self.path.get();
        if path == Path::Guest {
            return self.guest()?.sample_poll(events, drive);
        }
        let native = self.native()?;
        let ready = native.poll(events)?;
        let (other, guest) = if path == Path::Both {
            self.guest()?.sample_poll(events, drive)?
        } else {
            (
                0,
                self.guest
                    .borrow()
                    .as_ref()
                    .map_or([0; 2], |g| g.poll_epoch()),
            )
        };
        let epoch = native.poll_epoch().map_or([0; 2], |e| {
            [e[0].wrapping_add(guest[0]), e[1].wrapping_add(guest[1])]
        });
        Ok((ready | other, epoch))
    }
    pub fn multicast_filter(&self, level: u32, name: u32, query: &[u8]) -> Result<Vec<u8>> {
        if self.path.get() != Path::Guest {
            return Err(NetError(92));
        }
        self.guest()?.multicast_filter(level, name, query)
    }
    pub fn set_option_bytes(&self, level: u32, name: u32, value: &[u8]) -> Result<()> {
        let path = self.path.get();
        // Membership operations are state changes on this link. They
        // cannot be replayed as scalar options on a different backend.
        if matches!((level, name), (0, 35..=48) | (41, 20 | 21 | 42..=48)) {
            if path != Path::Guest {
                return Err(NetError(92));
            }
            return self.guest()?.set_option_bytes(level, name, value);
        }
        // These controls belong to the guest network stack. A wildcard socket
        // also owns a BSD listener, so reject before changing either half.
        if path == Path::Both
            && ((level == 6 && matches!(name, 2 | 3 | 7..=10 | 12 | 13 | 18 | 36))
                || matches!(
                    (level, name),
                    (0, 10 | 11 | 32..=36 | 49)
                        | (41, 17..=21 | 25 | 29)
                        | (1, 32 | 33 | 47)
                        | (17, 1 | 103 | 104)
                ))
        {
            return Err(NetError(92));
        }
        // Creating either branch replays these options. Resolve both before
        // acquiring the option writer, including a lazy wildcard listener.
        let guest = matches!(path, Path::Guest | Path::Both)
            .then(|| self.guest())
            .transpose()?;
        let native = (path != Path::Guest).then(|| self.native()).transpose()?;
        self.options.update(level, name, value, || {
            if let Some(socket) = guest {
                socket.set_option_bytes(level, name, value)?;
            }
            if let Some(socket) = native {
                socket.set_option_bytes(level, name, value)?;
            }
            Ok(())
        })
    }
    pub fn set_option(&self, level: u32, name: u32, value: i32) -> Result<()> {
        self.set_option_bytes(level, name, &value.to_le_bytes())
    }
    pub fn set_bound_device(&self, value: &[u8], can_rebind: bool) -> Result<()> {
        if self.path.get() == Path::Guest {
            return self.guest()?.bind_device(value, can_rebind);
        }
        Err(NetError(92))
    }
    pub fn bound_device_name(&self) -> Result<Vec<u8>> {
        if self.path.get() == Path::Guest {
            self.guest()?.bound_device_name()
        } else {
            Err(NetError(92))
        }
    }
    pub fn congestion_name(&self) -> Result<[u8; 16]> {
        if self.path.get() == Path::Guest {
            self.guest()?.congestion_name()
        } else {
            Err(NetError(92))
        }
    }
    pub fn linger(&self) -> Result<[u8; 8]> {
        if self.path.get() == Path::Guest {
            self.guest()?.linger()
        } else {
            self.native()?.linger()
        }
    }
    pub fn last_packet_ns(&self) -> Result<u64> {
        if self.path.get() == Path::Native {
            return Err(NetError(25));
        }
        self.guest
            .borrow()
            .as_ref()
            .ok_or(NetError(2))?
            .last_packet_ns()
    }
    pub fn datagram_readable_bytes(&self) -> Result<usize> {
        match self.path.get() {
            Path::Guest => return Ok(self.guest()?.next_datagram_len(None)?.unwrap_or(0)),
            Path::Both => {
                if let Some(len) = self.guest()?.next_datagram_len(self.peer.get())? {
                    return Ok(len);
                }
            }
            _ => {}
        }
        self.native()?.datagram_readable_bytes()
    }
    pub fn at_mark(&self) -> Result<bool> {
        if self.path.get() == Path::Guest {
            self.guest()?.at_mark()
        } else {
            self.native()?.at_mark()
        }
    }
    pub fn tcp_readable_bytes(&self) -> Result<usize> {
        if self.path.get() == Path::Guest {
            self.guest()?.tcp_readable_bytes()
        } else {
            self.native()?.tcp_readable_bytes()
        }
    }
    pub fn icmp6_filter(&self) -> Result<[u8; 32]> {
        if self.path.get() == Path::Guest {
            self.guest()?.icmp6_filter()
        } else {
            self.native()?.icmp6_filter()
        }
    }
    pub fn max_pacing_rate(&self) -> Result<u64> {
        if self.path.get() == Path::Guest {
            self.guest()?.max_pacing_rate()
        } else {
            Err(NetError(92))
        }
    }
    pub fn tcp_info(&self) -> Result<[u8; 104]> {
        if self.path.get() == Path::Guest {
            self.guest()?.tcp_info()
        } else {
            self.native()?.tcp_info()
        }
    }
    pub fn get_option(&self, level: u32, name: u32) -> Result<i32> {
        if self.path.get() == Path::Guest {
            self.guest()?.get_option(level, name)
        } else {
            self.native()?.get_option(level, name)
        }
    }
    pub fn ancillary_hop(&self) -> Option<(u32, u32, u8)> {
        if self.path.get() == Path::Guest {
            self.guest.borrow().as_ref().and_then(|s| s.ancillary_hop())
        } else {
            self.native
                .borrow()
                .as_ref()
                .and_then(|s| s.ancillary_hop())
        }
    }
    pub(super) fn wait_revision(&self) -> u64 {
        let dns = self
            .native
            .borrow()
            .as_ref()
            .map_or(0, |socket| socket.wait_revision());
        // The native DNS map has only the two fixed resolver aliases. Publish
        // its lazy event-source admission through the existing change channel.
        (self.poll_revision.get() << 4) | ((self.path.get() as u64) << 2) | dns
    }
    pub fn waiters(&self, events: u16) -> (Option<(Arc<native::Socket>, u16)>, Option<Fabric>) {
        let native = (self.path.get() != Path::Guest)
            .then(|| self.native.borrow().as_ref().map(|s| (s.clone(), events)))
            .flatten();
        let fabric = matches!(self.path.get(), Path::Guest | Path::Both)
            .then(|| self.guest.borrow().as_ref().map(|s| s.fabric()))
            .flatten();
        (native, fabric)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_wait_identity_does_not_keep_replaced_native_endpoint_or_binding_alive() {
        let root = Network::new(NetworkMode::Full);
        let socket = root.socket(2, 2, 0).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let SocketBackend::Hybrid(hybrid) = &socket.backend else {
            unreachable!()
        };
        let (sources, _) = socket.wait_interests();
        assert_eq!(sources.len(), 1);
        let old_identity = sources[0].identity();
        let observer = sources[0].open().unwrap();
        let duplicate = observer.try_clone().unwrap();
        drop(sources);
        drop(hybrid.native.borrow_mut().take().unwrap());
        // Waiting on an old event queue must not delay the actual UDP close.
        // The weak allocation lease still prevents identity reuse meanwhile.
        let rebound = std::net::UdpSocket::bind(address).unwrap();
        let replacement = hybrid.native().unwrap();
        let (fresh, _) = socket.wait_interests();
        assert_eq!(fresh.len(), 1);
        assert_ne!(fresh[0].identity(), old_identity);
        assert_eq!(fresh[0].identity(), Arc::as_ptr(&replacement) as usize);
        assert!(fresh[0].open().is_ok());
        drop((observer, duplicate, rebound));
    }
    #[test]
    fn direct_tcp_option_updates_are_replayed_to_the_real_guest_branch() {
        let root = Network::new(NetworkMode::Full);
        let socket = root.socket(2, 1, 0).unwrap();
        let SocketBackend::Hybrid(hybrid) = &socket.backend else {
            unreachable!()
        };
        let control = socket.direct_control().unwrap();
        std::thread::spawn(move || control.set_option_bytes(6, 1, &1i32.to_le_bytes()).unwrap())
            .join()
            .unwrap();
        assert_eq!(socket.get_option(6, 1), Ok(1));
        // Exercise the actual lazy branch creation/replay used by routing.
        let control = socket.direct_control().unwrap();
        assert!(control.supports_operation(208, 0, 1));
        assert!(control.supports_operation(209, 0, 1));
        control
            .set_option_bytes(0, 1, &187i32.to_le_bytes())
            .unwrap();
        assert_eq!(control.get_option(0, 1), Ok(184));
        #[cfg(unix)]
        {
            assert!(control.supports_operation(208, 1, 15));
            assert!(control.supports_operation(209, 1, 15));
            control
                .set_option_bytes(1, 15, &1i32.to_le_bytes())
                .unwrap();
            assert_eq!(control.get_option(1, 15), Ok(1));
        }
        #[cfg(windows)]
        {
            assert!(!control.supports_operation(208, 1, 15));
            assert!(!control.supports_operation(209, 1, 15));
            assert_eq!(
                control.set_option_bytes(1, 15, &1i32.to_le_bytes()),
                Err(NetError(92))
            );
        }
        let guest = hybrid.guest().unwrap();
        assert_eq!(guest.get_option(6, 1), Ok(1));
        assert_eq!(guest.get_option(0, 1), Ok(184));
        #[cfg(unix)]
        assert_eq!(guest.get_option(1, 15), Ok(1));
        hybrid.path.set(Path::Guest);
        assert!(socket.direct_control().is_none());
        assert_eq!(socket.get_option(6, 1), Ok(1));
        assert_eq!(socket.get_option(0, 1), Ok(184));
        #[cfg(windows)]
        {
            // The rejected native operation was not replayed as a success.
            assert_eq!(socket.get_option(1, 15), Ok(0));
            socket.set_option(1, 15, 1).unwrap();
        }
        assert_eq!(socket.get_option(1, 15), Ok(1));
    }

    #[test]
    fn missing_native_descriptor_cannot_bypass_guest_low_port_authorization() {
        let root = Network::new(NetworkMode::Full);
        let socket = root.socket(2, 1, 0).unwrap();
        let super::super::SocketBackend::Hybrid(hybrid) = &socket.backend else {
            unreachable!()
        };
        hybrid.native.borrow_mut().take();
        assert_eq!(socket.info().unwrap().protocol, 6);
        assert_eq!(
            socket.bind_authorized(&encode_address("127.0.0.1:80".parse().unwrap()), false),
            Err(NetError(13))
        );
    }
}
