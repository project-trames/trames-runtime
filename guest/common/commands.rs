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
use trames_host::{
    exec::Peer,
    multiplex::{Bus, Channel, CREDIT, DATA, DROP, OPEN, READY, STOP},
};
use trames_linux::ResidentControl;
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
    announced: bool,
    stopping: bool,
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
                announced: false,
                stopping: false,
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
        if let Some(control) = self.control.upgrade() {
            match state.turn(&self.device, signal, &*control) {
                Ok(true) => {
                    drop(self.state.replace(Some(state)));
                }
                _ => control.stop(),
            }
        }
        Ok(ProtocolTurn::Observed((Vec::new(), None)))
    }
}
impl State {
    fn turn(
        &mut self,
        device: &Device,
        signal: &Arc<IoSignal>,
        control: &dyn ResidentControl,
    ) -> io::Result<bool> {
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
                OPEN => {
                    if self
                        .peers
                        .insert(frame.id, Peer::new(Channel::default()))
                        .is_some()
                    {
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
                    if !matches!(self.launch.owner, Owner::Systemd { .. }) {
                        return Ok(false);
                    }
                    self.stopping = true;
                    self.peers.clear();
                }
                _ => return Ok(false),
            }
        }
        // Keep the original init endpoint subscribed even after readiness.
        // Shutdown is a request to PID 1. It may receive signals only after
        // announcing its signal protocol. Monitor emits at most one request.
        let ready = match &self.launch.owner {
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
