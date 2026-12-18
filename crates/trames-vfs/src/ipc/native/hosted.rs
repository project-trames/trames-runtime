// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted display adapter. Only this side creates OS pipes and exports FDs.
use super::*;
pub(super) use trames_platform::fd::OwnedFd as Right;
pub(super) use trames_shared::{NativePipe, NativeSocket};
pub(super) use trames_wayland::Server;
pub(super) fn connect(
    server: &Server,
    [pid, uid, gid]: [u32; 3],
    xwm: bool,
) -> Result<(u64, NativeSocket)> {
    let (token, stream) = if xwm {
        server.connect_xwm(pid, uid, gid).map(|s| (0, s))
    } else {
        server.connect(pid, uid, gid)
    }
    .map_err(io_errno)?;
    Ok((token, stream.into()))
}
pub(super) fn pipe_pair(_server: &Server) -> Result<(NativePipe, Right)> {
    let (reader, writer) = NativePipe::pair().map_err(io_errno)?;
    Ok((reader, writer.into_fd()))
}
pub(super) fn import(fd: Right) -> Result<Imported> {
    if NativePipe::is_pipe(&fd).map_err(io_errno)? {
        let pipe = NativePipe::import(fd).map_err(io_errno)?;
        if !pipe.writable().map_err(io_errno)? {
            return Err(Errno(95));
        }
        Ok(Imported::Pipe(pipe))
    } else {
        Ok(Imported::File(SharedFile::import(fd).map_err(io_errno)?))
    }
}
pub(super) fn surface_token(server: &Server, file: &SharedFile) -> Result<u64> {
    Ok(server
        .snapshot()
        .wsi_connections
        .get(&file.key())
        .ok_or(Errno(11))?
        .connection)
}
impl Outgoing {
    pub(super) fn image(&mut self, image: &native_images::ImageFile) -> Result<()> {
        self.retain(image.export())
    }
    pub(super) fn file(&mut self, file: SharedFile) -> Result<()> {
        self.retain(file.export())
    }
    fn retain(&mut self, export: io::Result<(Right, trames_shared::ExportLease)>) -> Result<()> {
        let (fd, lease) = export.map_err(io_errno)?;
        self.leases.try_reserve(1).map_err(|_| Errno(12))?;
        self.fds.push(fd);
        self.leases.push(lease);
        Ok(())
    }
}
#[derive(Default)]
pub(super) struct Interest {
    pub(super) subscription: Option<HostSubscription>,
    #[cfg(windows)]
    events: alloc::sync::Weak<HostEvents>,
}
impl Interest {
    pub(super) fn update(
        &mut self,
        needed: bool,
        fd: impl trames_platform::fd::AsFd,
        write: bool,
        events: &Arc<HostEvents>,
        signal: &Arc<IoSignal>,
    ) -> Result<()> {
        #[cfg(windows)]
        if !alloc::sync::Weak::ptr_eq(&self.events, &Arc::downgrade(events)) {
            self.subscription = None;
            self.events = Arc::downgrade(events);
        }
        if !needed {
            self.subscription = None;
        } else if let Some(subscription) = &self.subscription {
            subscription.rearm().map_err(io_errno)?;
        } else {
            self.subscription = Some(
                events
                    .subscribe(
                        fd.as_fd().try_clone_to_owned().map_err(io_errno)?,
                        write,
                        signal,
                    )
                    .map_err(io_errno)?,
            );
        }
        Ok(())
    }
}
