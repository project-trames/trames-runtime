// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest FUSE device endpoints and their daemon transport.
use super::*;
use trames_shared::Published;

mod mount;
pub(crate) use mount::ConnectionUse;
pub use mount::DirectoryReply;
pub(crate) use mount::Entry;
pub(crate) use mount::Leaf;
pub(super) use mount::ParentStep;
pub(crate) use mount::PathRetry;
pub(crate) use mount::{
    option_fd, prepare, AttributeChange, Directory, File, Metadata, Mounted, PathOperation,
};
pub(crate) use mount::{NamespaceAction, NamespaceTarget, PathPlan, PendingNamespace, XattrCall};
mod control;
pub(super) use control::{Abort, Controller};
mod transport;
pub use transport::{Caller, Connection, Request};

/// Only attached daemon file descriptions hold this reference. Outstanding
/// filesystem requests must wake up when the final daemon closes its device.
struct Daemon {
    connection: Arc<Connection>,
    mounted: alloc::sync::Weak<Mounted>,
}
/// Trusted, in-process implementation of the Linux FUSE operations. Called on
/// the submitting thread, without the transport queue locked. No device or
/// guest file descriptor is handed to the backend.
pub trait NativeFilesystem: Send + Sync {
    fn request(&self, opcode: u32, node: u64, body: &[u8]) -> core::result::Result<Vec<u8>, Errno>;
}

impl Vfs {
    /// Attach before starting guest tasks. The mount owns its backend until
    /// the last reference disappears, independent of the temporary device.
    pub fn mount_native(
        &mut self,
        target: &[u8],
        readonly: bool,
        backend: Arc<dyn NativeFilesystem>,
    ) -> Result<()> {
        let fd = self.open_at(AT_FDCWD, b"/dev/fuse", 2, 0)?;
        let result = (|| {
            let device = self.fuse_device(fd)?.ok_or(Errno(19))?;
            let opts = alloc::format!("fd={fd},rootmode=40755,user_id=0,group_id=0,allow_other");
            let flags =
                mounts::MS_NODEV | mounts::MS_NOSUID | if readonly { mounts::MS_RDONLY } else { 0 };
            self.mount(None, target, Some(b"fuse"), flags, Some(opts.as_bytes()))?;
            let connection = device.connection()?;
            let init = connection.read(8192)?;
            let mut reply = [0u8; 80];
            reply[..4].copy_from_slice(&80u32.to_le_bytes());
            reply[8..16].copy_from_slice(&init[8..16]);
            reply[16..20].copy_from_slice(&7u32.to_le_bytes());
            reply[20..24].copy_from_slice(&31u32.to_le_bytes());
            reply[36..40].copy_from_slice(&131072u32.to_le_bytes());
            connection.write(&reply)?;
            connection.native.set(backend).map_err(|_| Errno(16))
        })();
        self.close(fd)?;
        result
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.connection.native.get().is_none() {
            self.connection.abort();
        }
    }
}
pub struct Device {
    namespace: UserNamespace,
    daemon: Published<Arc<Daemon>>,
    attached: Arc<Readiness>,
    relay: Published<(Arc<IoSignal>, IoSubscription)>,
    reserved: core::sync::atomic::AtomicBool,
}
impl Device {
    pub(super) fn new(namespace: UserNamespace) -> Arc<Self> {
        Arc::new(Self {
            namespace,
            daemon: Published::new(),
            attached: Arc::default(),
            relay: Published::new(),
            reserved: Default::default(),
        })
    }
    fn reserve(&self) -> Result<()> {
        self.reserved
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| Errno(16))
    }
    fn install(self: &Arc<Self>, daemon: Arc<Daemon>) {
        let target: Arc<dyn IoWake> = self.clone();
        let wake = IoSignal::new(0, Arc::downgrade(&target));
        let sub = daemon.connection.subscribe(&wake);
        assert!(self.relay.set((wake, sub)).is_ok());
        assert!(self.daemon.set(daemon).is_ok());
        self.attached.notify_atomic();
    }
    #[cfg(test)]
    fn connect(self: &Arc<Self>, caller: Caller) -> Result<Arc<Connection>> {
        self.reserve()?;
        let connection = Connection::new(caller);
        self.install(Arc::new(Daemon {
            connection: connection.clone(),
            mounted: Default::default(),
        }));
        Ok(connection)
    }
    pub fn attach_clone(self: &Arc<Self>, original: &Self) -> Result<()> {
        if self.daemon.get().is_some() || self.namespace != original.namespace {
            return Err(Errno(22));
        }
        let daemon = original.daemon.get().ok_or(Errno(22))?.clone();
        self.reserve().map_err(|_| Errno(22))?;
        self.install(daemon);
        Ok(())
    }
    pub(super) fn connection(&self) -> Result<&Connection> {
        self.daemon
            .get()
            .map(|d| d.connection.as_ref())
            .ok_or(Errno(1))
    }
    pub(crate) fn notification(&self, v: &Vfs, bytes: &[u8]) -> Result<Option<Metadata>> {
        let daemon = self.daemon.get().ok_or(Errno(1))?;
        mount::prepare_notification(v, &daemon.connection, bytes)
    }
    pub(super) fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.connection().map_or((8, [0; 2]), |c| c.poll(events))
    }
    pub(super) fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.attached.subscribe(signal)
    }
}
impl IoWake for Device {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        signal.reset();
        self.attached.notify_atomic();
    }
}
impl Vfs {
    pub fn fuse_device(&self, fd: u32) -> Result<Option<Arc<Device>>> {
        let desc = self.descriptor(fd)?;
        let open = desc.open.borrow();
        Ok(match &open.control {
            Some(events::SharedControl::Fuse(device)) => Some(device.clone()),
            _ => None,
        })
    }
}

pub const CLONE: u32 = 0x8004_e500;
impl Vfs {
    pub fn fuse_clone(
        &self,
        fd: u32,
        address: u64,
        memory: &impl trames_memory::CpuMemory,
    ) -> Result<u64> {
        let descriptor = self.descriptor(fd)?;
        let open = descriptor.open.borrow();
        if open.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        open.check_device_ioctl(CLONE)?;
        let Some(events::SharedControl::Fuse(to)) = &open.control else {
            return Err(Errno(25));
        };
        let to = to.clone();
        drop(open);
        let source = u32::from_le_bytes(memory.read_array(address).map_err(|_| Errno(14))?);
        let descriptor = self.descriptor(source).map_err(|_| Errno(22))?;
        let open = descriptor.open.borrow();
        if open.flags.get() & O_PATH != 0 {
            return Err(Errno(22));
        }
        let Some(events::SharedControl::Fuse(from)) = &open.control else {
            return Err(Errno(22));
        };
        let from = from.clone();
        drop(open);
        to.attach_clone(&from)?;
        Ok(0)
    }
}

#[cfg(test)]
mod tests;
