// SPDX-License-Identifier: GPL-3.0-or-later
//! Device adapter only. The VFS owns descriptor rights, readiness and all
//! AF_UNIX queues. Published pages stay pinned until the last peer lease.
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use trames_shared::{
    collections::CatalogMap,
    display_wire as wire, io,
    state::{Catalog, Slot},
    LogicalSize, Mapping, Published, Readiness, SharedFile,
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
        routes: Catalog::default(),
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
pub(super) fn events(page: &wire::EventPage, groups: u64) {
    let Some(d) = DISPLAY.get() else { return };
    page.take(groups, |id| d.deliver(id));
    if groups & (1 << wire::SPILL) != 0 {
        if let Ok((_, ids)) = d.link.display(wire::OVERFLOW, 0, &mut [0; 16], &[]) {
            for chunk in ids.chunks_exact(8) {
                d.deliver(u64::from_le_bytes(chunk.try_into().unwrap()));
            }
        }
    }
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
    pins: Catalog<CatalogMap<u64, Arc<Grant>>>,
    routes: Catalog<CatalogMap<u64, Arc<Notice>>>,
}
// Only changes to exported inodes advance this generation. Never map
// pages, take a device gate or ring the doorbell inside a resize callback.
static RESIZED: AtomicU64 = AtomicU64::new(0);
struct Grant {
    port: u64,
    file: SharedFile,
    size: LogicalSize,
    sent: AtomicU64,
    pin: Slot<Option<Mapping>>,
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
    fn deliver(&self, id: u64) {
        if let Some(route) = self.routes.with_snapshot(|r| r.get(&id).cloned()) {
            route.epoch.fetch_add(1, Ordering::Release);
            route.ready.notify_atomic();
        } else if self.pins.with_snapshot(|pins| pins.contains_key(&id)) {
            drop(self.pins.edit(|pins| pins.remove(&id)));
        }
        // Late notifications for closed ports cannot address a new object.
    }

    fn reserve(&self, count: u64) -> io::Result<u64> {
        self.next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                v.checked_add(count)
            })
            .map_err(|_| err(75))
    }

    fn map(file: &SharedFile, size: usize) -> io::Result<(Option<Mapping>, Vec<u8>)> {
        let mut pages = Vec::new();
        if size != 0 {
            let map = file.map(0, size)?;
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
            return Ok((Some(map), pages));
        }
        Ok((None, pages))
    }
    // The VFS owns a single writer per outgoing stream. An immutable
    // catalog snapshot holds each loan through the reply, even if the
    // compositor releases the last buffer on another CPU in the meantime.
    fn refresh(&self, port: u64) -> io::Result<()> {
        self.pins.with_snapshot(|pins| {
            for (&id, grant) in pins.iter() {
                if grant.port != port {
                    continue;
                }
                let revision = grant.size.revision();
                if revision == grant.sent.load(Ordering::Relaxed) {
                    continue;
                }
                let size = grant.file.len();
                let (pin, pages) = Self::map(&grant.file, size)?;
                let mut args = [0; 16];
                args[0] = size as u64;
                args[1] = id;
                self.link.display(wire::RESIZE, port, &mut args, &pages)?;
                drop(grant.pin.replace(pin));
                grant.sent.store(revision, Ordering::Relaxed);
            }
            Ok(())
        })
    }
    fn export(&self, port: u64, file: &SharedFile) -> io::Result<Handle> {
        let mut args = [0; 16];
        let observer = LogicalSize::new(0);
        observer.follow(&file.logical_size()).map_err(|_| err(5))?;
        observer.on_change(|| {
            RESIZED.fetch_add(1, Ordering::Release);
        });
        let revision = observer.revision();
        let size = file.len();
        args[0] = size as u64;
        let id = self.reserve(1)?;
        if super::word(37) != 0 {
            args[wire::EVENT] = id;
        }
        args[1] = id;
        (args[2], args[3]) = file.key();
        let (pin, pages) = Self::map(file, size)?;
        let grant = Arc::new(Grant {
            port,
            file: file.clone(),
            size: observer,
            sent: AtomicU64::new(revision),
            pin: Slot::new(pin),
        });
        self.pins.edit(|pins| pins.insert(id, grant.clone()));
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
        let reader = Port::open_reader(wire::CONNECT, &mut a, &self.link)?;
        Ok((a[0], reader))
    }
    fn pipe_pair(&self) -> io::Result<(Stream, Stream)> {
        let mut a = [0; 16];
        let reader = Port::open_reader(wire::PIPE, &mut a, &self.link)?;
        Ok((reader, Port::writer(a[0], &self.link)?))
    }
    fn surface_token(&self, file: &SharedFile) -> io::Result<u64> {
        let mut a = [0; 16];
        let key = file.key();
        // Only MAP can associate a local file with a compositor surface.
        // Pins precede MAP and outlive host retirement. An absent key is
        // conclusive, but a live grant still needs host authentication.
        if !self
            .pins
            .with_snapshot(|pins| pins.iter().any(|(_, grant)| grant.file.key() == key))
        {
            return Err(err(11));
        }
        (a[0], a[1]) = key;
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
#[derive(Default)]
struct Notice {
    epoch: AtomicU64,
    ready: Arc<Readiness>,
}

// Register before CONNECT or PIPE. Even a callback before the reply
// reaches the initiating CPU advances the correct generation.
struct Routes {
    first: u64,
    notices: [Arc<Notice>; 2],
}
impl Routes {
    fn new() -> io::Result<Option<Self>> {
        if super::word(37) == 0 {
            return Ok(None);
        }
        let d = DISPLAY.get().ok_or_else(|| err(19))?;
        let first = d.reserve(2)?;
        let notices: [Arc<Notice>; 2] = Default::default();
        d.routes.edit(|r| {
            r.insert(first, notices[0].clone());
            r.insert(first + 1, notices[1].clone());
        });
        Ok(Some(Self { first, notices }))
    }
}
impl Drop for Routes {
    fn drop(&mut self) {
        if let Some(d) = DISPLAY.get() {
            d.routes.edit(|r| {
                r.remove(&self.first);
                r.remove(&(self.first + 1));
            });
        }
    }
}

struct Port {
    handle: Handle,
    routes: Option<Routes>,
    blocked: [AtomicU64; 2],
    pending: Slot<Option<Pending>>,
    sizes: AtomicU64,
}
impl Port {
    fn open_reader(op: u64, args: &mut [u64; 16], link: &Arc<Connector>) -> io::Result<Stream> {
        let routes = Routes::new()?;
        let before: [u64; wire::PORT_SLOTS] = if let Some(r) = &routes {
            args[wire::EVENT] = r.first;
            [0; wire::PORT_SLOTS]
        } else {
            // Older monitors only return a slot after connection.
            core::array::from_fn(|i| link.generation(wire::slot(i as u64, false)))
        };
        args[wire::READ_HINT] = wire::WATCH_READ;
        let (id, _) = link.display(op, 0, args, &[])?;
        let blocked = if args[wire::READ_HINT] == wire::READ_ARMED {
            before[id as usize % wire::PORT_SLOTS]
        } else {
            u64::MAX
        };
        Ok(Self::open(Handle(id, link.clone()), routes, blocked))
    }
    fn writer(id: u64, link: &Arc<Connector>) -> io::Result<Stream> {
        let handle = Handle(id, link.clone());
        Ok(Self::open(handle, Routes::new()?, u64::MAX))
    }
    fn open(handle: Handle, routes: Option<Routes>, read_blocked: u64) -> Stream {
        Arc::new(Self {
            handle,
            routes,
            blocked: [AtomicU64::new(read_blocked), AtomicU64::new(u64::MAX)],
            pending: Slot::default(),
            sizes: AtomicU64::new(RESIZED.load(Ordering::Relaxed)),
        })
    }
    fn generation(&self, write: bool) -> u64 {
        match &self.routes {
            Some(r) => r.notices[write as usize].epoch.load(Ordering::Acquire),
            None => self.handle.1.generation(wire::slot(self.handle.0, write)),
        }
    }
    fn exchange(
        &self,
        write: bool,
        args: &mut [u64; 16],
        data: &[u8],
    ) -> io::Result<(usize, Vec<u8>)> {
        let Handle(id, link) = &self.handle;
        let before = self.generation(write);
        if let Some(r) = &self.routes {
            args[wire::EVENT] = r.first + u64::from(write);
        }
        if self.blocked[write as usize].load(Ordering::Acquire) == before {
            return Err(err(11));
        }
        if write {
            let sizes = RESIZED.load(Ordering::Acquire);
            if self.sizes.load(Ordering::Relaxed) != sizes {
                DISPLAY.get().ok_or_else(|| err(19))?.refresh(*id)?;
                self.sizes.store(sizes, Ordering::Relaxed);
            }
        }
        if !write {
            args[wire::READ_HINT] = wire::WATCH_READ;
        }
        let result = link.display(
            if write { wire::SEND } else { wire::RECEIVE },
            *id,
            args,
            data,
        );
        // A completion can arrive on another CPU before we subscribe.
        let waiting = match &result {
            Ok(_) => !write && args[wire::READ_HINT] == wire::READ_ARMED,
            Err(e) => e.raw_os_error() == Some(11),
        };
        self.blocked[write as usize].store(
            if waiting {
                before
            } else {
                before.wrapping_sub(1)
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
        // The bridge retries the same packet until a positive send. Keep
        // completed exports across a busy later file or pool refresh as
        // well as socket backpressure. Never publish a second lease for
        // an already exported prefix.
        let mut pending = self.pending.take().unwrap_or_default();
        let mut prepared = pending.tokens.len();
        let result = (|| {
            let device = DISPLAY.get().ok_or_else(|| err(19))?;
            for right in &rights[prepared / 8..] {
                let token = match right {
                    DisplayRight::File(file) => {
                        let handle = device.export(self.handle.0, file)?;
                        let token = handle.0;
                        pending.handles.push(handle);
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
                pending.tokens.extend_from_slice(&token.to_le_bytes());
                prepared = pending.tokens.len();
            }
            let mut a = [0; 16];
            a[0] = rights.len() as u64;
            pending.tokens.extend_from_slice(bytes);
            self.exchange(true, &mut a, &pending.tokens)
        })();
        if result.as_ref().is_err_and(|e| {
            e.kind() == io::ErrorKind::WouldBlock
                || trames_shared::ResourcePending::detail(e).is_some()
        }) {
            pending.tokens.truncate(prepared);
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
                wire::WRITER => DisplayRight::PipeWriter(Port::writer(value, &self.handle.1)?),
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
        match &self.routes {
            Some(r) => &r.notices[write as usize].ready,
            None => self.handle.1.changes(wire::slot(self.handle.0, write)),
        }
    }
    fn ready(&self, write: bool) -> bool {
        self.blocked[write as usize].load(Ordering::Acquire) != self.generation(write)
    }
}
