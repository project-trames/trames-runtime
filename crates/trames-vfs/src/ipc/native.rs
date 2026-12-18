// SPDX-License-Identifier: GPL-3.0-or-later
//! Event-driven shared adapters between guest AF_UNIX and native services.
//! Native threads receive only bytes, owned host FDs and host resource leases.
use super::*;
use trames_shared::{collections::CatalogMap, io, io::Read, io::Write, state::Catalog, SharedFile};
use trames_shared::{MAX_BYTES_OUT, MAX_FDS_OUT};
#[cfg(not(target_os = "none"))]
mod hosted;
#[cfg(not(target_os = "none"))]
use hosted::*;
#[cfg(target_os = "none")]
pub mod resident;
#[cfg(target_os = "none")]
use resident::*;

enum Imported {
    File(SharedFile),
    Pipe(NativePipe),
}
struct Outgoing {
    bytes: Vec<u8>,
    fds: Vec<Right>,
    done: usize,
    #[cfg(not(target_os = "none"))]
    leases: Vec<trames_shared::ExportLease>,
    registered: bool,
    resource: Option<SendWait>,
}
struct SendWait {
    wait: Arc<dyn trames_shared::ResourceWait>,
    _subscriptions: Vec<IoSubscription>,
}
impl Outgoing {
    // The AF_UNIX receive has already consumed this packet. A shared-file
    // pin or resize can suspend before the device accepts its first byte.
    // This wait belongs to the bridge, never the syscall that woke it.
    fn advance(
        &mut self,
        signal: &Arc<IoSignal>,
        send: impl FnOnce(&[u8], &[Right]) -> io::Result<usize>,
    ) -> Result<bool> {
        if self.resource.as_ref().is_some_and(|r| !r.wait.ready()) {
            return Ok(false);
        }
        self.resource = None;
        match send(&self.bytes[self.done..], &self.fds) {
            Ok(0) => Err(Errno(32)),
            Ok(count) if count <= self.bytes.len() - self.done => {
                self.done += count;
                self.fds.clear();
                Ok(true)
            }
            Ok(_) => Err(Errno(5)),
            Err(error) => {
                if let Some(pending) = trames_shared::ResourcePending::detail(&error) {
                    // Resource progress is not stream progress. The adapter
                    // owns any prepared grants until send or cancellation.
                    let wait = pending.wait.clone();
                    let subscriptions = wait.subscribe(signal);
                    self.resource = Some(SendWait {
                        wait: wait.clone(),
                        _subscriptions: subscriptions,
                    });
                    // A release may have raced the subscription. The bridge
                    // owns its continuation through the deciding recheck.
                    if wait.ready() {
                        signal.notify();
                    }
                    Ok(false)
                } else if error.kind() == io::ErrorKind::WouldBlock {
                    Ok(false)
                } else {
                    Err(io_errno(error))
                }
            }
        }
    }
    fn wants_write(&self) -> bool {
        self.registered && self.resource.is_none()
    }
}
struct Incoming {
    bytes: Vec<u8>,
    rights: SharedRights,
    done: usize,
}
struct Connection {
    local: Arc<LocalResource>,
    native: NativeSocket,
    #[cfg(not(target_os = "none"))]
    token: u64,
    owner: (u32, u32),
    outgoing: Option<Outgoing>,
    incoming: Option<Incoming>,
    #[cfg(not(target_os = "none"))]
    command_wait: Option<IoSubscription>,
    #[cfg(not(target_os = "none"))]
    exports: Vec<(trames_shared::ExportLease, IoSubscription)>,
    relays: Vec<PipeRelay>,
    read: Interest,
    write: Interest,
}
// Releasing a pipe reservation can wake the bridge itself. Once the
// native descriptor stalls, only an event for this descriptor can authorize
// another host attempt. Ordinary guest notifications still detect last close.
struct RelayWake {
    parent: Arc<IoSignal>,
    native: Arc<IoSignal>,
}
impl RelayWake {
    fn new(parent: &Arc<IoSignal>) -> Arc<Self> {
        Arc::new_cyclic(|me: &alloc::sync::Weak<Self>| Self {
            parent: parent.clone(),
            native: IoSignal::new(0, me.clone()),
        })
    }
}
impl IoWake for RelayWake {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.parent.notify();
    }
}
// Endpoint ownership is shared; inode metadata remains an owner projection.
// Keeping that anchor preserves the original unlink/inotify/node lifetime.
struct PipeRelay<H = NativePipe> {
    host: H,
    wake: Option<Arc<RelayWake>>,
    waiting_host: bool,
    guest: Arc<PipeEndpoint>,
    _metadata: Option<NodeRef>,
    to_native: bool,
    interest: Interest,
    subscription: Option<IoSubscription>,
}
impl<H: Read + Write> PipeRelay<H> {
    fn new(host: H, pipe: Pipe, to_native: bool, metadata: Option<NodeRef>) -> Self {
        Self {
            host,
            wake: None,
            waiting_host: false,
            guest: PipeEndpoint::anonymous(pipe.data, to_native, !to_native),
            _metadata: metadata,
            to_native,
            interest: Interest::default(),
            subscription: None,
        }
    }
    fn pump(&mut self) -> bool {
        use crate::stream_transfer::{ReadLease, WriteLease};
        const LIMIT: usize = 16384;
        if let Some(wake) = &self.wake {
            if self.waiting_host && !wake.native.ready() {
                let pipe = self.guest.data.lock().unwrap();
                return if self.to_native {
                    !pipe.eof()
                } else {
                    pipe.readers != 0
                };
            }
            wake.native.reset();
        }
        self.waiting_host = false;
        let pipe = self.guest.data.clone();
        if self.to_native {
            let (lease, bytes) = match ReadLease::take(pipe, LIMIT) {
                Ok(pair) => pair,
                Err(Errno(11)) => return true,
                Err(_) => return false,
            };
            if bytes.is_empty() {
                return false;
            }
            // The original prefix stays reserved, but no pipe guard enters
            // host I/O. A short write commits only its accepted prefix.
            match self.host.write(&bytes) {
                Ok(n) if n != 0 && n <= bytes.len() => {
                    lease.commit(n);
                    return true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                _ => return false,
            }
        } else {
            let mut lease = match WriteLease::take(pipe, LIMIT) {
                Ok(lease) => lease,
                Err(Errno(11)) => return true,
                Err(_) => return false,
            };
            let mut bytes = vec![0; lease.count];
            match self.host.read(&mut bytes) {
                Ok(n) if n != 0 && n <= bytes.len() => return lease.commit(&bytes[..n]).is_ok(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                _ => return false,
            }
        };
        self.waiting_host = true;
        true
    }
}
struct Binding {
    path: Vec<u8>,
    local: Arc<LocalResource>,
    xwm: bool,
    _subscription: IoSubscription,
}
#[derive(Clone, Default)]
struct Registry {
    bindings: Vec<Arc<Binding>>,
    // The entry pins its original connected channel. This identity is
    // kernel-local and cannot be supplied or reused by the display peer.
    connections: CatalogMap<usize, Arc<Bridge>>,
}
fn channel_key(local: &LocalResource) -> usize {
    Arc::as_ptr(&local.channel.borrow()).addr()
}
/// Only registry membership is shared across connections. Transport progress,
/// partial messages and resource destruction belong to the connection itself.
pub(crate) struct Services {
    me: alloc::sync::Weak<Services>,
    server: Server,
    importer: Importer,
    log: Arc<kernel_log::KernelLog>,
    #[cfg(unix)]
    events: Arc<HostEvents>,
    #[cfg(windows)]
    events: std::sync::Mutex<(Arc<HostEvents>, bool)>,
    signal: Arc<IoSignal>,
    #[cfg(unix)]
    host_signal: Arc<IoSignal>,
    accepting: Slot<Option<()>>,
    registry: Catalog<Registry>,
    #[cfg(target_os = "none")]
    origin: trames_shared::time::Instant,
    #[cfg(unix)]
    executor: std::sync::Mutex<Option<(Arc<HostEvents>, HostSubscription)>>,
}
#[derive(Clone)]
struct Importer {
    fs: FsHandle,
    ids: Arc<descriptor_factory::OpenIds>,
}
struct Bridge {
    local: Arc<LocalResource>,
    token: u64,
    xwm: bool,
    services: alloc::sync::Weak<Services>,
    signal: Arc<IoSignal>,
    _guest: IoSubscription,
    state: Slot<Option<Box<Connection>>>,
}
fn io_errno(e: io::Error) -> Errno {
    match e.kind() {
        io::ErrorKind::WouldBlock => Errno(11),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => Errno(32),
        _ => storage::host_errno(e),
    }
}
impl SharedOpenDescription {
    fn pipe_description(id: u64, owner: (u32, u32), pipe: Pipe, write: bool) -> Arc<Self> {
        Arc::new(Self {
            _write_access: None,
            console: Default::default(),
            oom: None,
            sysctl_control: None,
            mount_file: None,
            runtime_file: None,
            socket: None,
            _disk_file: None,
            #[cfg(all(feature = "hostfs", unix))]
            host_file: None,
            native_image: None,
            mount_resource: trames_shared::Published::new(),
            mount_use: Default::default(),
            directory_mount: Default::default(),
            namespace_resource: None,
            landlock_denied: 0,
            link_credentials: None,
            file_authority: Default::default(),
            epoll_parents: Default::default(),
            socket_namespace: None,
            control: None,
            read_node: None,
            id,
            owner,
            kind: if write {
                FdKind::PipeWrite
            } else {
                FdKind::PipeRead
            },
            flags: (if write { 1 } else { 0 }).into(),
            file_position: Arc::default(),
            flock: trames_shared::Published::new(),
            ofd_records: Default::default(),
            pipe: Some(PipeEnd::new(pipe, !write, write, None)),
            pty: None,
            local: None,
            node: None,
            bridge: None,
            kernel_log: None,
            notification: None,
        })
    }
}
impl Services {
    fn new(vfs: &Vfs, server: Server) -> Result<Arc<Self>> {
        #[cfg(not(target_os = "none"))]
        let events = HostEvents::new().map_err(io_errno)?;
        Ok(Arc::new_cyclic(|me: &alloc::sync::Weak<Self>| Self {
            me: me.clone(),
            server,
            importer: Importer {
                fs: vfs.fs.clone(),
                ids: vfs.next_open.clone(),
            },
            log: vfs.kernel_log.clone(),
            #[cfg(unix)]
            events,
            #[cfg(windows)]
            events: std::sync::Mutex::new((events, false)),
            signal: IoSignal::new(0, me.clone()),
            #[cfg(unix)]
            host_signal: IoSignal::new(1, me.clone()),
            accepting: Slot::new(Some(())),
            registry: Catalog::default(),
            #[cfg(target_os = "none")]
            origin: trames_shared::time::Instant::now(),
            #[cfg(unix)]
            executor: std::sync::Mutex::default(),
        }))
    }
    fn accept(self: &Arc<Self>) {
        loop {
            if self.accepting.take().is_none() {
                return;
            }
            self.signal.reset();
            let bindings = self.registry.inspect(|r| r.bindings.clone());
            for binding in bindings {
                for local in binding.local.take_display_clients() {
                    let [pid, uid, gid] = local.peer_credentials();
                    let xwm = binding.xwm;
                    if let Ok((token, socket)) = connect(&self.server, [pid, uid, gid], xwm) {
                        let bridge = Bridge::publish(self, local, token, xwm, (uid, gid), socket);
                        bridge.drive();
                    }
                }
            }
            self.accepting.replace(Some(()));
            // A notification during accept is coalesced. A later one
            // either takes the permit or is observed here.
            if !self.signal.ready() {
                return;
            }
        }
    }
    fn publish(&self, bridge: &Arc<Bridge>) {
        let key = channel_key(&bridge.local);
        let old = self
            .registry
            .edit(|r| r.connections.insert(key, bridge.clone()));
        debug_assert!(old.is_none());
    }
    fn remove(&self, bridge: &Bridge) {
        let key = channel_key(&bridge.local);
        let retired = self.registry.edit(|r| {
            if r.connections
                .get(&key)
                .is_some_and(|b| core::ptr::eq(b.as_ref(), bridge))
            {
                r.connections.remove(&key)
            } else {
                None
            }
        });
        drop(retired);
    }
    #[cfg(not(target_os = "none"))]
    fn events(&self) -> Arc<HostEvents> {
        #[cfg(unix)]
        {
            self.events.clone()
        }
        #[cfg(windows)]
        {
            self.events.lock().unwrap().0.clone()
        }
    }
    fn dispatch(&self) {
        #[cfg(target_os = "none")]
        self.server.dispatch();
        #[cfg(windows)]
        {
            // The elected idle executor owns the attached IOCP wait. Before
            // attachment, explicit callers can still drive the private queue.
            let events = {
                let events = self.events.lock().unwrap();
                if events.1 {
                    return;
                }
                events.0.clone()
            };
            let _ = events.wait(Some(trames_shared::time::Instant::now()));
        }
        #[cfg(unix)]
        let _ = self.events.wait(Some(trames_shared::time::Instant::now()));
    }
}
impl IoWake for Services {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        if Arc::ptr_eq(signal, &self.signal) {
            if let Some(me) = self.me.upgrade() {
                me.accept();
            }
        }
        #[cfg(unix)]
        if !Arc::ptr_eq(signal, &self.signal) {
            self.host_signal.reset();
            self.dispatch();
            if let Some((_, subscription)) = self.executor.lock().unwrap().as_ref() {
                let _ = subscription.rearm();
            }
        }
    }
}
impl trames_shared::ReadinessDriver for Services {
    #[cfg(unix)]
    fn attach(&self, events: Arc<HostEvents>) -> io::Result<()> {
        let mut executor = self.executor.lock().unwrap();
        if executor
            .as_ref()
            .is_some_and(|(current, _)| Arc::ptr_eq(current, &events))
        {
            return Ok(());
        }
        let subscription = events.subscribe(self.events.event_fd()?, false, &self.host_signal)?;
        let previous = executor.replace((events, subscription));
        drop(executor);
        drop(previous);
        Ok(())
    }
    #[cfg(windows)]
    fn attach(&self, events: Arc<HostEvents>) -> io::Result<()> {
        {
            let mut current = self.events.lock().unwrap();
            if current.1 && Arc::ptr_eq(&current.0, &events) {
                return Ok(());
            }
            *current = (events, true);
        }
        // IOCPs cannot be nested. Re-register actual resources directly in the
        // existing executor. A concurrently pumping bridge observes the signal
        // on its deciding retry, including subscriptions made during this swap.
        let bridges: Vec<_> = self
            .registry
            .inspect(|r| r.connections.values().cloned().collect());
        for bridge in bridges {
            bridge.signal.notify();
        }
        Ok(())
    }
}
impl Bridge {
    fn publish(
        services: &Arc<Services>,
        local: Arc<LocalResource>,
        token: u64,
        xwm: bool,
        owner: (u32, u32),
        native: NativeSocket,
    ) -> Arc<Self> {
        let bridge = Arc::new_cyclic(|me: &alloc::sync::Weak<Self>| {
            let signal = IoSignal::new(0, me.clone());
            Self {
                _guest: local.subscribe(&signal),
                local: local.clone(),
                token,
                xwm,
                services: Arc::downgrade(services),
                signal,
                // A close can notify as soon as the subscription exists.
                // Only publish a runnable continuation after registry insertion,
                // so even the first failing pump can retire its membership.
                state: Slot::new(None),
            }
        });
        let driver: Arc<dyn trames_shared::ReadinessDriver> = services.clone();
        local
            .channel
            .borrow()
            .resource
            .readiness
            .set_driver(Arc::downgrade(&driver));
        services.publish(&bridge);
        bridge.state.replace(Some(Box::new(Connection {
            local: local.clone(),
            native,
            #[cfg(not(target_os = "none"))]
            token,
            owner,
            outgoing: None,
            incoming: None,
            #[cfg(not(target_os = "none"))]
            command_wait: None,
            #[cfg(not(target_os = "none"))]
            exports: Vec::new(),
            relays: Vec::new(),
            read: Interest::default(),
            write: Interest::default(),
        })));
        bridge
    }
    fn drive(&self) {
        loop {
            let Some(mut connection) = self.state.take() else {
                return;
            };
            let Some(services) = self.services.upgrade() else {
                return;
            };
            // The caller owns the continuation. No registry, connection or
            // queue guard can cross an allocation, device call or notification.
            loop {
                self.signal.reset();
                if let Err(error) = connection.pump(&services, &self.signal) {
                    if error.0 != 32 {
                        services.log.append(
                            4,
                            &format!("wayland bridge connection={} errno={}", self.token, error.0),
                        );
                    }
                    services.remove(self);
                    // Releasing an endpoint or a right may immediately reenter.
                    drop(connection);
                    return;
                }
                if !self.signal.ready() {
                    break;
                }
            }
            self.state.replace(Some(connection));
            if !self.signal.ready() {
                return;
            }
        }
    }
}
impl IoWake for Bridge {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.drive();
    }
}
impl Connection {
    fn pump(&mut self, services: &Arc<Services>, signal: &Arc<IoSignal>) -> Result<()> {
        let server = &services.server;
        let importer = &services.importer;
        self.relays.retain_mut(PipeRelay::pump);
        #[cfg(not(target_os = "none"))]
        self.exports.retain(|(lease, _)| !lease.claimed());
        for _ in 0..16 {
            if self.outgoing.is_none() {
                match self
                    .local
                    .channel
                    .borrow()
                    .resource
                    .recv_local(self.local.side(), MAX_BYTES_OUT, 0x40)
                    .unwrap_or(Err(Errno(95)))
                {
                    Ok(packet) if packet.data.is_empty() => return Err(Errno(32)),
                    Ok(packet) => {
                        if packet.rights.len() > MAX_FDS_OUT {
                            return Err(Errno(90));
                        }
                        let mut pending = Outgoing {
                            bytes: packet.data,
                            done: 0,
                            fds: Vec::new(),
                            #[cfg(not(target_os = "none"))]
                            leases: Vec::new(),
                            registered: false,
                            resource: None,
                        };
                        pending
                            .fds
                            .try_reserve(packet.rights.len())
                            .map_err(|_| Errno(12))?;
                        for open in packet.rights.iter() {
                            let flags = open.flags.get();
                            if flags & O_PATH != 0 {
                                return Err(Errno(9));
                            }
                            if let Some(end) = &open.pipe {
                                if !end.write || end.read {
                                    return Err(Errno(95));
                                }
                                self.relays.try_reserve(1).map_err(|_| Errno(12))?;
                                let (reader, writer) = pipe_pair(server)?;
                                self.relays.push(PipeRelay::new(
                                    reader,
                                    end.pipe.clone(),
                                    false,
                                    end.metadata.clone(),
                                ));
                                pending.fds.push(writer);
                            } else if !fd_can_read(flags) {
                                return Err(Errno(9));
                            } else if let Some(image) = &open.native_image {
                                pending.image(image)?;
                            } else {
                                // Retain the inode resource, never a node guard,
                                // while preparing a descriptor for the device.
                                let file = {
                                    let node = open.node.as_ref().ok_or(Errno(95))?.borrow();
                                    let Content::File(data) = &node.content else {
                                        return Err(Errno(95));
                                    };
                                    data.shared_file().ok_or(Errno(95))?
                                };
                                pending.file(file)?;
                            }
                        }
                        self.outgoing = Some(pending);
                    }
                    Err(Errno(11)) => break,
                    Err(e) => return Err(e),
                }
            }
            let packet = self.outgoing.as_mut().unwrap();
            #[cfg(not(target_os = "none"))]
            if !packet.registered {
                if !packet.leases.is_empty() {
                    self.exports
                        .try_reserve(packet.leases.len())
                        .map_err(|_| Errno(12))?;
                    match server.retain_exports(self.token, packet.leases.clone()) {
                        Ok(()) => self.exports.extend(packet.leases.drain(..).map(|lease| {
                            let subscription = lease.subscribe(signal);
                            (lease, subscription)
                        })),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if self.command_wait.is_none() {
                                self.command_wait = Some(server.subscribe_commands(signal));
                                continue;
                            }
                            break;
                        }
                        Err(e) => return Err(io_errno(e)),
                    }
                }
                self.command_wait = None;
            }
            packet.registered = true;
            if !packet.advance(signal, |bytes, fds| self.native.send_msg(bytes, fds))? {
                break;
            }
            if packet.done == packet.bytes.len() {
                self.outgoing = None;
            }
        }
        for _ in 0..16 {
            if self.incoming.is_none() {
                let mut bytes = vec![0; MAX_BYTES_OUT];
                let mut fds = VecDeque::new();
                match self.native.rcv_msg(&mut bytes, &mut fds) {
                    Ok(0) => return Err(Errno(32)),
                    Ok(count) => {
                        if count > bytes.len() {
                            return Err(Errno(5));
                        }
                        bytes.truncate(count);
                        let mut rights = Vec::new();
                        for fd in fds {
                            match import(fd)? {
                                Imported::File(file) => {
                                    rights.push(importer.file_description(file, self.owner)?)
                                }
                                Imported::Pipe(host) => {
                                    self.relays.try_reserve(1).map_err(|_| Errno(12))?;
                                    // The native peer has no guest task capabilities. Charge the
                                    // imported queue to the connecting Linux peer.
                                    let pipe = Pipe::charged(
                                        importer.open_id(),
                                        &importer.ids,
                                        self.owner.0,
                                        Default::default(),
                                        0,
                                    )?;
                                    let open = SharedOpenDescription::pipe_description(
                                        importer.open_id(),
                                        self.owner,
                                        pipe.clone(),
                                        true,
                                    );
                                    rights.push(open);
                                    self.relays.push(PipeRelay::new(host, pipe, true, None));
                                }
                            }
                        }
                        self.incoming = Some(Incoming {
                            bytes,
                            rights: SharedRights::new(rights, false),
                            done: 0,
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(io_errno(e)),
                }
            }
            let packet = self.incoming.as_mut().unwrap();
            match self.local.channel.borrow().resource.send_shared(
                self.local.side(),
                &packet.bytes[packet.done..],
                0x40,
                packet.rights.clone(),
                Some(self.local.sender_ids()),
            ) {
                Ok(0) => break,
                Ok(count) => {
                    packet.done += count;
                    packet.rights = SharedRights::default();
                    if packet.done == packet.bytes.len() {
                        self.incoming = None;
                    }
                }
                Err(Errno(11)) => break,
                Err(e) => return Err(e),
            }
        }
        #[cfg(not(target_os = "none"))]
        let events = services.events();
        #[cfg(target_os = "none")]
        let events = ();
        self.read.update(
            self.incoming.is_none(),
            &self.native,
            false,
            &events,
            signal,
        )?;
        self.write.update(
            self.outgoing.as_ref().is_some_and(Outgoing::wants_write),
            &self.native,
            true,
            &events,
            signal,
        )?;
        for relay in &mut self.relays {
            if relay.subscription.is_none() {
                relay.subscription = Some(relay.guest.data.readiness.subscribe(signal));
                let driver: Arc<dyn trames_shared::ReadinessDriver> = services.clone();
                relay
                    .guest
                    .data
                    .readiness
                    .set_driver(Arc::downgrade(&driver));
            }
            let pipe = relay.guest.data.lock().unwrap();
            let needed = if relay.to_native {
                pipe.readable()
            } else {
                pipe.write_room() != 0
            };
            drop(pipe);
            let wake = relay.wake.get_or_insert_with(|| RelayWake::new(signal));
            relay
                .interest
                .update(needed, &relay.host, relay.to_native, &events, &wake.native)?;
        }
        Ok(())
    }
}

impl DisplayService for Services {
    #[cfg(target_os = "none")]
    fn guest_clock_origin(&self) -> trames_shared::time::Instant {
        self.origin
    }
    #[cfg(not(target_os = "none"))]
    fn server(&self) -> Server {
        self.server.clone()
    }
    fn bound(&self, path: &[u8]) -> bool {
        self.registry
            .inspect(|r| r.bindings.iter().any(|b| b.path == path))
    }
    fn bind(&self, path: Vec<u8>, local: Arc<LocalResource>, xwm: bool) -> Result<()> {
        let binding = Arc::new(Binding {
            path,
            _subscription: local.subscribe(&self.signal),
            local,
            xwm,
        });
        self.registry.edit(|r| {
            r.bindings.try_reserve(1).map_err(|_| Errno(12))?;
            r.bindings.push(binding.clone());
            Ok(())
        })?;
        // A client may have arrived between listen and registration.
        if let Some(owner) = self.me.upgrade() {
            owner.accept();
        }
        Ok(())
    }
    fn local_token(&self, socket: &LocalResource) -> Result<u64> {
        let key = channel_key(socket);
        self.registry
            .inspect(|r| r.connections.get(&key).filter(|c| !c.xwm).map(|c| c.token))
            .ok_or(Errno(9))
    }
    fn surface_token(&self, file: &SharedFd) -> Result<u64> {
        let node = file.open.node.as_ref().ok_or(Errno(19))?.borrow();
        let Content::File(data) = &node.content else {
            return Err(Errno(19));
        };
        let shared = data.shared_file().ok_or(Errno(95))?;
        drop(node);
        surface_token(&self.server, &shared)
    }
    fn connected(&self) -> bool {
        self.registry.inspect(|r| !r.connections.is_empty())
    }
    fn dispatch(&self) {
        Services::dispatch(self);
    }
    #[cfg(unix)]
    fn event_fd(&self) -> Option<HostFd> {
        self.events.event_fd().ok()
    }
}
impl Vfs {
    #[cfg(not(target_os = "none"))]
    pub fn enable_wayland(&mut self, directory: &[u8]) -> Result<Server> {
        self.attach_display(directory, |vfs| {
            let server = Server::new().map_err(io_errno)?;
            Ok(Services::new(vfs, server)?)
        })
    }
    #[cfg(unix)]
    pub fn native_service_event_fd(&self) -> Option<HostFd> {
        self.native_services.get()?.event_fd()
    }
}
impl Importer {
    fn open_id(&self) -> u64 {
        descriptor_factory::next_id(&self.ids)
    }
    fn file_description(
        &self,
        file: SharedFile,
        owner: (u32, u32),
    ) -> Result<Arc<SharedOpenDescription>> {
        crate::shared_account::install(&file, true)?;
        let mut fs = self.fs.borrow_mut();
        fs.admit_inode()?;
        let inode = fs.next_inode;
        fs.next_inode = inode.checked_add(1).ok_or(Errno(28))?;
        let node = Arc::new(Inode::new(Node {
            identity: 0,
            record_locks: trames_shared::Published::new(),
            whole_locks: trames_shared::Published::new(),
            notifications: inotify::Marks::default(),
            path_hint: Default::default(),
            device: 16,
            content: Content::File(storage::FileData::Shared(file)),
            mode: 0o100400,
            uid: owner.0,
            gid: owner.1,
            volatile: false,
            inode,
            links: 0,
            times: [storage::Timestamp::now(); 3],
            xattrs: BTreeMap::new(),
            seals: Some(15),
        }));
        fs.track_inode(&node)?;
        drop(fs);
        Ok(Arc::new(SharedOpenDescription {
            _write_access: None,
            console: Default::default(),
            oom: None,
            sysctl_control: None,
            mount_file: None,
            runtime_file: None,
            socket: None,
            _disk_file: None,
            #[cfg(all(feature = "hostfs", unix))]
            host_file: None,
            native_image: None,
            mount_resource: trames_shared::Published::new(),
            mount_use: Default::default(),
            directory_mount: Default::default(),
            namespace_resource: None,
            landlock_denied: 0,
            link_credentials: None,
            file_authority: Default::default(),
            epoll_parents: Default::default(),
            socket_namespace: None,
            control: None,
            read_node: None,
            id: self.open_id(),
            owner,
            kind: FdKind::Node(b"/memfd:wayland-resource".to_vec()),
            flags: (0).into(),
            file_position: Arc::default(),
            flock: trames_shared::Published::new(),
            ofd_records: Default::default(),
            node: Some(node),
            pipe: None,
            pty: None,
            local: None,
            bridge: None,
            kernel_log: None,
            notification: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Executor {
        events: Arc<HostEvents>,
        wakes: AtomicU64,
    }
    impl IoWake for Executor {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.wakes.fetch_add(1, Ordering::Relaxed);
        }
        fn host_events(&self) -> trames_shared::io::Result<Option<Arc<HostEvents>>> {
            Ok(Some(self.events.clone()))
        }
    }
    fn test_bridge(vfs: &mut Vfs, services: &Arc<Services>) -> (u32, Arc<Bridge>, NativeSocket) {
        let [guest, adapter] = vfs.socketpair(1, 1 | O_NONBLOCK, 0).unwrap();
        let local = vfs.local_socket(adapter).unwrap().unwrap().core.clone();
        vfs.close(adapter).unwrap();
        let (socket, peer) = trames_platform::unix_net::UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let bridge = Bridge::publish(services, local, 1, false, (0, 0), socket.into());
        bridge.drive();
        (guest, bridge, peer.into())
    }
    fn executor() -> (Arc<Executor>, Arc<dyn IoWake>) {
        let executor = Arc::new(Executor {
            events: HostEvents::new().unwrap(),
            wakes: AtomicU64::new(0),
        });
        (executor.clone(), executor)
    }
    fn wait_executor(executor: &Executor) {
        executor
            .events
            .wait(Some(
                trames_shared::time::Instant::now() + core::time::Duration::from_secs(2),
            ))
            .unwrap();
    }
    #[derive(Default)]
    struct FileBusy {
        ready: core::sync::atomic::AtomicBool,
        changes: Arc<trames_shared::Readiness>,
    }
    impl trames_shared::ResourceWait for FileBusy {
        fn ready(&self) -> bool {
            self.ready.load(Ordering::Acquire)
        }
        fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
            vec![self.changes.subscribe(signal)]
        }
    }
    fn outgoing(file: &SharedFile) -> Outgoing {
        Outgoing {
            bytes: b"buffer".to_vec(),
            fds: vec![file.duplicate_fd().unwrap()],
            done: 0,
            leases: Vec::new(),
            registered: true,
            resource: None,
        }
    }
    #[test]
    fn busy_export_keeps_the_connection_and_original_right_until_resource_wakes() {
        let mut vfs = Vfs::default();
        let services = Services::new(&vfs, Server::new().unwrap()).unwrap();
        let (fd, bridge, native) = test_bridge(&mut vfs, &services);
        let mut connection = bridge.state.take().unwrap();
        let file = SharedFile::anonymous().unwrap();
        file.write_at(0, b"pixels").unwrap();
        let mut packet = outgoing(&file);
        let wait = Arc::new(FileBusy::default());
        let scope = crate::resource_io::Scope::enter();
        assert!(!packet
            .advance(&bridge.signal, |_, _| {
                Err(trames_shared::ResourcePending::io_error(wait.clone()))
            })
            .unwrap());
        assert!(scope.finish().is_none());
        assert!(!packet.wants_write());
        assert!(!packet
            .advance(&bridge.signal, |_, _| panic!("premature retry"))
            .unwrap());
        assert_eq!((packet.done, packet.fds.len()), (0, 1));
        connection.outgoing = Some(packet);
        bridge.state.replace(Some(connection));
        // Neither a readable socket nor a new local send completes a file wait.
        native.send_msg(b"in", &[]).unwrap();
        bridge.drive();
        assert_eq!(vfs.read(fd, 2).unwrap(), b"in");
        let mut bytes = [0; 16];
        let mut rights = VecDeque::new();
        assert_eq!(
            native.rcv_msg(&mut bytes, &mut rights).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        wait.ready.store(true, Ordering::Release);
        wait.changes.notify_atomic();
        assert_eq!(native.rcv_msg(&mut bytes, &mut rights).unwrap(), 6);
        assert_eq!(&bytes[..6], b"buffer");
        assert_eq!(rights.len(), 1);
        assert_eq!(
            SharedFile::import(rights.pop_front().unwrap())
                .unwrap()
                .key(),
            file.key()
        );
        assert_eq!(vfs.write(fd, b"next").unwrap(), 4);
        assert_eq!(native.rcv_msg(&mut bytes, &mut rights).unwrap(), 4);
        assert_eq!(&bytes[..4], b"next");
        assert!(rights.is_empty());
    }

    #[test]
    fn send_rechecks_raced_release_and_never_replays_rights_after_short_write() {
        let (_executor, target) = executor();
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let file = SharedFile::anonymous().unwrap();
        let mut packet = outgoing(&file);
        let wait = Arc::new(FileBusy::default());
        wait.ready.store(true, Ordering::Release);
        assert!(!packet
            .advance(&signal, |_, _| Err(
                trames_shared::ResourcePending::io_error(wait.clone())
            ))
            .unwrap());
        assert!(signal.ready());
        signal.reset();
        assert!(!packet
            .advance(&signal, |_, _| Err(io::ErrorKind::WouldBlock.into()))
            .unwrap());
        assert!(packet.wants_write());
        assert!(packet
            .advance(&signal, |bytes, fds| {
                assert_eq!(bytes, b"buffer");
                assert_eq!(fds.len(), 1);
                Ok(2)
            })
            .unwrap());
        wait.ready.store(false, Ordering::Release);
        assert!(!packet
            .advance(&signal, |bytes, fds| {
                assert_eq!(bytes, b"ffer");
                assert!(fds.is_empty());
                Err(trames_shared::ResourcePending::io_error(wait.clone()))
            })
            .unwrap());
        assert_eq!(packet.done, 2);
        drop(packet);
        wait.changes.notify_atomic();
        assert!(!signal.ready());
    }
    #[test]
    fn native_bridges_run_on_calling_workers_and_existing_idle_executor_without_owner_pump() {
        fn shared<T: Send + Sync>() {}
        shared::<Services>();
        shared::<Bridge>();
        let mut vfs = Vfs::default();
        let services = Services::new(&vfs, Server::new().unwrap()).unwrap();
        let (executor, target) = executor();
        let mut connections = Vec::new();
        let mut signals = Vec::new();
        let mut subscriptions = Vec::new();
        for pid in 1..=4 {
            let (fd, bridge, native) = test_bridge(&mut vfs, &services);
            let io = vfs.direct_descriptors().get(fd).unwrap().clone();
            let signal = IoSignal::new(pid, Arc::downgrade(&target));
            let subscribed = io.subscribe(&signal);
            assert!(subscribed.iter().any(IoSubscription::external));
            subscriptions.extend(subscribed);
            signals.push(signal);
            connections.push((fd, io, bridge, native));
        }
        // A stalled connection cannot hold up an unrelated connection's send.
        let busy = connections[0].2.state.take().unwrap();
        std::thread::scope(|scope| {
            for (i, (_, io, _, _)) in connections.iter().enumerate() {
                scope.spawn(move || assert_eq!(io.write(&[i as u8; 64]), Ok(64)));
            }
        });
        let mut bytes = [0; 128];
        let mut rights = VecDeque::new();
        for (i, (_, _, _, native)) in connections.iter().enumerate().skip(1) {
            assert_eq!(native.rcv_msg(&mut bytes, &mut rights).unwrap(), 64);
            assert_eq!(&bytes[..64], &[i as u8; 64]);
        }
        connections[0].2.state.replace(Some(busy));
        connections[0].2.drive();
        assert_eq!(
            connections[0].3.rcv_msg(&mut bytes, &mut rights).unwrap(),
            64
        );
        for (i, (_, _, _, native)) in connections.iter().enumerate() {
            signals[i].reset();
            native.send_msg(&[i as u8 + 10; 64], &[]).unwrap();
        }
        let end = trames_shared::time::Instant::now() + core::time::Duration::from_secs(2);
        while signals.iter().any(|signal| !signal.ready()) {
            assert!(
                trames_shared::time::Instant::now() < end,
                "a native bridge lost readiness"
            );
            wait_executor(&executor);
        }
        for (i, (_, io, _, _)) in connections.iter().enumerate() {
            assert!(signals[i].ready());
            assert_eq!(io.read(64).unwrap(), vec![i as u8 + 10; 64]);
        }
        assert_eq!(services.registry.inspect(|r| r.connections.len()), 4);
        for (fd, io, bridge, native) in connections {
            drop(io);
            vfs.close(fd).unwrap();
            // The byte capability owns no endpoint; registry removal is direct.
            assert!(bridge.state.with(|s| s.is_none()));
            assert_eq!(native.rcv_msg(&mut bytes, &mut rights).unwrap(), 0);
        }
        assert!(!services.connected());
    }
    #[test]
    fn native_rights_and_clipboard_pipes_progress_without_owner_projections() {
        let mut vfs = Vfs::default();
        let services = Services::new(&vfs, Server::new().unwrap()).unwrap();
        let (fd, bridge, native) = test_bridge(&mut vfs, &services);
        let io = vfs.direct_descriptors().get(fd).unwrap().clone();
        let factory = vfs.descriptor_factory();
        let (executor, target) = executor();
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _subscriptions = io.subscribe(&signal);
        let file = SharedFile::anonymous().unwrap();
        file.write_at(0, b"native inode").unwrap();
        native
            .send_msg(b"f", &[file.duplicate_fd().unwrap()])
            .unwrap();
        wait_executor(&executor);
        let packet = io.recv_local_message(1, 0).unwrap().unwrap();
        assert_eq!(packet.data, b"f");
        let (fds, truncated) = factory.receive_local_rights(packet.rights, 1, true);
        assert!(!truncated);
        assert_eq!(vfs.shared_file(fds[0]).unwrap().key(), file.key());
        assert_eq!(vfs.read(fds[0], 32).unwrap(), b"native inode");
        vfs.close(fds[0]).unwrap();
        // Export the same complete inode through worker SCM_RIGHTS.
        let carried = vfs.memfd_create(b"worker-native", 0).unwrap();
        vfs.write(carried, b"worker inode").unwrap();
        let rights = factory.send_local_rights(&[carried]).unwrap().unwrap();
        io.send_local_message(b"g", 0, &rights, [1, 0, 0])
            .unwrap()
            .unwrap();
        vfs.close(carried).unwrap();
        drop(rights);
        let mut bytes = [0; 64];
        let mut fds = VecDeque::new();
        assert_eq!(native.rcv_msg(&mut bytes, &mut fds).unwrap(), 1);
        let imported = SharedFile::import(fds.pop_front().unwrap()).unwrap();
        assert_eq!(imported.read_at(0, 64).unwrap(), b"worker inode");
        // Native writer -> guest reader: EOF and readiness are real pipe events.
        let [read, write] = vfs.pipe(O_NONBLOCK).unwrap();
        let rights = factory.send_local_rights(&[write]).unwrap().unwrap();
        io.send_local_message(b"p", 0, &rights, [1, 0, 0])
            .unwrap()
            .unwrap();
        vfs.close(write).unwrap();
        drop(rights);
        assert_eq!(native.rcv_msg(&mut bytes, &mut fds).unwrap(), 1);
        let mut host = trames_shared::NativePipe::import(fds.pop_front().unwrap()).unwrap();
        host.write_all(b"clipboard host").unwrap();
        wait_executor(&executor);
        assert_eq!(vfs.read(read, 64).unwrap(), b"clipboard host");
        drop(host);
        wait_executor(&executor);
        assert!(vfs.read(read, 1).unwrap().is_empty());
        // Guest writer -> native reader, including close after buffered bytes.
        let (mut reader, writer) = trames_shared::NativePipe::pair().unwrap();
        native.send_msg(b"q", &[writer.into_fd()]).unwrap();
        wait_executor(&executor);
        let packet = io.recv_local_message(1, 0).unwrap().unwrap();
        let (fds, _) = factory.receive_local_rights(packet.rights, 1, false);
        let writer = vfs.direct_descriptors().get(fds[0]).unwrap().clone();
        std::thread::spawn(move || assert_eq!(writer.write(b"clipboard guest"), Ok(15)))
            .join()
            .unwrap();
        vfs.close(fds[0]).unwrap();
        let n = reader.read(&mut bytes).unwrap();
        assert_eq!(&bytes[..n], b"clipboard guest");
        assert_eq!(reader.read(&mut bytes).unwrap(), 0);
        drop(io);
        vfs.close(fd).unwrap();
        assert!(bridge.state.with(|s| s.is_none()));
        assert!(!services.connected());
    }

    #[cfg(windows)]
    #[test]
    fn native_bridge_moves_actual_sources_to_the_existing_executor() {
        use trames_shared::ReadinessDriver;
        let mut vfs = Vfs::default();
        let services = Services::new(&vfs, Server::new().unwrap()).unwrap();
        let (fd, _, native) = test_bridge(&mut vfs, &services);
        let io = vfs.direct_descriptors().get(fd).unwrap().clone();
        let (first, target) = executor();
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _subscriptions = io.subscribe(&signal);
        assert!(Arc::ptr_eq(&services.events(), &first.events));
        let (next, _) = executor();
        services.attach(next.events.clone()).unwrap();
        signal.reset();
        native
            .send_msg(b"retained original connection", &[])
            .unwrap();
        let end = trames_shared::time::Instant::now() + core::time::Duration::from_secs(2);
        while !signal.ready() {
            assert!(trames_shared::time::Instant::now() < end);
            wait_executor(&next);
        }
        assert_eq!(io.read(64).unwrap(), b"retained original connection");
        assert!(Arc::ptr_eq(&services.events(), &next.events));
    }

    #[test]
    fn native_bridge_rearms_real_backpressure_in_both_directions() {
        #[cfg(unix)]
        use std::os::fd::AsRawFd;
        use trames_net::local_channel::DEFAULT_BUFFER;
        let mut vfs = Vfs::default();
        let services = Services::new(&vfs, Server::new().unwrap()).unwrap();
        let (fd, bridge, native) = test_bridge(&mut vfs, &services);
        let io = vfs.direct_descriptors().get(fd).unwrap().clone();
        let (executor, target) = executor();
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _subscriptions = io.subscribe(&signal);
        #[cfg(unix)]
        {
            let size = 4096i32;
            let state = bridge.state.take();
            // SAFETY: scoped integer socket option on the live retained socket.
            assert_eq!(
                unsafe {
                    libc::setsockopt(
                        state.as_ref().unwrap().native.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_SNDBUF,
                        (&size as *const i32).cast(),
                        core::mem::size_of_val(&size) as _,
                    )
                },
                0
            );
            bridge.state.replace(state);
        }
        let mut prefix = Vec::new();
        #[cfg(windows)]
        {
            // The native capability channel is larger than a typical Unix
            // SO_SNDBUF. Fill the real channel before testing guest backpressure.
            let state = bridge.state.take();
            loop {
                match state.as_ref().unwrap().native.send_msg(&[0x4a; 4096], &[]) {
                    Ok(n) => prefix.extend(core::iter::repeat_n(0x4a, n)),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    other => panic!("{other:?}"),
                }
            }
            bridge.state.replace(state);
        }
        let payload: Vec<_> = (0..DEFAULT_BUFFER).map(|i| i as u8).collect();
        prefix.extend_from_slice(&payload);
        assert_eq!(io.write(&payload), Ok(payload.len()));
        assert!(bridge
            .state
            .with(|s| s.as_ref().unwrap().outgoing.is_some()));
        let mut received = Vec::new();
        let mut bytes = [0; MAX_BYTES_OUT];
        let mut rights = VecDeque::new();
        while received.len() < prefix.len() {
            loop {
                match native.rcv_msg(&mut bytes, &mut rights) {
                    Ok(n) => {
                        assert!(n > 0);
                        received.extend_from_slice(&bytes[..n]);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    other => panic!("{other:?}"),
                }
            }
            if received.len() < prefix.len() {
                wait_executor(&executor);
            }
        }
        assert_eq!(received, prefix);
        // A full guest queue suppresses native read interest. Draining it on a
        // guest worker resumes the retained original packet before reading more.
        let packet = [0x6d; MAX_BYTES_OUT];
        for _ in 0..(DEFAULT_BUFFER / MAX_BYTES_OUT + 1) {
            assert_eq!(native.send_msg(&packet, &[]).unwrap(), packet.len());
            wait_executor(&executor);
        }
        let state = bridge.state.take();
        assert!(state.as_ref().unwrap().incoming.is_some());
        assert!(state.as_ref().unwrap().read.subscription.is_none());
        bridge.state.replace(state);
        let reader = io.clone();
        let received = std::thread::spawn(move || {
            let mut received = Vec::new();
            while received.len() < DEFAULT_BUFFER + MAX_BYTES_OUT {
                received.extend(reader.read(16384).unwrap());
            }
            received
        })
        .join()
        .unwrap();
        assert_eq!(received, vec![0x6d; DEFAULT_BUFFER + MAX_BYTES_OUT]);
        let state = bridge.state.take();
        assert!(state.as_ref().unwrap().incoming.is_none());
        assert!(state.as_ref().unwrap().read.subscription.is_some());
        bridge.state.replace(state);
    }
    struct Probe {
        calls: usize,
        pipe: Arc<crate::direct_io::PipeResource>,
    }
    impl Read for Probe {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            assert!(self.pipe.unlocked());
            self.calls += 1;
            let pipe = self.pipe.lock().unwrap();
            assert_eq!(pipe.reserved(), bytes.len());
            if self.calls == 1 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            bytes[..3].copy_from_slice(b"abc");
            Ok(3)
        }
    }
    impl Write for Probe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(self.pipe.unlocked());
            self.calls += 1;
            assert_eq!(bytes, b"abc");
            let mut pipe = self.pipe.lock().unwrap();
            assert_eq!(pipe.read(1), Err(Errno(11)));
            if self.calls == 1 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            assert_eq!(pipe.write(b"d"), Ok(1));
            Ok(2)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn clipboard_relay_unlocks_for_native_io_and_waits_for_the_right_descriptor() {
        let (_executor, target) = executor();
        for to_native in [false, true] {
            let parent = IoSignal::new(0, Arc::downgrade(&target));
            let pipe = Pipe::new(7);
            let peer = PipeEndpoint::anonymous(pipe.data.clone(), true, true);
            let probe = Probe {
                calls: 0,
                pipe: pipe.data.clone(),
            };
            let mut relay = PipeRelay::new(probe, pipe, to_native, None);
            let wake = RelayWake::new(&parent);
            relay.wake = Some(wake.clone());
            relay.subscription = Some(peer.data.readiness.subscribe(&parent));
            if to_native {
                peer.data.lock().unwrap().write(b"abc").unwrap();
            }
            parent.reset();
            assert!(relay.pump());
            assert_eq!(relay.host.calls, 1);
            assert!(parent.ready());
            assert_eq!(peer.data.lock().unwrap().reserved(), 0);
            // The reservation release and other descriptors may wake this
            // connection. None is a reason to touch the stalled host pipe.
            for _ in 0..1024 {
                parent.reset();
                assert!(relay.pump());
                assert!(!parent.ready());
            }
            assert_eq!(relay.host.calls, 1);
            wake.native.notify();
            assert!(parent.ready());
            assert!(relay.pump());
            assert_eq!(relay.host.calls, 2);
            let mut data = peer.data.lock().unwrap();
            assert_eq!(data.reserved(), 0);
            assert_eq!(
                data.read(8).unwrap(),
                if to_native { &b"cd"[..] } else { b"abc" }
            );
        }
    }
    #[test]
    fn clipboard_host_stall_does_not_hide_the_last_guest_reader_close() {
        let (_executor, target) = executor();
        let parent = IoSignal::new(0, Arc::downgrade(&target));
        let pipe = Pipe::new(8);
        let peer = PipeEndpoint::anonymous(pipe.data.clone(), true, false);
        let probe = Probe {
            calls: 0,
            pipe: pipe.data.clone(),
        };
        let mut relay = PipeRelay::new(probe, pipe, false, None);
        relay.wake = Some(RelayWake::new(&parent));
        assert!(relay.pump());
        drop(peer);
        assert!(!relay.pump());
        assert_eq!(relay.host.calls, 1);
    }

    #[test]
    fn clipboard_pipe_relays_preserve_bytes_backpressure_and_eof() {
        let mut vfs = Vfs::default();
        let [read, write] = vfs.pipe(O_NONBLOCK).unwrap();
        let end = vfs
            .descriptor(write)
            .unwrap()
            .open
            .borrow()
            .pipe
            .clone()
            .unwrap();
        let (reader, mut writer) = trames_shared::NativePipe::pair().unwrap();
        let mut relay = PipeRelay::new(reader, end.pipe.clone(), false, end.metadata.clone());
        drop(end);
        vfs.close(write).unwrap();
        assert_eq!(vfs.read(read, 10), Err(Errno(11)));
        writer.write_all("host 中文".as_bytes()).unwrap();
        assert!(relay.pump());
        assert_eq!(vfs.read(read, 100).unwrap(), "host 中文".as_bytes());
        assert_eq!(vfs.read(read, 1), Err(Errno(11)));
        drop(writer);
        assert!(!relay.pump());
        drop(relay);
        assert!(vfs.read(read, 1).unwrap().is_empty());
        let (mut reader, writer) = trames_shared::NativePipe::pair().unwrap();
        let pipe = Pipe::new(vfs.open_id());
        let open = OpenHandle::Shared(SharedOpenDescription::pipe_description(
            vfs.open_id(),
            (0, 0),
            pipe.clone(),
            true,
        ));
        let (fds, truncated) = vfs.receive_rights(LocalRights(vec![open]), 1, false);
        assert!(!truncated);
        let mut relay = PipeRelay::new(writer, pipe, true, None);
        vfs.write(fds[0], b"guest text").unwrap();
        vfs.close(fds[0]).unwrap();
        assert!(relay.pump());
        let mut bytes = [0; 32];
        let n = reader.read(&mut bytes).unwrap();
        assert_eq!(&bytes[..n], b"guest text");
        assert!(!relay.pump());
        drop(relay);
        assert_eq!(reader.read(&mut bytes).unwrap(), 0);
    }
    #[test]
    fn original_display_survives_repeated_setup_and_more_than_64_clients() {
        let mut vfs = Vfs::default();
        vfs.enable_wayland(b"/run/user/0").unwrap();
        vfs.attach_display(b"/run/user/0", |_| panic!("duplicate native service"))
            .unwrap();
        let auth = vfs.wayland_auth();
        let mut live = alloc::collections::BTreeSet::new();
        let mut clients = Vec::new();
        for _ in 0..72 {
            let fd = vfs.local_create(1 | O_NONBLOCK, 0).unwrap();
            let socket = vfs.local_socket(fd).unwrap().unwrap();
            vfs.local_connect(&socket, b"\x01\x00/run/user/0/wayland-0\0")
                .unwrap();
            let id = auth.resolve(fd).unwrap().connection().1;
            assert!(live.insert(id));
            clients.push((fd, id));
        }
        assert!(vfs.has_native_services());
        for (fd, id) in clients {
            assert_eq!(auth.resolve(fd).unwrap().connection().1, id);
            vfs.close(fd).unwrap();
            assert!(auth.resolve(fd).is_err());
        }
    }
    #[test]
    fn live_wayland_authority_resolves_new_connections_and_never_retargets_a_grant() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<WaylandAuth>();
        send_sync::<WaylandGrant>();
        let mut vfs = Vfs::default();
        vfs.enable_wayland(b"/run/user/0").unwrap();
        let auth = vfs.wayland_auth();
        vfs.import_file(b"/wrong-mode", b"bytes".to_vec()).unwrap();
        for flags in [1, O_PATH] {
            let file = vfs.open_at(AT_FDCWD, b"/wrong-mode", flags, 0).unwrap();
            assert!(matches!(auth.resolve(file), Err(Errno(9))));
            vfs.close(file).unwrap();
        }
        let fd = vfs.local_create(1 | O_NONBLOCK, 0).unwrap();
        assert!(auth.resolve(fd).is_err());
        let socket = vfs.local_socket(fd).unwrap().unwrap();
        vfs.local_connect(&socket, b"\x01\x00/run/user/0/wayland-0\0")
            .unwrap();
        let grant = auth.resolve(fd).unwrap();
        let token = grant.connection().1;
        assert!(token > 0);
        let alias = vfs.dup(fd, 0, false).unwrap();
        let pair = vfs.socketpair(1, 1, 0).unwrap();
        let copied = vfs.memfd_create(b"unregistered-wayland", 0).unwrap();
        vfs.write(copied, b"copied capability bytes").unwrap();
        for invalid in [pair[0], copied, u32::MAX] {
            assert!(auth.resolve(invalid).is_err());
        }
        let shared = vfs.clone_with_files(true).wayland_auth();
        std::thread::spawn(move || {
            assert_eq!(shared.resolve(alias).unwrap().connection().1, token)
        })
        .join()
        .unwrap();
        vfs.close(fd).unwrap();
        let replacement = vfs.eventfd(71, 0).unwrap();
        assert_eq!(replacement, fd);
        assert!(auth.resolve(fd).is_err());
        assert_eq!(grant.connection().1, token);
        assert!(Arc::ptr_eq(
            grant._file.open.local.as_ref().unwrap(),
            &socket.core
        ));
        assert_eq!(auth.resolve(alias).unwrap().connection().1, token);
        assert_eq!(vfs.read(fd, 8).unwrap(), 71u64.to_le_bytes());
    }
    #[test]
    fn one_live_authority_observes_connect_without_any_membership_refresh() {
        let mut vfs = Vfs::default();
        vfs.enable_wayland(b"/run/user/0").unwrap();
        let first = vfs.local_create(1 | O_NONBLOCK, 0).unwrap();
        let second = vfs.local_create(1 | O_NONBLOCK, 0).unwrap();
        let auth = vfs.wayland_auth();
        let address = b"\x01\x00/run/user/0/wayland-0\0";
        vfs.local_connect(&vfs.local_socket(first).unwrap().unwrap(), address)
            .unwrap();
        let token = auth.resolve(first).unwrap().connection().1;
        assert!(auth.resolve(second).is_err());
        let membership = vfs.shared_files().capture_identity();
        vfs.local_connect(&vfs.local_socket(second).unwrap().unwrap(), address)
            .unwrap();
        assert_eq!(vfs.shared_files().capture_identity(), membership);
        assert_eq!(auth.resolve(first).unwrap().connection().1, token);
        assert_ne!(auth.resolve(second).unwrap().connection().1, token);
    }
    #[test]
    fn live_authority_does_not_pin_unqueried_files_and_grant_keeps_only_accepted_ofd() {
        let mut vfs = Vfs::default();
        vfs.enable_wayland(b"/run/user/0").unwrap();
        let auth = vfs.wayland_auth();
        let before = vfs.memfd_available();
        let file = vfs.memfd_create(b"not-cached", 0).unwrap();
        vfs.truncate_fd(file, 16384).unwrap();
        vfs.write(file, &[31; 16384]).unwrap();
        assert!(vfs.memfd_available() < before);
        assert!(auth.resolve(file).is_err());
        vfs.close(file).unwrap();
        assert_eq!(vfs.memfd_available(), before);
        let fd = vfs.local_create(1 | O_NONBLOCK, 0).unwrap();
        vfs.local_connect(
            &vfs.local_socket(fd).unwrap().unwrap(),
            b"\x01\x00/run/user/0/wayland-0\0",
        )
        .unwrap();
        let grant = auth.resolve(fd).unwrap();
        let original = Arc::downgrade(&grant._file.open);
        vfs.close(fd).unwrap();
        let replacement = vfs.eventfd(29, 0).unwrap();
        assert_eq!(replacement, fd);
        assert!(original.upgrade().is_some());
        drop(grant);
        assert!(original.upgrade().is_none());
        assert!(auth.resolve(fd).is_err());
        assert_eq!(vfs.read(fd, 8).unwrap(), 29u64.to_le_bytes());
    }
    #[test]
    fn guest_unix_stream_reaches_the_native_wayland_server_with_standard_wire_messages() {
        let mut vfs = Vfs::default();
        let server = vfs.enable_wayland(b"/run/user/0").unwrap();
        let fd = vfs.local_create(1 | O_NONBLOCK, 0).unwrap();
        let socket = vfs.local_socket(fd).unwrap().unwrap();
        let mut address = vec![1, 0];
        address.extend_from_slice(b"/run/user/0/wayland-0\0");
        vfs.local_connect(&socket, &address).unwrap();
        socket
            .send(
                &[
                    1u32.to_ne_bytes(),
                    (12u32 << 16).to_ne_bytes(),
                    2u32.to_ne_bytes(),
                ]
                .concat(),
                0,
            )
            .unwrap();
        let deadline = trames_shared::time::Instant::now() + core::time::Duration::from_secs(2);
        let response = loop {
            vfs.dispatch_native_events();
            if vfs.poll(fd, 1) & 1 != 0 {
                assert_eq!(vfs.readable_bytes(fd), Ok(Some(24)));
            }
            match socket.recv(4096, 0x40) {
                Ok(packet) => break packet,
                Err(Errno(11)) => assert!(trames_shared::time::Instant::now() < deadline),
                Err(e) => panic!("{e}"),
            };
            std::thread::yield_now();
        };
        assert_eq!(response.data.len(), 24);
        assert_eq!(&response.data[..4], &2u32.to_ne_bytes());
        assert!(vfs.wayland_connection(fd).unwrap().connection().1 > 0);
        drop(server);
    }
    #[test]
    fn cold_wayland_start_removes_only_dead_x11_sockets_and_their_locks() {
        let mut v = Vfs::default();
        let _ = v.mkdir_at(AT_FDCWD, b"/tmp", 0o1777);
        v.mkdir_at(AT_FDCWD, b"/tmp/.X11-unix", 0o1777).unwrap();
        let address = |n| format!("\x01\x00/tmp/.X11-unix/X{n}\x00").into_bytes();
        let dead = v.new_local(1).unwrap();
        v.local_bind(&dead, &address(0)).unwrap();
        drop(dead);
        let live = v.new_local(1).unwrap();
        v.local_bind(&live, &address(1)).unwrap();
        v.import_file(b"/tmp/.X0-lock", b"4".to_vec()).unwrap();
        v.import_file(b"/tmp/.X1-lock", b"5".to_vec()).unwrap();
        v.import_file(b"/tmp/.X11-unix/X2", b"user file".to_vec())
            .unwrap();
        v.import_file(b"/tmp/.X2-lock", b"6".to_vec()).unwrap();
        let _server = v.enable_wayland(b"/run/user/0").unwrap();
        assert_eq!(v.stat_at(AT_FDCWD, b"/tmp/.X11-unix/X0"), Err(Errno(2)));
        assert_eq!(v.stat_at(AT_FDCWD, b"/tmp/.X0-lock"), Err(Errno(2)));
        for path in [
            b"/tmp/.X11-unix/X1".as_slice(),
            b"/tmp/.X1-lock",
            b"/tmp/.X11-unix/X2",
            b"/tmp/.X2-lock",
        ] {
            assert!(v.stat_at(AT_FDCWD, path).is_ok());
        }
    }
}
