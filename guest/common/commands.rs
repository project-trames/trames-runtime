// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident control rides the private console device. Only the boot executor
//! owns the transport turn. The original Session owns every admitted task.
use super::console::Device;
use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::time::Duration;
use trames_host::{
    exec::Peer,
    multiplex::{Bus, Channel, CREDIT, DATA, DROP, OPEN, READY, STOP},
};
use trames_linux::{HostProcess, HostSpawn, ResidentControl};
use trames_shared::time::Instant;
use trames_shared::{
    io, state::Slot, EmbeddingWait, IoSignal, IoSubscription, IoWake, Protocol, ProtocolTurn,
    Readiness,
};
use trames_vfs::Vfs;

pub(super) struct Launch {
    pub environment: Vec<String>,
    pub owner: Owner,
}
pub(super) enum Owner {
    #[cfg(session_product)]
    Foreground(trames_host::exec::Configure, trames_host::exec::Inspect),
    Android,
    Shell {
        _launcher: (Vfs, u32),
    },
    Systemd {
        driver: Arc<super::init::Driver>,
        uid: u32,
        gid: u32,
        cwd: Vec<u8>,
    },
}

pub(super) struct Service {
    device: Arc<Device>,
    state: Slot<Option<State>>,
    control: Weak<dyn ResidentControl>,
}
struct State {
    launch: Launch,
    root: Vfs,
    pid1: Arc<trames_kernel::signal::IoTask>,
    #[cfg(session_product)]
    directory: Arc<trames_kernel::signal::IoDirectory>,
    announced: bool,
    stopping: bool,
    power_deadline: Option<Instant>,
    bus: Bus,
    peers: BTreeMap<u64, Peer<Channel>>,
    bindings: Vec<IoSubscription>,
}
impl Service {
    pub fn start(
        device: Arc<Device>,
        launch: Launch,
        root: &Vfs,
        control: Weak<dyn ResidentControl>,
        pid1: Arc<trames_kernel::signal::IoTask>,
        _directory: Arc<trames_kernel::signal::IoDirectory>,
    ) -> io::Result<Arc<Self>> {
        let mut root = root.host_control_view();
        if let Owner::Systemd { uid, gid, cwd, .. } = &launch.owner {
            trames_host::exec::set_identity(&mut root, *uid, *gid);
            root.chdir(cwd)
                .map_err(|e| io::Error::from_raw_os_error(e.0 as i32))?;
        }
        let service = Arc::new(Self {
            device,
            control,
            state: Slot::new(Some(State {
                launch,
                root,
                pid1,
                #[cfg(session_product)]
                directory: _directory,
                announced: false,
                stopping: false,
                power_deadline: None,
                bus: Bus::default(),
                peers: BTreeMap::new(),
                bindings: Vec::new(),
            })),
        });
        EmbeddingWait::new()?
            .wake()
            .register_protocol(service.clone())?;
        Ok(service)
    }
    pub fn retire(&self) {
        drop(self.state.take());
        self.device.ready.notify_atomic();
    }
}
impl Protocol for Service {
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn alive(&self) -> bool {
        self.state.with(|s| s.is_some())
    }
    fn changed(&self) -> Arc<Readiness> {
        self.device.ready.clone()
    }
    fn progress(&self, signal: &Arc<IoSignal>) -> io::Result<ProtocolTurn> {
        let Some(mut state) = self.state.take() else {
            return Ok(ProtocolTurn::Observed((Vec::new(), None)));
        };
        let mut deadline = None;
        if let Some(control) = self.control.upgrade() {
            match state.turn(&self.device, signal, &*control) {
                Ok(true) => {
                    deadline = state.power_deadline;
                    drop(self.state.replace(Some(state)));
                }
                _ => control.stop(),
            }
        }
        Ok(ProtocolTurn::Observed((Vec::new(), deadline)))
    }
}
impl State {
    // Ask the original framework to broadcast shutdown, stop services and
    // power off through PID 1. This request outlives the console connection.
    fn power_off(&mut self, control: &dyn ResidentControl) -> io::Result<()> {
        if !super::android::import_classpath(&mut self.root, &mut self.launch.environment)
            .unwrap_or(false)
        {
            return Err(io::Error::other("Android framework not ready"));
        }
        let mut vfs = self.root.host_control_view();
        vfs.set_lock_owner(0);
        let null = vfs
            .open_at(trames_vfs::AT_FDCWD, b"/dev/null", 2, 0)
            .map_err(|_| io::Error::other("Android shutdown stdio"))?;
        for fd in 1..=2 {
            vfs.dup3(null, fd, 0)
                .map_err(|_| io::Error::other("Android shutdown stdio"))?;
        }
        // A partially started or unresponsive framework must not strand the
        // monitor forever. The protocol timer needs no polling or extra worker.
        self.power_deadline = Some(Instant::now() + Duration::from_secs(30));
        control.submit(HostSpawn {
            argv: ["/system/bin/svc", "power", "shutdown"]
                .map(|s| s.as_bytes().to_vec())
                .into(),
            environment: self
                .launch
                .environment
                .iter()
                .map(|s| s.as_bytes().to_vec())
                .collect(),
            vfs,
            process: Arc::new(HostProcess::default()),
        });
        Ok(())
    }

    fn turn(
        &mut self,
        device: &Device,
        signal: &Arc<IoSignal>,
        control: &dyn ResidentControl,
    ) -> io::Result<bool> {
        if self.power_deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(false);
        }
        let mut progress = false;
        let mut buf = [0; 16384];
        match device.receive(&mut buf) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                self.bus.incoming.extend_from_slice(&buf[..n]);
                progress = true;
            }
            Err(trames_vfs::Errno(11)) => {}
            Err(_) => return Ok(false),
        }
        while let Some(frame) = self.bus.next_frame()? {
            match frame.kind {
                #[cfg(session_product)]
                trames_host::multiplex::SIGNAL_ALL
                    if matches!(self.launch.owner, Owner::Foreground(..)) =>
                {
                    self.directory.host_signal_all(frame.id as u32);
                }
                #[cfg(session_product)]
                trames_host::multiplex::SIGNAL
                    if matches!(self.launch.owner, Owner::Foreground(..)) =>
                {
                    self.pid1.host_signal(frame.id as u32);
                }
                OPEN => {
                    let peer = Peer::new(Channel::default());
                    #[cfg(session_product)]
                    let peer = if let Owner::Foreground(configure, inspect) = self.launch.owner {
                        let mut peer = peer;
                        peer.enable_admission(configure);
                        peer.enable_inspection(inspect);
                        peer
                    } else {
                        peer
                    };
                    if self.peers.insert(frame.id, peer).is_some() {
                        return Ok(false);
                    }
                }
                DATA | CREDIT => {
                    if let Some(peer) = self.peers.get_mut(&frame.id) {
                        peer.socket.ingest(frame)?
                    }
                }
                DROP => {
                    self.peers.remove(&frame.id);
                }
                STOP => {
                    if self.stopping {
                        continue;
                    }
                    self.stopping = true;
                    self.peers.clear();
                    match self.launch.owner {
                        #[cfg(session_product)]
                        Owner::Foreground(..) => return Ok(false),
                        Owner::Shell { .. } => return Ok(false),
                        Owner::Android => self.power_off(control)?,
                        Owner::Systemd { .. } => {}
                    }
                }
                _ => return Ok(false),
            }
        }
        // Keep the original init endpoint subscribed even after readiness.
        // Shutdown is a request to PID 1. It may receive signals only after
        // announcing its signal protocol. Monitor emits at most one request.
        let ready = match &self.launch.owner {
            #[cfg(session_product)]
            Owner::Foreground(..) => true,
            Owner::Android | Owner::Shell { .. } => true,
            Owner::Systemd { driver, .. } => {
                let (ready, request) = driver.control(signal, self.stopping)?;
                if let Some(sig) = request {
                    self.pid1.host_signal(sig);
                }
                ready
            }
        };
        if ready && !self.announced && !self.stopping {
            self.announced = true;
            self.bus.command(READY, 0);
        }
        self.bindings.clear();
        self.peers.retain(|&id, peer| {
            peer.subscribe(signal, |b| self.bindings.extend(b));
            let (alive, changed) = peer.poll();
            progress |= changed;
            if !alive {
                self.bus.command(DROP, id);
                return false;
            }
            if peer.pending_request() {
                if matches!(self.launch.owner, Owner::Android) {
                    // Early diagnostic shells can run before ART is ready.
                    let _ = super::android::import_classpath(
                        &mut self.root,
                        &mut self.launch.environment,
                    );
                }
                if let Some(request) = peer.control(&self.root, &self.launch.environment) {
                    control.submit(request);
                }
                progress = true;
            }
            peer.socket.publish(&mut self.bus, id);
            true
        });
        if !self.bus.outgoing.is_empty() {
            match device.send(self.bus.outgoing.as_slices().0) {
                Ok(n) => {
                    self.bus.outgoing.drain(..n);
                    progress |= n != 0;
                }
                Err(trames_vfs::Errno(11)) => {}
                Err(_) => return Ok(false),
            }
        }
        if progress {
            signal.notify();
        }
        Ok(true)
    }
}
