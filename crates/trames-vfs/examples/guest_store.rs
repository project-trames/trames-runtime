// SPDX-License-Identifier: GPL-3.0-or-later
//! Host adapter for the isolated, single-vCPU persistence fixture.
//! VFS owns the existing v4 lock, recovery, quota, objects and journal.
#![recursion_limit = "512"]
#[path = "../../../guest/common/store_abi.rs"]
mod abi;
use abi::*;
// Reuse the session disk executor without pulling in a CPU or session.
#[path = "../../trames-session/src/workers/disk_queue.rs"]
mod disk_queue;
use std::{
    ffi::{c_char, c_void, CStr},
    path::Path,
    slice,
};
use std::{sync::mpsc, time::Instant};
use trames_vfs::{DiskOptions, Errno, StorageLimits, Vfs};

type Result<T> = std::result::Result<T, Errno>;
const DIRECTORY: u32 = 0x4000;
const NOFOLLOW: u32 = 0x8000;
const ROOT: i32 = -100;
const CREATE_EXCLUSIVE_RDWR: u32 = 0x40 | 0x80 | 2;

struct Store {
    fs: Vfs,
    directory: u32,
    files: Vec<u32>,
    epoch: u64,
    serial: u64,
}

impl Store {
    fn open(path: &Path, budget: u64, ram: &mut [u8]) -> Result<Self> {
        let options = DiskOptions {
            limits: Some(StorageLimits {
                file_bytes: budget,
                ..StorageLimits::disk()
            }),
            ..Default::default()
        };
        let mut fs = Vfs::open_disk(path, options)?;
        fs.set_umask(0);
        let dir = &PREFIX[..PREFIX.len() - 1];
        match fs.mkdir_at(ROOT, dir, 0o1777) {
            Ok(()) | Err(Errno(17)) => (),
            Err(e) => return Err(e),
        }
        let directory = fs.open_at(ROOT, dir, DIRECTORY | NOFOLLOW, 0)?;
        let mut files = Vec::with_capacity(MAX);
        loop {
            let entries = fs.getdents(directory, 4096)?;
            if entries.is_empty() {
                break;
            }
            let mut rest = entries.as_slice();
            while !rest.is_empty() {
                let len = u16::from_le_bytes(rest[16..18].try_into().unwrap()) as usize;
                let (ent, tail) = rest.split_at(len);
                rest = tail;
                let name = ent[19..].split(|&b| b == 0).next().unwrap();
                if matches!(name, b"." | b"..") {
                    continue;
                }
                if ent[18] != 8 || !component(name) || files.len() == MAX {
                    return Err(Errno(22));
                }
                let fd = fs.open_at(directory as i32, name, NOFOLLOW | 2, 0)?;
                let stat = fs.stat_fd(fd)?;
                let size = u64::from_le_bytes(stat[48..56].try_into().unwrap());
                // Only root-owned, singly linked regular files can be granted.
                let links = u32::from_le_bytes(stat[20..24].try_into().unwrap());
                if size > SIZE as u64 || links != 1 || stat[24..32] != [0; 8] {
                    return Err(Errno(22));
                }
                let data = fs.pread(fd, SIZE, 0)?;
                if data.len() != size as usize {
                    return Err(Errno(5));
                }
                let at = INDEX + files.len() * RECORD;
                ram[at..at + 8].copy_from_slice(&size.to_le_bytes());
                ram[at + 8..at + 12].copy_from_slice(&stat[16..20]);
                ram[at + 12..at + 16].copy_from_slice(&(name.len() as u32).to_le_bytes());
                ram[at + 16..at + 24].copy_from_slice(&stat[88..96]);
                ram[at + 24..at + 24 + name.len()].copy_from_slice(name);
                let pos = CONTENT + files.len() * SIZE;
                ram[pos..pos + data.len()].copy_from_slice(&data);
                files.push(fd);
            }
        }
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).map_err(|_| Errno(5))?;
        let epoch = u64::from_le_bytes(nonce).max(1);
        ram[COMPLETION..COMPLETION + 16].fill(0);
        ram[CONTROL..CONTROL + 8].copy_from_slice(&VERSION.to_le_bytes());
        ram[CONTROL + 8..CONTROL + 16].copy_from_slice(&epoch.to_le_bytes());
        ram[CONTROL + 16..CONTROL + 24].copy_from_slice(&(files.len() as u64).to_le_bytes());
        Ok(Self {
            fs,
            directory,
            files,
            epoch,
            serial: 0,
        })
    }
    fn apply(&mut self, packet: &[u8; HEADER + SIZE]) -> Result<usize> {
        let [version, epoch, serial, op, handle, arg, length, pending] = std::array::from_fn(|i| {
            u64::from_le_bytes(packet[i * 8..i * 8 + 8].try_into().unwrap())
        });
        if self.epoch == 0
            || version != VERSION
            || epoch != self.epoch
            || self.serial.checked_add(1) != Some(serial)
            || pending != u64::MAX
        {
            return Err(Errno(71));
        }
        self.serial = serial;
        if handle == DIRECTORY_HANDLE as u64 && length == 0 {
            return match op {
                SYNC_VOLUME if arg == 0 => self.fs.sync().map(|_| 0),
                FLUSH if arg <= 1 => self.fs.sync_fd(self.directory, arg == 1).map(|_| 0),
                _ => Err(Errno(22)),
            };
        }
        if handle >= MAX as u64 || length > SIZE as u64 {
            return Err(Errno(22));
        }
        let id = handle as usize;
        let bytes = &packet[HEADER..HEADER + length as usize];
        if op == CREATE {
            if self.files.len() != id || !component(bytes) || arg > 0o777 {
                return Err(Errno(22));
            }
            let fd = self.fs.open_at(
                self.directory as i32,
                bytes,
                NOFOLLOW | CREATE_EXCLUSIVE_RDWR,
                arg as u32,
            )?;
            self.files.push(fd);
            return Ok(id);
        }
        let fd = *self.files.get(id).ok_or(Errno(9))?;
        match op {
            WRITE if length > 0 && arg <= SIZE as u64 - length => self.fs.pwrite(fd, bytes, arg),
            RESIZE if length == 0 && arg <= SIZE as u64 => self.fs.truncate_fd(fd, arg).map(|_| 0),
            FLUSH if length == 0 && arg <= 1 => self.fs.sync_fd(fd, arg == 1).map(|_| 0),
            _ => Err(Errno(22)),
        }
    }
}

type Signal = extern "C" fn(u64, i64, u64);

struct Job {
    owner: Box<Store>,
    packet: Box<[u8; HEADER + SIZE]>,
    send: mpsc::Sender<Box<Store>>,
    signal: Signal,
    delay: u32,
}
impl Job {
    fn finish(self, status: i64, started: Instant) {
        let serial = u64::from_le_bytes(self.packet[16..24].try_into().unwrap());
        // The next submission may arrive as soon as the interrupt is visible.
        // Return ownership first. This queue has a single possible grant.
        if self.send.send(self.owner).is_ok() {
            (self.signal)(serial, status, started.elapsed().as_nanos() as u64);
        }
    }
}

impl disk_queue::Work for Job {
    fn run(mut self) {
        let start = Instant::now();
        if self.delay != 0 {
            std::thread::sleep(std::time::Duration::from_millis(self.delay.into()));
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.owner.apply(&self.packet)
        }));
        let status = match outcome {
            Ok(Ok(n)) => n as i64,
            Ok(Err(e)) => -i64::from(e.0),
            // Unknown commit state. Never retry against this owner.
            Err(_) => {
                self.owner.epoch = 0;
                -5
            }
        };
        self.finish(status, start);
    }
    fn fail(mut self) {
        self.owner.epoch = 0;
        self.finish(-5, Instant::now())
    }
    fn may_run_inline(&self) -> bool {
        false
    }
}
struct Device {
    queue: disk_queue::Queue<Job>,
    send: mpsc::Sender<Box<Store>>,
    receive: mpsc::Receiver<Box<Store>>,
}
impl Device {
    fn new(store: Store) -> Self {
        let (send, receive) = mpsc::channel();
        assert!(send.send(Box::new(store)).is_ok());
        Self {
            queue: disk_queue::Queue::new(1),
            send,
            receive,
        }
    }
}

// SAFETY: arm.c supplies a live C path and exclusive, stopped VM RAM.
// Only its single run loop owns the returned allocation.
#[no_mangle]
unsafe extern "C" fn store_open(path: *const c_char, budget: u64, ram: *mut u8) -> *mut c_void {
    let Ok(path) = unsafe { CStr::from_ptr(path) }.to_str() else {
        return std::ptr::null_mut();
    };
    let ram = unsafe { slice::from_raw_parts_mut(ram, CONTENT + MAX * SIZE) };
    match Store::open(Path::new(path), budget, ram) {
        Ok(store) => Box::into_raw(Box::new(Device::new(store))).cast(),
        Err(e) => {
            eprintln!("store open {e:?}");
            std::ptr::null_mut()
        }
    }
}
#[no_mangle]
unsafe extern "C" fn store_call(
    device: *mut c_void,
    ram: *const u8,
    signal: Signal,
    delay: u32,
) -> bool {
    // SAFETY: arm.c stops the sole vCPU while copying this fixed window.
    // No pointer into RAM or Guest frame is passed to the worker.
    let device = unsafe { &*device.cast::<Device>() };
    let Ok(owner) = device.receive.try_recv() else {
        return false;
    };
    let packet = Box::new(unsafe { ram.add(CONTROL).cast::<[u8; HEADER + SIZE]>().read() });
    device.queue.submit(Job {
        owner,
        packet,
        send: device.send.clone(),
        signal,
        delay,
    });
    true
}
#[no_mangle]
unsafe extern "C" fn store_close(device: *mut c_void) {
    // SAFETY: once after the last run. Drain while the GIC and the
    // completion area are still valid, including on exit_group.
    let device = unsafe { Box::from_raw(device.cast::<Device>()) };
    device.queue.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            let mut tag = [0; 8];
            getrandom::fill(&mut tag).unwrap();
            let path =
                std::env::temp_dir().join(format!("trames-object-{:x}", u64::from_le_bytes(tag)));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap()
        }
    }

    fn send(
        s: &mut Store,
        op: u64,
        id: u64,
        arg: u64,
        data: &[u8],
        change: impl FnOnce(&mut [u64; 8]),
    ) -> Result<usize> {
        let mut msg = [
            VERSION,
            s.epoch,
            s.serial + 1,
            op,
            id,
            arg,
            data.len() as u64,
            u64::MAX,
        ];
        change(&mut msg);
        let mut packet = [0; HEADER + SIZE];
        for (chunk, value) in packet.chunks_exact_mut(8).zip(msg) {
            chunk.copy_from_slice(&value.to_le_bytes())
        }
        packet[HEADER..HEADER + data.len()].copy_from_slice(data);
        s.apply(&packet)
    }

    #[test]
    fn grants_are_exclusive_and_reject_stale_or_invalid_transfers() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * MAX];
        let mut s = Store::open(&temp.0, 8, &mut ram).unwrap();
        assert!(matches!(Store::open(&temp.0, 8, &mut ram), Err(Errno(16))));
        let epoch = s.epoch;
        for name in [
            b"".as_slice(),
            b".",
            b"..",
            b"/etc",
            b"a/b",
            b"a\0b",
            &[b'x'; NAME + 1],
        ] {
            assert_eq!(send(&mut s, CREATE, 0, 0o644, name, |_| {}), Err(Errno(22)));
        }
        assert_eq!(send(&mut s, CREATE, 0, 0o644, b"note", |_| {}), Ok(0));
        assert_eq!(send(&mut s, WRITE, 0, 0, b"first", |_| {}), Ok(5));
        for i in [0, 1, 2, 7] {
            assert_eq!(
                send(&mut s, WRITE, 0, 0, b"wrong", |m| m[i] ^= 1),
                Err(Errno(71))
            );
        }
        assert_eq!(
            send(&mut s, WRITE, 0, 0, b"wrong", |m| m[2] -= 1),
            Err(Errno(71))
        );
        assert_eq!(
            send(&mut s, WRITE, 0, 0, b"wrong", |m| m[6] = u64::MAX),
            Err(Errno(22))
        );
        assert_eq!(send(&mut s, WRITE, 1, 0, b"wrong", |_| {}), Err(Errno(9)));
        for (op, id, arg) in [
            (WRITE, 0, u64::MAX),
            (WRITE, 0, SIZE as u64 - 4),
            (WRITE, MAX as u64, 0),
            (WRITE, u64::MAX, 0),
            (RESIZE, 0, 1),
            (FLUSH, 0, 0),
            (0, 0, 0),
        ] {
            assert_eq!(send(&mut s, op, id, arg, b"wrong", |_| {}), Err(Errno(22)));
        }
        assert_eq!(send(&mut s, RESIZE, 0, 9, b"", |_| {}), Err(Errno(28)));
        assert_eq!(send(&mut s, FLUSH, 0, 0, b"", |_| {}), Ok(0));
        drop(s);
        let mut next = Store::open(&temp.0, 8, &mut ram).unwrap();
        assert_eq!(
            send(&mut next, WRITE, 0, 0, b"stale", |m| m[1] = epoch),
            Err(Errno(71))
        );
        drop(next);
        // Read through the ordinary Hosted API after closing the device.
        let v = Vfs::open_disk(&temp.0, DiskOptions::default()).unwrap();
        let mut data = Vec::new();
        v.export_writer(b"/tmp/note", &mut data).unwrap();
        assert_eq!(data, b"first");
    }
}
