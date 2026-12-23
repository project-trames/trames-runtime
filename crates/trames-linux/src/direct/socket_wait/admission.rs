// SPDX-License-Identifier: GPL-3.0-or-later
//! Reserve the original socket and transport before touching a retained
//! operation. Only an owned subscription can survive a failed entry.
use super::*;

pub(super) struct Turn {
    socket: Arc<trames_net::Socket>,
    control: bool,
}
impl RetainedSocket {
    pub(super) fn turn(&self) -> Option<Turn> {
        let socket = self.socket_handle()?;
        // Netlink sends can change the topology. Ordinary byte and message
        // transfers share the data gate unless the transport must bind.
        let data = matches!(self.number, 63..=66 | 286 | 287) || ip_message::number(self.number);
        let control = !data || socket.is_netlink() && self.events() == 4;
        Some(Turn { socket, control })
    }
}
impl Turn {
    pub(super) fn enter<T>(
        &self,
        signal: &Arc<IoSignal>,
        run: impl FnOnce() -> T,
    ) -> Result<T, IoSubscription> {
        if self.control {
            self.socket.with_control(signal, |_| run())
        } else {
            self.socket.with_data(signal, |_| run())
        }
    }

    pub(super) fn unstarted(
        &self,
        source: &DirectSyscalls,
        call: RetainedSocket,
        signal: Arc<IoSignal>,
        binding: IoSubscription,
    ) -> IoAttempt {
        let mut call = IoCall::from_socket(call);
        // A control operation can select a new transport. Run it before
        // subscribing to that transport. Data I/O can subscribe and retry
        // directly under one admission on the existing endpoint.
        if self.control {
            call.held.interlock = accepted::Interlock::Admission;
        }
        source.park(Parked::new(call, signal, vec![binding]))
    }

    // A ring request can change execution target. Forward one release to
    // its existing resource continuation, even if release precedes arm.
    pub(super) fn uring(
        &self,
        wait: &mut Option<Arc<trames_memory::PageWait>>,
        run: impl FnOnce() -> Option<Result<u64, Errno>>,
    ) -> Option<Result<u64, Errno>> {
        let edge = Arc::new(Edge::default());
        let target: Arc<dyn IoWake> = edge.clone();
        let signal = IoSignal::new(0, Arc::downgrade(&target));
        match self.enter(&signal, run) {
            Ok(result) => result,
            Err(binding) => {
                *wait = Some(trames_memory::PageWait::resource(Arc::new(Retry {
                    edge,
                    signal,
                    _binding: binding,
                })));
                Some(Err(Errno(11)))
            }
        }
    }
}

// A deciding retry already has a transport. Keep its progress and re-arm
// the same operation directly when the current owner releases it.
#[cfg(target_os = "none")]
pub(super) fn blocked(
    source: &DirectSyscalls,
    mut pending: Parked,
    binding: IoSubscription,
) -> IoAttempt {
    pending._subscriptions.clear();
    pending._subscriptions.push(binding);
    pending.resource_deadline = None;
    source.park(pending)
}

#[derive(Default)]
struct Edge(Arc<trames_shared::Readiness>);
impl IoWake for Edge {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.0.notify_atomic();
    }
}
struct Retry {
    edge: Arc<Edge>,
    signal: Arc<IoSignal>,
    _binding: IoSubscription,
}
impl trames_shared::ResourceWait for Retry {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        self.signal.ready()
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.edge.0.subscribe(signal)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_socket_and_ring_wait_for_the_original_control_owner() {
        let mut vfs = trames_vfs::Vfs::default();
        vfs.configure_network(trames_net::NetworkMode::Loopback)
            .unwrap();
        let fd = vfs.socket(2, 2, 0).unwrap();
        let direct = DirectSyscalls::default().with_resources(vfs.descriptor_factory());
        let socket = vfs.socket_fd(fd).unwrap();
        let memory = trames_memory::Memory::new(0x10000);
        let target: Arc<dyn IoWake> = Arc::new(Edge::default());
        let wake = Arc::downgrade(&target);
        let owner = IoSignal::new(1, wake.clone());
        let signal = IoSignal::new(2, wake.clone());
        let resumed = IoSignal::new(3, wake.clone());
        let (pending, early, late) = socket
            .with_control(&owner, |_| {
                let call = direct
                    .prepare_socket_call(207, [fd as u64, 0, 0, 0, 0, 0], &memory)
                    .unwrap()
                    .unwrap();
                let turn = call.turn().unwrap();
                assert!(!turn.control);
                let binding = turn
                    .enter(&signal, || panic!("entered busy endpoint"))
                    .unwrap_err();
                let pending = turn.unstarted(&direct, call, signal.clone(), binding);
                let ring = || {
                    let mut wait = None;
                    assert_eq!(
                        turn.uring(&mut wait, || panic!("ran ring operation")),
                        Some(Err(Errno(11)))
                    );
                    let wait = wait.unwrap();
                    assert!(!wait.ready());
                    wait
                };
                let early = ring();
                let subscriptions = early.subscribe(&resumed);
                assert!(!signal.ready() && !resumed.ready());
                (pending, (early, subscriptions), ring())
            })
            .ok()
            .unwrap();
        let IoAttempt::Blocked(pending) = pending else {
            panic!("expected admission wait")
        };
        assert!(!pending.held.task_operand());
        assert!(signal.ready() && early.0.ready() && resumed.ready() && late.ready());
        vfs.close(fd).unwrap();
        assert_eq!(vfs.socket(2, 2, 0).unwrap(), fd);
        let turn = pending.call.held.socket().unwrap().turn().unwrap();
        assert!(Arc::ptr_eq(&socket, &turn.socket));
        assert!(turn.enter(&signal, || ()).is_ok());
    }
}
