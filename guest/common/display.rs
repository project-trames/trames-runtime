// SPDX-License-Identifier: GPL-3.0-or-later
//! Device adapter only. The VFS owns descriptor rights, readiness and all
//! AF_UNIX queues. Published pages stay pinned until the last peer lease.
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use trames_shared::{
    collections::CatalogMap,
    display_wire as wire, io,
    state::{Catalog, Slot},
    Mapping, Published, Readiness, SharedFile,
};
use trames_vfs::{DisplayDevice, DisplayPort, DisplayRight};
use trames_vulkan::transport::Connector;
static DISPLAY: Published<Arc<Device>> = Published::new();

pub(super) fn attach(
    vfs: &mut trames_vfs::Vfs,
    uid: u32,
    gid: u32,
    env: &mut Vec<alloc::string::String>,
) -> Result<(), trames_vfs::Errno> {
    if super::word(36) != wire::VERSION {
        return Ok(());
    }
    let link = super::gpu::connector().ok_or(trames_vfs::Errno(19))?;
    let device = Arc::new(Device {
        link,
        next: AtomicU64::new(1),
        pins: Catalog::default(),
    });
    use trames_vfs::{Credentials, Errno, AT_FDCWD};
    let default = alloc::format!("/run/user/{uid}");
    let directory = env
        .iter()
        .find_map(|v| v.strip_prefix("XDG_RUNTIME_DIR="))
        .filter(|v| v.starts_with('/'))
        .map(alloc::string::String::from)
        .unwrap_or_else(|| default.clone());
    if directory == default {
        for parent in [b"/run".as_slice(), b"/run/user"] {
            match vfs.mkdir_at(AT_FDCWD, parent, 0o755) {
                Ok(()) | Err(Errno(17)) => (),
                Err(e) => return Err(e),
            }
        }
        match vfs.mkdir_at(AT_FDCWD, directory.as_bytes(), 0o700) {
            Ok(()) => vfs.chown_at(AT_FDCWD, directory.as_bytes(), uid, gid, true)?,
            Err(Errno(17)) => (),
            Err(e) => return Err(e),
        }
    }
    let saved = core::mem::replace(&mut vfs.credentials, Credentials::user(uid, gid));
    let result = vfs.enable_display_device(directory.as_bytes(), device.clone());
    vfs.credentials = saved;
    let session = result?;
    env.retain(|v| !v.starts_with("XDG_RUNTIME_DIR="));
    env.push(alloc::format!("XDG_RUNTIME_DIR={directory}"));
    if !env.iter().any(|v| v.starts_with("WAYLAND_DISPLAY=")) {
        env.push("WAYLAND_DISPLAY=wayland-0".into());
    }
    assert!(device.link.bind_display(session));
    assert!(DISPLAY.set(device).is_ok());
    Ok(())
}
pub(super) fn retire() {
    let Some(d) = DISPLAY.get() else { return };
    if let Ok((_, ids)) = d.link.display(wire::RETIRED, 0, &mut [0; 16], &[]) {
        for chunk in ids.chunks_exact(8) {
            let id = u64::from_le_bytes(chunk.try_into().unwrap());
            drop(d.pins.edit(|pins| pins.remove(&id)));
        }
    }
}

struct Device {
    link: Arc<Connector>,
    next: AtomicU64,
    pins: Catalog<CatalogMap<u64, Arc<Mapping>>>,
}
type Stream = Arc<dyn DisplayPort>;
fn err(n: i32) -> io::Error {
    io::Error::from_raw_os_error(n)
}
fn take_word(input: &mut &[u8]) -> io::Result<u64> {
    let (n, tail) = input.split_at_checked(8).ok_or_else(|| err(5))?;
    *input = tail;
    Ok(u64::from_le_bytes(n.try_into().unwrap()))
}
impl Device {
    fn export(&self, port: u64, file: &SharedFile) -> io::Result<Handle> {
        let mut args = [0; 16];
        let size = file.len();
        args[0] = size as u64;
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .map_err(|_| err(75))?;
        args[1] = id;
        (args[2], args[3]) = file.key();
        let mut pages = Vec::new();
        if size != 0 {
            let map = Arc::new(file.map(0, size)?);
            pages
                .try_reserve_exact(map.page_count() * 8)
                .map_err(|_| err(12))?;
            for i in 0..map.page_count() {
                let page = map.page_pointer(i).ok_or_else(|| err(5))?;
                let offset = (page as u64)
                    .checked_sub(super::DIRECT)
                    .ok_or_else(|| err(14))?;
                pages.extend_from_slice(&offset.to_le_bytes());
            }
            self.pins.edit(|pins| pins.insert(id, map.clone()));
        }
        match self.link.display(wire::MAP, port, &mut args, &pages) {
            Ok((token, _)) => Ok(Handle(token, self.link.clone())),
            Err(e) => {
                drop(self.pins.edit(|pins| pins.remove(&id)));
                Err(e)
            }
        }
    }
}
impl DisplayDevice for Device {
    fn connect(&self, ids: [u32; 3], xwm: bool) -> io::Result<(u64, Stream)> {
        let mut a = [0; 16];
        a[..3].copy_from_slice(&ids.map(u64::from));
        a[3] = u64::from(xwm);
        let (id, _) = self.link.display(wire::CONNECT, 0, &mut a, &[])?;
        Ok((a[0], Port::open(id, &self.link)))
    }
    fn pipe_pair(&self) -> io::Result<(Stream, Stream)> {
        let mut a = [0; 16];
        let (id, _) = self.link.display(wire::PIPE, 0, &mut a, &[])?;
        Ok((Port::open(id, &self.link), Port::open(a[0], &self.link)))
    }
    fn surface_token(&self, file: &SharedFile) -> io::Result<u64> {
        let mut a = [0; 16];
        (a[0], a[1]) = file.key();
        Ok(self.link.display(wire::SURFACE, 0, &mut a, &[])?.0)
    }
    // Completion IRQs deliver changes directly to the subscribed endpoints.
    fn dispatch(&self) {}
}

struct Handle(u64, Arc<Connector>);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.1.display(wire::CLOSE, self.0, &mut [0; 16], &[]);
    }
}
#[derive(Default)]
struct Pending {
    handles: Vec<Handle>,
    tokens: Vec<u8>,
}
struct Port {
    handle: Handle,
    blocked: [AtomicU64; 2],
    pending: Slot<Option<Pending>>,
}
impl Port {
    fn open(id: u64, link: &Arc<Connector>) -> Stream {
        Arc::new(Self {
            handle: Handle(id, link.clone()),
            blocked: core::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            pending: Slot::default(),
        })
    }
    fn exchange(
        &self,
        write: bool,
        args: &mut [u64; 16],
        data: &[u8],
    ) -> io::Result<(usize, Vec<u8>)> {
        let Handle(id, link) = &self.handle;
        let slot = wire::slot(*id, write);
        let before = link.generation(slot);
        if self.blocked[write as usize].load(Ordering::Acquire) == before {
            return Err(err(11));
        }
        let result = link.display(
            if write { wire::SEND } else { wire::RECEIVE },
            *id,
            args,
            data,
        );
        // A completion can arrive on another CPU before we subscribe.
        self.blocked[write as usize].store(
            if result.is_ok() {
                before.wrapping_sub(1)
            } else {
                before
            },
            Ordering::Release,
        );
        result.map(|(n, b)| (n as usize, b))
    }
}
impl DisplayPort for Port {
    fn send_msg(&self, bytes: &[u8], rights: &[DisplayRight]) -> io::Result<usize> {
        if rights.is_empty() {
            return Ok(self.exchange(true, &mut [0; 16], bytes)?.0);
        }
        let mut pending = if let Some(saved) = self.pending.take() {
            saved
        } else {
            let device = DISPLAY.get().ok_or_else(|| err(19))?;
            let mut saved = Pending::default();
            for right in rights {
                let token = match right {
                    DisplayRight::File(file) => {
                        let handle = device.export(self.handle.0, file)?;
                        let token = handle.0;
                        saved.handles.push(handle);
                        token
                    }
                    DisplayRight::PipeWriter(p) => {
                        let port = (p.as_ref() as &dyn core::any::Any)
                            .downcast_ref::<Port>()
                            .ok_or_else(|| err(9))?;
                        port.handle.0
                    }
                    DisplayRight::Image(_) => return Err(err(95)),
                };
                saved.tokens.extend_from_slice(&token.to_le_bytes());
            }
            saved
        };
        let mut a = [0; 16];
        a[0] = rights.len() as u64;
        pending.tokens.extend_from_slice(bytes);
        let result = self.exchange(true, &mut a, &pending.tokens);
        if result
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock)
        {
            pending.tokens.truncate(rights.len() * 8);
            self.pending.replace(Some(pending));
        }
        Ok(result?.0)
    }
    fn rcv_msg(&self, bytes: &mut [u8], rights: &mut VecDeque<DisplayRight>) -> io::Result<usize> {
        let mut a = [0; 16];
        a[0] = bytes.len() as u64;
        let (n, data) = self.exchange(false, &mut a, &[])?;
        let mut rest = data.as_slice();
        for _ in 0..a[0] {
            let kind = take_word(&mut rest)?;
            let value = take_word(&mut rest)?;
            rights.push_back(match kind {
                wire::FILE => {
                    let (payload, tail) = rest
                        .split_at_checked(value as usize)
                        .ok_or_else(|| err(5))?;
                    rest = tail;
                    let file = trames_memory::anonymous_file(Default::default())?;
                    if file.write_at(0, payload)? != payload.len() {
                        return Err(err(28));
                    }
                    DisplayRight::File(file)
                }
                wire::WRITER => DisplayRight::PipeWriter(Port::open(value, &self.handle.1)),
                _ => return Err(err(5)),
            });
        }
        if n != rest.len() || n > bytes.len() {
            return Err(err(5));
        }
        bytes[..n].copy_from_slice(rest);
        Ok(n)
    }
    fn changes(&self, write: bool) -> &Arc<Readiness> {
        self.handle.1.changes(wire::slot(self.handle.0, write))
    }
    fn ready(&self, write: bool) -> bool {
        self.blocked[write as usize].load(Ordering::Acquire)
            != self.handle.1.generation(wire::slot(self.handle.0, write))
    }
}
