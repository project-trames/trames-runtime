// SPDX-License-Identifier: GPL-3.0-or-later
//! L2 uplinks run on the existing fabric transaction and executor wait set.
use super::*;
use crate::ethernet::Frame;

/// A resident producer signals the existing executor after publishing its
/// frames. Only a standalone hosted FD wait needs a native notification pair.
#[derive(Default)]
pub struct LinkSignal {
    pub(crate) ready: Arc<trames_shared::Readiness>,
    #[cfg(not(target_os = "none"))]
    pub(crate) mirror: std::sync::OnceLock<crate::host_wait::Mirror>,
}
impl LinkSignal {
    pub fn wake(&self) {
        self.ready.notify_atomic();
        #[cfg(not(target_os = "none"))]
        if let Some(mirror) = self.mirror.get() {
            mirror.wake();
        }
    }
}
#[derive(Clone)]
pub enum LinkWait {
    Local(Arc<LinkSignal>),
    #[cfg(not(target_os = "none"))]
    Wire(Arc<WireWait>),
}
impl LinkWait {
    pub fn wake(&self) {
        match self {
            Self::Local(s) => s.wake(),
            #[cfg(not(target_os = "none"))]
            Self::Wire(w) => w.wake(),
        }
    }
}

/// An owned uplink. Frames retain their existing shared storage. `None` floods
/// to peers; a learned peer targets that endpoint. Methods never block or spawn
/// workers. `has_pending` means runnable work, not a blocked transmit queue.
pub trait ExternalLink: Send {
    fn local_id(&self) -> u8;
    fn send(&mut self, peer: Option<u8>, frame: Frame) -> usize;
    fn receive(&mut self, limit: usize, out: &mut Vec<(u8, Frame)>);
    fn flush(&mut self) -> usize;
    fn has_pending(&self) -> bool;
    fn waiter(&self) -> LinkWait;
    fn close(&mut self);
}
pub(super) struct External {
    pub link: Box<dyn ExternalLink>,
    pub nat: bool,
}
impl core::ops::Deref for External {
    type Target = dyn ExternalLink;
    fn deref(&self) -> &Self::Target {
        &*self.link
    }
}
impl core::ops::DerefMut for External {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.link
    }
}
impl Drop for External {
    fn drop(&mut self) {
        self.link.close();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct State {
        incoming: Vec<(u8, Frame)>,
        sent: Vec<(Option<u8>, Frame)>,
        closed: bool,
    }
    struct MemoryLink {
        state: Arc<parking_lot::Mutex<State>>,
        wait: Arc<LinkSignal>,
    }
    impl ExternalLink for MemoryLink {
        fn local_id(&self) -> u8 {
            2
        }
        fn send(&mut self, peer: Option<u8>, frame: Frame) -> usize {
            self.state.lock().sent.push((peer, frame));
            0
        }
        fn receive(&mut self, limit: usize, out: &mut Vec<(u8, Frame)>) {
            let mut state = self.state.lock();
            let count = limit.saturating_sub(out.len()).min(state.incoming.len());
            out.extend(state.incoming.drain(..count));
        }
        fn flush(&mut self) -> usize {
            0
        }
        fn has_pending(&self) -> bool {
            !self.state.lock().incoming.is_empty()
        }
        fn waiter(&self) -> LinkWait {
            LinkWait::Local(self.wait.clone())
        }
        fn close(&mut self) {
            self.state.lock().closed = true;
        }
    }
    #[test]
    fn memory_uplink_preserves_raw_l2_broadcast_learning_and_teardown_without_paths() {
        let state = Arc::new(parking_lot::Mutex::new(State::default()));
        let wait = Arc::<LinkSignal>::default();
        let fabric = Fabric::new().unwrap();
        let n = crate::Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        use trames_shared::{HostProtocols, IoSignal, IoWake};
        #[derive(Default)]
        struct Task(HostProtocols);
        impl IoWake for Task {
            fn wake_io(&self, signal: &Arc<IoSignal>) {
                assert!(self.0.wake(signal));
            }
        }
        let task = Arc::<Task>::default();
        let target: Arc<dyn IoWake> = task.clone();
        task.0.register(n.protocol(), Arc::downgrade(&target));
        let progress = || {
            task.0
                .progress(&|| panic!("resident uplink opened a native descriptor"))
                .unwrap()
        };
        progress();
        assert!(!task.0.due());
        fabric
            .attach_link(
                Box::new(MemoryLink {
                    state: state.clone(),
                    wait: wait.clone(),
                }),
                false,
            )
            .unwrap();
        assert!(task.0.due());
        progress();
        assert!(task.0.due());
        progress();
        assert!(!task.0.due());
        assert!(task.0.external());
        let rejected = Arc::new(parking_lot::Mutex::new(State::default()));
        assert_eq!(
            fabric.attach_link(
                Box::new(MemoryLink {
                    state: rejected.clone(),
                    wait: wait.clone()
                }),
                false
            ),
            Err(NetError(16))
        );
        assert!(rejected.lock().closed);

        let raw = n.socket(17, 3, 3u16.to_be() as u32).unwrap();
        raw.bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
            .unwrap();
        let ours = [2, 0x54, 0x72, 0x61, 0, 2];
        let peer = [2, 9, 8, 7, 6, 5];
        let send = |dest, payload: &[u8]| {
            let frame = Frame::build(ours, dest, 0x88b5, payload);
            assert_eq!(
                raw.send_bytes(
                    &frame.0,
                    0,
                    Some(&crate::packet_socket::address(2, 0x88b5, 0, dest))
                ),
                Ok(frame.0.len())
            );
        };
        send(peer, b"unknown");
        assert_eq!(state.lock().sent.last().unwrap().0, None);
        progress();
        assert!(!task.0.due());
        state
            .lock()
            .incoming
            .push((3, Frame::build(peer, ours, 0x88b5, b"learn")));
        wait.wake();
        assert!(task.0.due());
        progress();
        assert!(state.lock().incoming.is_empty());
        assert!(wait.mirror.get().is_none());
        let mut received = false;
        while let Ok(packet) = raw.recv(2048, 0) {
            received |= &packet.data[14..] == b"learn";
        }
        assert!(received);
        send(peer, b"known");
        assert_eq!(state.lock().sent.last().unwrap().0, Some(3));
        send([255; 6], b"broadcast");
        assert_eq!(state.lock().sent.last().unwrap().0, None);
        drop(raw);
        drop(n);
        drop(fabric);
        assert!(state.lock().closed);
    }
}
