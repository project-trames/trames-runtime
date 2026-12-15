// SPDX-License-Identifier: GPL-3.0-or-later
//! Flatten actual native socket events into the existing executor wait set.
//! IOCP queues cannot themselves be nested as waitable handles on Windows.
use super::*;
use alloc::sync::Weak;
use std::sync::Mutex;
use trames_platform::{
    fd::{AsRawFd, OwnedFd},
    socket_events::SocketEvents,
    NotifyReceiver, NotifySender,
};
pub(super) struct WaitFd {
    pub fd: HostFd,
    pub observer: Arc<Mutex<SocketEvents>>,
}
enum Source {
    Socket { fd: WaitFd, write: bool },
    Wake(Arc<NotifyReceiver>),
}
/// Own the actual original resource while its outer registration is live.
pub struct WireSource {
    source: Source,
    signal: Arc<IoSignal>,
}
impl WireSource {
    pub(crate) fn drain(&self) {
        let _ = self.sample();
    }
    fn sample(&self) -> io::Result<()> {
        match &self.source {
            Source::Wake(receiver) => receiver.clear(),
            Source::Socket { fd, write } => {
                fd.observer.lock().unwrap().sample()?;
                let mut poll = trames_platform::pollfd {
                    fd: fd.fd.as_raw_fd(),
                    events: if *write {
                        trames_platform::POLLOUT
                    } else {
                        trames_platform::POLLIN
                    },
                    revents: 0,
                };
                // Deciding level check on the original socket, after resetting
                // its one shared observer. Subsequent I/O re-enables Winsock edges.
                let ready = unsafe { trames_platform::poll(&mut poll, 1, 0) };
                if ready < 0 {
                    return Err(io::Error::last_os_error());
                }
                if ready > 0 {
                    self.signal.notify();
                }
                Ok(())
            }
        }
    }
    pub(crate) fn fd(&self) -> io::Result<OwnedFd> {
        match &self.source {
            Source::Wake(receiver) => receiver.as_fd().try_clone_to_owned(),
            Source::Socket { fd, .. } => fd.observer.lock().unwrap().duplicate(),
        }
    }
}
pub struct WireWait {
    sources: Mutex<Vec<Weak<WireSource>>>,
    wake: Arc<WireSource>,
    notify: NotifySender,
    target: Arc<dyn IoWake>,
}
impl WireWait {
    pub fn new() -> io::Result<Arc<Self>> {
        let (receiver, notify) = trames_platform::notification()?;
        let target: Arc<dyn IoWake> = Arc::new(NoWake);
        Ok(Arc::new(Self {
            sources: Mutex::default(),
            wake: Arc::new(WireSource {
                source: Source::Wake(Arc::new(receiver)),
                signal: IoSignal::new(0, Arc::downgrade(&target)),
            }),
            notify,
            target,
        }))
    }
    pub fn sources(&self) -> Vec<Arc<WireSource>> {
        let mut sources = self.sources.lock().unwrap();
        let mut live = vec![self.wake.clone()];
        sources.retain(|source| {
            if let Some(source) = source.upgrade() {
                live.push(source);
                true
            } else {
                false
            }
        });
        live
    }
    pub(crate) fn drain(&self) {
        for source in self.sources() {
            source.drain();
        }
    }
    pub fn wake(&self) {
        let _ = self.notify.notify();
    }
    pub(super) fn subscribe(&self, fd: WaitFd, write: bool) -> io::Result<Interest> {
        let signal = IoSignal::new(0, Arc::downgrade(&self.target));
        let source = Arc::new(WireSource {
            source: Source::Socket { fd, write },
            signal: signal.clone(),
        });
        source.sample()?;
        self.sources.lock().unwrap().push(Arc::downgrade(&source));
        Ok(Interest { signal, source })
    }
}
pub(super) struct Interest {
    pub signal: Arc<IoSignal>,
    source: Arc<WireSource>,
}
impl Interest {
    pub fn rearm(&self) -> io::Result<()> {
        self.source.sample()
    }
}
