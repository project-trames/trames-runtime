// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident display device boundary. The peer owns the original Wayland
//! server. These objects stay in the kernel. A device must translate them to
//! leased resources before publishing a descriptor to the other side.
use super::*;
use trames_shared::Readiness;

pub(super) type Server = Arc<dyn DisplayDevice>;
pub(super) type NativeSocket = Arc<dyn DisplayPort>;
pub(super) type Right = DisplayRight;

/// Capabilities accompany only the first accepted byte, including on a
/// partial send. Closing a Linux fd cannot retarget a queued capability.
#[derive(Clone)]
pub enum DisplayRight {
    File(SharedFile),
    Image(Arc<dyn trames_graphics::Image>),
    PipeWriter(Arc<dyn DisplayPort>),
}

/// Nonblocking byte stream. WouldBlock accepts no bytes or rights. On a
/// positive send the device retains its own rights until consumption or
/// teardown. The last reference closes the corresponding device endpoint.
/// Notify the appropriate direction on progress, error and peer closure.
pub trait DisplayPort: core::any::Any + Send + Sync {
    fn send_msg(&self, bytes: &[u8], rights: &[DisplayRight]) -> io::Result<usize>;
    fn rcv_msg(&self, bytes: &mut [u8], rights: &mut VecDeque<DisplayRight>) -> io::Result<usize>;
    fn changes(&self, write: bool) -> &Arc<Readiness>;
    fn ready(&self, write: bool) -> bool;
}

/// A single granted device for one display namespace. Connection allocation
/// is local. Transport backpressure is handled by the resulting port.
pub trait DisplayDevice: Send + Sync {
    fn connect(&self, credentials: [u32; 3], xwm: bool) -> io::Result<(u64, Arc<dyn DisplayPort>)>;
    fn pipe_pair(&self) -> io::Result<(Arc<dyn DisplayPort>, Arc<dyn DisplayPort>)>;
    fn surface_token(&self, file: &SharedFile) -> io::Result<u64>;
    fn dispatch(&self);
}

pub(super) fn connect(server: &Server, ids: [u32; 3], xwm: bool) -> Result<(u64, NativeSocket)> {
    server.connect(ids, xwm).map_err(io_errno)
}
pub(super) fn surface_token(server: &Server, file: &SharedFile) -> Result<u64> {
    server.surface_token(file).map_err(io_errno)
}
pub(super) fn pipe_pair(server: &Server) -> Result<(NativePipe, Right)> {
    let (reader, writer) = server.pipe_pair().map_err(io_errno)?;
    Ok((NativePipe(reader), Right::PipeWriter(writer)))
}
pub(super) fn import(right: Right) -> Result<Imported> {
    match right {
        Right::File(file) => Ok(Imported::File(file)),
        Right::PipeWriter(port) => Ok(Imported::Pipe(NativePipe(port))),
        // A device image is not an arbitrary readable file.
        Right::Image(_) => Err(Errno(95)),
    }
}
impl Outgoing {
    pub(super) fn image(&mut self, image: &native_images::ImageFile) -> Result<()> {
        self.fds.push(Right::Image(image.image()));
        Ok(())
    }
    pub(super) fn file(&mut self, file: SharedFile) -> Result<()> {
        self.fds.push(Right::File(file));
        Ok(())
    }
}

pub(super) struct NativePipe(NativeSocket);
impl core::ops::Deref for NativePipe {
    type Target = NativeSocket;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Read for NativePipe {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let mut rights = VecDeque::new();
        let n = self.rcv_msg(bytes, &mut rights)?;
        if !rights.is_empty() {
            return Err(io::Error::from_raw_os_error(22));
        }
        Ok(n)
    }
}
impl Write for NativePipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.send_msg(bytes, &[])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Interest(Option<IoSubscription>);
impl Interest {
    pub(super) fn update(
        &mut self,
        needed: bool,
        port: &NativeSocket,
        write: bool,
        _: &(),
        signal: &Arc<IoSignal>,
    ) -> Result<()> {
        if !needed {
            self.0 = None;
        } else {
            if self.0.is_none() {
                self.0 = Some(port.changes(write).subscribe(signal));
            }
            // Also recheck after a full batch. An already-readable device
            // need not send another edge for data beyond that batch.
            if port.ready(write) {
                signal.notify();
            }
        }
        Ok(())
    }
}
impl Vfs {
    pub fn enable_display_device(
        &mut self,
        directory: &[u8],
        device: Arc<dyn DisplayDevice>,
    ) -> Result<DisplaySession> {
        self.attach_display(directory, |vfs| Ok(Services::new(vfs, device)?))
    }
}
