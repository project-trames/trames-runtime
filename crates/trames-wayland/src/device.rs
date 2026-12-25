// SPDX-License-Identifier: GPL-3.0-or-later
//! Native end of a granted display. Only the compositor owns protocol
//! objects. Poll its client ends in the same wait as its server ends.
use crate::{Server, ShmBuffer};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, RwLock, Weak,
    },
};
use trames_platform::fd::{AsFd, AsRawFd, OwnedFd};
use trames_shared::{
    display_wire as wire, NativePipe, NativeSocket, SharedFile, MAX_BYTES_OUT, MAX_FDS_OUT,
};

/// The monitor owns the ring and revokes delivery before unmapping it.
pub trait Events: Send + Sync {
    fn post(&self, item: wire::WakeItem);
    fn overflow(&self, out: &mut Vec<u8>) -> io::Result<()>;
}

pub(crate) struct Watch {
    fd: OwnedFd,
    event: i16,
    events: Arc<dyn Events>,
    token: u64,
    armed: AtomicBool,
}
impl Watch {
    pub(crate) fn fire(&self) {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.events.post(wire::WakeItem::wake(self.token));
        }
    }
}
#[derive(Default)]
pub(crate) struct Watches(OnceLock<Mutex<BTreeMap<usize, Weak<Watch>>>>);
impl Watches {
    pub(crate) fn arm(&self, w: &Arc<Watch>) -> bool {
        if w.armed.load(Ordering::Acquire) {
            return false;
        }
        let mut map = self.0.get_or_init(Default::default).lock().unwrap();
        map.insert(Arc::as_ptr(w).addr(), Arc::downgrade(w));
        w.armed.store(true, Ordering::Release);
        true
    }
    pub(crate) fn prepare(&self, fds: &mut Vec<libc::pollfd>) -> Vec<Arc<Watch>> {
        let mut active = Vec::new();
        let Some(watches) = self.0.get() else {
            return active;
        };
        watches.lock().unwrap().retain(|_, weak| {
            let Some(w) = weak.upgrade() else {
                return false;
            };
            if !w.armed.load(Ordering::Acquire) {
                return false;
            }
            fds.push(libc::pollfd {
                fd: w.fd.as_raw_fd(),
                events: w.event,
                revents: 0,
            });
            active.push(w);
            true
        });
        active
    }
}
/// Read only validated RAM offsets. Implementations must revoke access
/// before unmapping the VM, including callbacks already in progress.
pub trait Memory: Send + Sync {
    fn capacity(&self) -> usize;
    fn read_pages(&self, pages: &[usize], offset: usize, dst: &mut [u8]) -> io::Result<()>;
}
type Key = (u64, u64);
struct Loans {
    memory: Arc<dyn Memory>,
    events: Arc<dyn Events>,
    keys: Mutex<BTreeMap<Key, Key>>,
    live: Mutex<BTreeMap<u64, Weak<Scatter>>>,
}
struct Scatter {
    id: u64,
    key: Key,
    client: u64,
    pages: RwLock<Pages>,
    loans: Arc<Loans>,
}
struct Pages {
    len: usize,
    offsets: Vec<usize>,
}
impl Drop for Scatter {
    fn drop(&mut self) {
        self.loans.live.lock().unwrap().remove(&self.id);
        self.loans.keys.lock().unwrap().remove(&self.key);
        self.loans.events.post(wire::WakeItem::wake(self.id));
    }
}
// Keep the native inode sparse. Never shrink its storage while earlier
// native views exist. The grant itself is authoritative for all DMA reads.
pub(crate) fn pool_contains(file: &SharedFile, end: usize) -> bool {
    let Some(view) = file.attachment::<Arc<Scatter>>() else {
        return end <= file.len();
    };
    let len = view.pages.read().unwrap().len;
    end <= len && (end <= file.len() || file.set_len(len).is_ok())
}

impl ShmBuffer {
    /// A pool descriptor can precede the pixel writes by many frames. Read
    /// just the committed buffer on acquisition, never the entire pool on send.
    pub(crate) fn acquire_pixels(self: &Arc<Self>) -> io::Result<Arc<Self>> {
        let Some(view) = self.file.attachment::<Arc<Scatter>>() else {
            return Ok(self.clone());
        };
        let copy = SharedFile::anonymous()?;
        let len = self.mapping.len();
        copy.set_len(len)?;
        let mapping = copy.map(0, len)?;
        // SAFETY: this new mapping is private until the completed scene
        // lease is returned. A later commit cannot overwrite this frame.
        unsafe {
            mapping.with_write(0, len, |dst| {
                // A replacement acknowledges the old pins only once all
                // frame reads using those offsets have finished.
                let pages = view.pages.read().unwrap();
                if self
                    .offset
                    .checked_add(len)
                    .is_none_or(|end| end > pages.len)
                {
                    return Err(invalid());
                }
                view.loans
                    .memory
                    .read_pages(&pages.offsets, self.offset, dst)
            })?;
        }
        Ok(Arc::new(Self {
            id: self.id,
            file: copy,
            mapping,
            offset: 0,
            width: self.width,
            height: self.height,
            stride: self.stride,
            alpha: self.alpha,
        }))
    }
}

enum Resource {
    Client(u64, NativeSocket),
    Reader(Mutex<NativePipe>),
    Writer(Mutex<NativePipe>),
    Export(u64, SharedFile),
    Image(Arc<dyn trames_graphics::Image>),
}
struct Entry {
    resource: Resource,
    watches: [Mutex<Option<Arc<Watch>>>; 2],
}
pub struct Device {
    server: Server,
    next: AtomicU64,
    entries: Mutex<BTreeMap<u64, Arc<Entry>>>,
    clients: Mutex<BTreeMap<u64, Weak<Entry>>>,
    loans: Arc<Loans>,
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}
fn errno(e: io::Error) -> i32 {
    match e.kind() {
        io::ErrorKind::WouldBlock => 11,
        io::ErrorKind::OutOfMemory => 12,
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => 22,
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => 32,
        io::ErrorKind::Unsupported => 95,
        _ => 5,
    }
}
impl Device {
    pub fn new(server: Server, memory: Arc<dyn Memory>, events: Arc<dyn Events>) -> Self {
        Self {
            server,
            next: AtomicU64::new(1),
            entries: Default::default(),
            clients: Default::default(),
            loans: Arc::new(Loans {
                memory,
                events,
                keys: Default::default(),
                live: Default::default(),
            }),
        }
    }
    pub fn server(&self) -> &Server {
        &self.server
    }
    /// Tokens are issued by this server only, and expire with their client.
    pub fn authenticate(&self, token: u64) -> Option<(Server, u64)> {
        let client = self.clients.lock().unwrap().get(&token)?.upgrade()?;
        matches!(client.resource,Resource::Client(id,_) if id==token)
            .then(|| (self.server.clone(), token))
    }
    pub fn image(&self, id: u64) -> io::Result<Arc<dyn trames_graphics::Image>> {
        match &self.get(id)?.resource {
            Resource::Image(image) => Ok(image.clone()),
            _ => Err(invalid()),
        }
    }
    fn insert(&self, resource: Resource) -> io::Result<u64> {
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                (v < i64::MAX as u64).then_some(v + 1)
            })
            .map_err(|_| invalid())?;
        self.entries.lock().unwrap().insert(
            id,
            Arc::new(Entry {
                resource,
                watches: Default::default(),
            }),
        );
        Ok(id)
    }
    fn get(&self, id: u64) -> io::Result<Arc<Entry>> {
        self.entries
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(invalid)
    }
    fn watch(&self, entry: &Entry, write: bool, fd: impl AsFd, token: u64) -> io::Result<()> {
        let mut watch = entry.watches[write as usize].lock().unwrap();
        if watch.is_none() {
            *watch = Some(Arc::new(Watch {
                fd: fd.as_fd().try_clone_to_owned()?,
                event: if write { libc::POLLOUT } else { libc::POLLIN },
                armed: AtomicBool::new(false),
                events: self.loans.events.clone(),
                token,
            }));
        }
        self.server.arm(watch.as_ref().unwrap())
    }
    fn watch_empty(&self, entry: &Entry, fd: impl AsFd, args: &mut [u64; 16]) {
        let mut descriptor = libc::pollfd {
            fd: fd.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live borrowed descriptor for a single readiness
        // snapshot. Leave queued data, EOF and errors immediately readable.
        // The existing level-triggered watch also observes arrivals between
        // this check and registration. A failed hint cannot undo a read.
        if unsafe { libc::poll(&mut descriptor, 1, 0) } == 0
            && self.watch(entry, false, fd, args[wire::EVENT]).is_ok()
        {
            args[wire::READ_ARMED] = 1;
        }
    }
    fn transfer(
        &self,
        entry: &Entry,
        write: bool,
        fd: impl AsFd,
        result: io::Result<usize>,
        event: u64,
    ) -> io::Result<usize> {
        if result
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock)
        {
            self.watch(entry, write, fd, event)?;
        }
        result
    }
    pub fn request(
        &self,
        op: u64,
        id: u64,
        a: &mut [u64; 16],
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<u64, i32> {
        self.execute(op, id, a, data, out).map_err(errno)
    }
    fn execute(
        &self,
        op: u64,
        id: u64,
        a: &mut [u64; 16],
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> io::Result<u64> {
        if matches!(op, wire::CONNECT | wire::PIPE | wire::SEND | wire::RECEIVE) {
            if a[wire::EVENT] == 0 {
                return Err(invalid());
            }
            a[wire::READ_ARMED] = 0;
        }
        match op {
            wire::IMAGE_CREATE => {
                let [format, width, height] = [a[0], a[1], a[2]].map(u32::try_from);
                let format = trames_graphics::Format::from_vk(format.map_err(|_| invalid())?)
                    .ok_or_else(invalid)?;
                let image = trames_graphics::display_image(
                    format,
                    width.map_err(|_| invalid())?,
                    height.map_err(|_| invalid())?,
                )?;
                let info = image.info();
                a[3] = info.pitch;
                a[4] = info.size;
                self.insert(Resource::Image(image))
            }
            wire::IMAGE_EXPORT => {
                let entry = self.get(id)?;
                let Resource::Client(token, _) = &entry.resource else {
                    return Err(invalid());
                };
                let file = SharedFile::anonymous()?;
                file.attach(trames_graphics::ImageAttachment(self.image(a[0])?))?;
                let (_, lease) = file.export()?;
                self.server.retain_exports(*token, vec![lease])?;
                self.insert(Resource::Export(id, file))
            }
            wire::IMAGE_READ | wire::IMAGE_WRITE => {
                let image = self.image(id)?;
                let write = op == wire::IMAGE_WRITE;
                let len = usize::try_from(a[1]).map_err(|_| invalid())?;
                if len > 65536 || (write && len != data.len()) {
                    return Err(invalid());
                }
                out.resize(len, 0);
                if write {
                    out.copy_from_slice(data);
                }
                image.transfer(a[0], out, write)?;
                if write {
                    out.clear();
                }
                Ok(0)
            }
            wire::CONNECT => {
                let [pid, uid, gid] = [a[0], a[1], a[2]].map(|n| n as u32);
                let (token, stream) = if a[3] == 0 {
                    self.server.connect(pid, uid, gid)?
                } else {
                    (0, self.server.connect_xwm(pid, uid, gid)?)
                };
                a[0] = token;
                let port = self.insert(Resource::Client(token, stream.into()))?;
                let client = self.get(port)?;
                if let Resource::Client(_, socket) = &client.resource {
                    self.watch_empty(&client, socket, a);
                }
                if token != 0 {
                    self.clients
                        .lock()
                        .unwrap()
                        .insert(token, Arc::downgrade(&client));
                }
                Ok(port)
            }
            wire::CLOSE => {
                let entry = self.entries.lock().unwrap().remove(&id);
                let entry = entry.ok_or_else(invalid)?;
                if let Resource::Client(token, _) = &entry.resource {
                    self.clients.lock().unwrap().remove(token);
                }
                drop(entry);
                Ok(0)
            }
            wire::PIPE => {
                let (r, w) = NativePipe::pair()?;
                a[0] = self.insert(Resource::Writer(Mutex::new(w)))?;
                let id = self.insert(Resource::Reader(Mutex::new(r)))?;
                let entry = self.get(id)?;
                if let Resource::Reader(pipe) = &entry.resource {
                    self.watch_empty(&entry, &*pipe.lock().unwrap(), a);
                }
                Ok(id)
            }
            wire::SURFACE => {
                let snapshot = self.server.snapshot();
                let keys = self.loans.keys.lock().unwrap();
                snapshot
                    .wsi_connections
                    .iter()
                    .find_map(|(host, value)| {
                        (keys.get(host) == Some(&(a[0], a[1]))).then_some(value.connection)
                    })
                    .ok_or(io::ErrorKind::WouldBlock.into())
            }
            wire::MAP | wire::RESIZE => {
                let entry = self.get(id)?;
                let Resource::Client(token, _) = &entry.resource else {
                    return Err(invalid());
                };
                let len = a[0] as usize;
                let ram = self.loans.memory.capacity();
                if len > ram || len.div_ceil(4096) * 8 != data.len() {
                    return Err(invalid());
                }
                let mut offsets = Vec::new();
                offsets
                    .try_reserve_exact(data.len() / 8)
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                for chunk in data.chunks_exact(8) {
                    let page = u64::from_le_bytes(chunk.try_into().unwrap()) as usize;
                    if page % 4096 != 0 || page.checked_add(4096).is_none_or(|n| n > ram) {
                        return Err(invalid());
                    }
                    offsets.push(page);
                }
                let pages = Pages { len, offsets };
                if op == wire::RESIZE {
                    let live = self
                        .loans
                        .live
                        .lock()
                        .unwrap()
                        .get(&a[1])
                        .and_then(Weak::upgrade);
                    // The last Wayland lease may have just retired. In
                    // that case the completion IRQ owns pin reclamation.
                    let Some(view) = live else { return Ok(0) };
                    if view.client != id {
                        return Err(invalid());
                    }
                    *view.pages.write().unwrap() = pages;
                    return Ok(0);
                }
                let file = SharedFile::anonymous()?;
                file.set_len(len)?;
                let key = file.key();
                let mut live = self.loans.live.lock().unwrap();
                if a[1] == 0 || live.contains_key(&a[1]) {
                    return Err(invalid());
                }
                let view = Arc::new(Scatter {
                    id: a[1],
                    key,
                    client: id,
                    pages: RwLock::new(pages),
                    loans: self.loans.clone(),
                });
                live.insert(a[1], Arc::downgrade(&view));
                drop(live);
                file.attach(view)?;
                self.loans.keys.lock().unwrap().insert(key, (a[2], a[3]));
                let (_, lease) = file.export()?;
                self.server.retain_exports(*token, vec![lease])?;
                self.insert(Resource::Export(id, file))
            }
            wire::SEND => self.send(id, a, data),
            wire::RECEIVE => self.receive(id, a, out),
            _ => Err(invalid()),
        }
    }
    fn send(&self, id: u64, args: &[u64; 16], data: &[u8]) -> io::Result<u64> {
        let count = args[0] as usize;
        let event = args[wire::EVENT];
        let entry = self.get(id)?;
        if count > MAX_FDS_OUT {
            return Err(invalid());
        }
        let (tokens, bytes) = data.split_at_checked(count * 8).ok_or_else(invalid)?;
        if bytes.is_empty() {
            return Err(invalid());
        }
        let n = match &entry.resource {
            Resource::Client(_, socket) => {
                if bytes.len() > MAX_BYTES_OUT {
                    return Err(invalid());
                }
                let mut rights = Vec::with_capacity(count);
                for token in tokens.chunks_exact(8) {
                    let r = self.get(u64::from_le_bytes(token.try_into().unwrap()))?;
                    rights.push(match &r.resource {
                        Resource::Writer(pipe) => {
                            pipe.lock().unwrap().as_fd().try_clone_to_owned()?
                        }
                        Resource::Export(owner, file) if *owner == id => file.duplicate_fd()?,
                        _ => return Err(invalid()),
                    });
                }
                self.transfer(&entry, true, socket, socket.send_msg(bytes, &rights), event)?
            }
            Resource::Writer(pipe) if count == 0 => {
                let mut writer = pipe.lock().unwrap();
                let result = writer.write(bytes);
                self.transfer(&entry, true, &*writer, result, event)?
            }
            _ => return Err(invalid()),
        };
        Ok(n as u64)
    }
    fn received(
        &self,
        entry: &Entry,
        fd: impl AsFd,
        result: io::Result<usize>,
        args: &mut [u64; 16],
    ) -> io::Result<usize> {
        let n = self.transfer(entry, false, fd.as_fd(), result, args[wire::EVENT])?;
        if n != 0 {
            self.watch_empty(entry, fd, args);
        }
        Ok(n)
    }
    fn receive(&self, id: u64, a: &mut [u64; 16], out: &mut Vec<u8>) -> io::Result<u64> {
        let entry = self.get(id)?;
        let mut bytes = vec![0; (a[0] as usize).min(MAX_BYTES_OUT)];
        if bytes.is_empty() {
            return Err(invalid());
        }
        let mut rights = VecDeque::new();
        let n = match &entry.resource {
            Resource::Client(_, socket) => {
                let result = socket.rcv_msg(&mut bytes, &mut rights);
                self.received(&entry, socket, result, a)?
            }
            Resource::Reader(pipe) => {
                let mut reader = pipe.lock().unwrap();
                let result = reader.read(&mut bytes);
                self.received(&entry, &*reader, result, a)?
            }
            _ => return Err(invalid()),
        };
        a[0] = rights.len() as u64;
        // Validate every right and size before publishing pipe handles.
        let mut pipes = Vec::new();
        for fd in rights {
            if NativePipe::is_pipe(&fd)? {
                let pipe = NativePipe::import(fd)?;
                if !pipe.writable()? {
                    return Err(invalid());
                }
                out.extend_from_slice(&wire::WRITER.to_le_bytes());
                pipes.push((out.len(), pipe));
                out.extend_from_slice(&0u64.to_le_bytes());
            } else {
                let file = SharedFile::import(fd)?;
                let len = file.len();
                if len
                    > self
                        .loans
                        .memory
                        .capacity()
                        .saturating_sub(out.len() + 16 + n)
                {
                    return Err(invalid());
                }
                let content = file.read_at(0, len)?;
                out.extend_from_slice(&wire::FILE.to_le_bytes());
                out.extend_from_slice(&(content.len() as u64).to_le_bytes());
                out.extend_from_slice(&content);
            }
        }
        for (at, pipe) in pipes {
            let token = self.insert(Resource::Writer(Mutex::new(pipe)))?;
            out[at..at + 8].copy_from_slice(&token.to_le_bytes());
        }
        out.extend_from_slice(&bytes[..n]);
        Ok(n as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    struct Board(mpsc::Sender<u64>);
    impl Events for Board {
        fn post(&self, item: wire::WakeItem) {
            assert_eq!(item, wire::WakeItem::wake(item.token));
            let _ = self.0.send(item.token);
        }
        fn overflow(&self, _: &mut Vec<u8>) -> io::Result<()> {
            unreachable!()
        }
    }
    impl Memory for Board {
        fn capacity(&self) -> usize {
            8192
        }
        fn read_pages(&self, _: &[usize], _: usize, _: &mut [u8]) -> io::Result<()> {
            panic!("registration must not read any pixels")
        }
    }
    fn fixture() -> (Device, mpsc::Receiver<u64>) {
        let (tx, rx) = mpsc::channel();
        let board = Arc::new(Board(tx));
        (
            Device::new(Server::new().unwrap(), board.clone(), board),
            rx,
        )
    }
    fn close(d: &Device, id: u64) {
        assert_eq!(
            d.request(wire::CLOSE, id, &mut [0; 16], &[], &mut Vec::new()),
            Ok(0)
        );
    }
    #[test]
    fn gralloc_display_plane_roundtrip_and_last_reference() {
        let (d, _) = fixture();
        let mut args = [0; 16];
        args[..3].copy_from_slice(&[37, 65, 37]);
        let mut out = Vec::new();
        let id = d
            .request(wire::IMAGE_CREATE, 0, &mut args, &[], &mut out)
            .unwrap();
        let image = d.image(id).unwrap();
        assert_eq!(args[3], image.info().pitch);
        assert_eq!(args[4], image.info().size);
        let mut range = [0; 16];
        range[1] = 4133;
        let pattern = vec![0x57; 4133];
        d.request(wire::IMAGE_WRITE, id, &mut range, &pattern, &mut out)
            .unwrap();
        assert!(out.is_empty());
        d.request(wire::IMAGE_READ, id, &mut range, &[], &mut out)
            .unwrap();
        assert_eq!(out, pattern);
        close(&d, id);
        assert!(d.image(id).is_err());
        assert_eq!(image.info().width, 65);
    }

    #[test]
    fn late_watch_keeps_its_original_token_after_close() {
        let (d, rx) = fixture();
        let open = |token| {
            let mut a = [0; 16];
            a[wire::EVENT] = token;
            let id = d
                .request(wire::PIPE, 0, &mut a, &[], &mut Vec::new())
                .unwrap();
            assert_eq!(a[wire::READ_ARMED], 1);
            (id, a[0])
        };
        let (reader, writer) = open(1);
        // A poll call already captured the old watch when the reader closed.
        let entry = d.get(reader).unwrap();
        let watch = entry.watches[0].lock().unwrap().clone().unwrap();
        drop(entry);
        close(&d, reader);
        let (other, peer) = open(1 + (1 << 32));
        watch.fire();
        watch.fire();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(1));
        close(&d, peer);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(1 + (1 << 32)));
        assert!(rx.try_recv().is_err());
        close(&d, other);
        close(&d, writer);
    }
    #[test]
    fn reader_can_subscribe_on_open_and_drain_without_an_empty_read() {
        let (d, rx) = fixture();
        let mut a = [0; 16];
        let mut out = Vec::new();
        let slot = 1 << 33;
        a[wire::EVENT] = slot;
        let mut send = [0; 16];
        send[wire::EVENT] = slot + 1;
        let reader = d.request(wire::PIPE, 0, &mut a, &[], &mut out).unwrap();
        let writer = a[0];
        assert_eq!(a[wire::READ_ARMED], 1);
        for i in 0..8 {
            assert_eq!(
                d.request(wire::SEND, writer, &mut send, &[i, i + 1], &mut out),
                Ok(2)
            );
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(slot));
            for expected in [0, 1] {
                a[0] = 1;
                assert_eq!(
                    d.request(wire::RECEIVE, reader, &mut a, &[], &mut out),
                    Ok(1)
                );
                assert_eq!(a[wire::READ_ARMED], expected);
            }
            assert_eq!(out, [i, i + 1]);
            out.clear();
        }
        close(&d, writer);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(slot));
        a[0] = 64;
        assert_eq!(
            d.request(wire::RECEIVE, reader, &mut a, &[], &mut out),
            Ok(0)
        );
        assert_ne!(a[wire::READ_ARMED], 1);
        close(&d, reader);
    }
    #[test]
    fn blocked_pipe_rearms_and_observes_the_last_writer() {
        let (d, rx) = fixture();
        let mut a = [0; 16];
        let mut out = Vec::new();
        let slot = 1 << 33;
        a[wire::EVENT] = slot;
        let mut send = [0; 16];
        send[wire::EVENT] = slot + 1;
        let reader = d.request(wire::PIPE, 0, &mut a, &[], &mut out).unwrap();
        let writer = a[0];
        for i in 0..8 {
            a[0] = 64;
            assert_eq!(
                d.request(wire::RECEIVE, reader, &mut a, &[], &mut out),
                Err(11)
            );
            assert_eq!(
                d.request(wire::SEND, writer, &mut send, &[i], &mut out),
                Ok(1)
            );
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(slot));
            a[0] = 64;
            assert_eq!(
                d.request(wire::RECEIVE, reader, &mut a, &[], &mut out),
                Ok(1)
            );
            assert_eq!(out, [i]);
            out.clear();
        }
        a[0] = 64;
        assert_eq!(
            d.request(wire::RECEIVE, reader, &mut a, &[], &mut out),
            Err(11)
        );
        close(&d, writer);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(slot));
        a[0] = 64;
        assert_eq!(
            d.request(wire::RECEIVE, reader, &mut a, &[], &mut out),
            Ok(0)
        );
        close(&d, reader);
    }
    #[test]
    fn only_live_display_connections_and_whole_granted_pages_are_accepted() {
        let (d, _) = fixture();
        let mut a = [0; 16];
        let mut out = Vec::new();
        a[wire::EVENT] = 88;
        let client = d.request(wire::CONNECT, 0, &mut a, &[], &mut out).unwrap();
        let token = a[0];
        assert_eq!(d.authenticate(token).unwrap().1, token);
        a[0] = 4097;
        a[1] = 93;
        for invalid in [1u64, 8192, u64::MAX - 4095] {
            let pages = [0u64.to_le_bytes(), invalid.to_le_bytes()].concat();
            assert_eq!(
                d.request(wire::MAP, client, &mut a, &pages, &mut out),
                Err(22)
            );
        }
        assert_eq!(
            d.request(wire::MAP, client, &mut a, &[0; 8], &mut out),
            Err(22)
        );
        let export = d
            .request(
                wire::MAP,
                client,
                &mut a,
                &[4096u64.to_le_bytes(), 0u64.to_le_bytes()].concat(),
                &mut out,
            )
            .unwrap();
        let mut second = [0; 16];
        second[wire::EVENT] = 90;
        let other = d
            .request(wire::CONNECT, 0, &mut second, &[], &mut out)
            .unwrap();
        let file = match &d.get(export).unwrap().resource {
            Resource::Export(_, file) => file.clone(),
            _ => unreachable!(),
        };
        a[0] = 8192;
        let valid = [4096u64.to_le_bytes(), 0u64.to_le_bytes()].concat();
        assert!(!pool_contains(&file, 8192));
        assert_eq!(
            d.request(wire::RESIZE, other, &mut a, &valid, &mut out),
            Err(22)
        );
        assert_eq!(
            d.request(wire::RESIZE, client, &mut a, &[0; 8], &mut out),
            Err(22)
        );
        assert_eq!(
            d.request(wire::MAP, client, &mut a, &valid, &mut out),
            Err(22)
        );
        assert_eq!(
            d.request(wire::RESIZE, client, &mut a, &valid, &mut out),
            Ok(0)
        );
        assert!(pool_contains(&file, 8192));
        a[0] = 0;
        assert_eq!(
            d.request(wire::RESIZE, client, &mut a, &[], &mut out),
            Ok(0)
        );
        assert!(!pool_contains(&file, 1));
        a[0] = 1;
        let data = [export.to_le_bytes().as_slice(), b"x"].concat();
        assert_eq!(
            d.request(wire::SEND, other, &mut a, &data, &mut out),
            Err(22)
        );
        close(&d, client);
        assert!(d.authenticate(token).is_none());
        close(&d, export);
        close(&d, other);
        assert!(d.entries.lock().unwrap().is_empty());
    }
}
