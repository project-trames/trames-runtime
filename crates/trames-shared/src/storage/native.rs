// SPDX-License-Identifier: GPL-3.0-or-later
//! Native file descriptors, sparse windows and contiguous host mappings.
use super::*;
use crate::{IoSignal, IoSubscription, Readiness};
use alloc::{collections::BTreeMap, collections::VecDeque, sync::Weak};
use core::{ptr::NonNull, sync::atomic::AtomicBool};
pub(super) use std::sync::Mutex;
#[cfg(windows)]
extern crate trames_platform as libc;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{fs::File, fs::OpenOptions, sync::OnceLock};
#[cfg(unix)]
use trames_platform::fd::AsRawFd;
use trames_platform::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{FileExt, OpenOptionsExt},
};

#[path = "../sparse.rs"]
mod sparse;
use sparse::Windows;
pub(super) const WINDOW: usize = sparse::WINDOW;
const MAP_BLOCK: usize = 65536;
pub(super) struct Physical {
    segmented: bool,
    file: File,
    windows: Windows,
    mappings: Mutex<BTreeMap<(usize, usize), Weak<Region>>>,
}
impl Physical {
    fn new(file: File, segmented: bool) -> Self {
        Self {
            file,
            segmented,
            windows: Windows::default(),
            mappings: Mutex::default(),
        }
    }
    pub(super) fn clear(&self, length: usize, old: usize) -> io::Result<usize> {
        if length < WINDOW {
            SharedFile::clear_file_range(&self.file, length, old.min(WINDOW) - length)?;
        }
        if old > WINDOW {
            self.windows.clear(length.max(WINDOW), old)?;
        }

        Ok(0)
    }
    pub(super) fn grow(&self, capacity: usize, needed: usize) -> io::Result<()> {
        if capacity < WINDOW {
            self.file.set_len(needed.min(WINDOW) as u64)?;
        }
        Ok(())
    }
    pub(super) fn write(
        &self,
        offset: usize,
        bytes: &[u8],
        gate: Option<ChargeGuard<'_>>,
    ) -> io::Result<usize> {
        drop(gate);
        if offset < WINDOW || !self.segmented {
            self.file.write_at(bytes, offset as u64)
        } else {
            let local = offset % WINDOW;
            self.windows
                .get(offset - local, true)?
                .unwrap()
                .write_at(bytes, local as u64)
        }
    }
}
struct Entry {
    owner: Weak<Inner>,
    transfers: VecDeque<Weak<Transfer>>,
}
struct Transfer {
    _file: SharedFile,
    claimed: AtomicBool,
    readiness: Arc<Readiness>,
    context: Option<Arc<dyn SharedFileContext>>,
}
/// Keeps the original inode, logical EOF and budget through an in-flight FD.
/// The receiving service retains this until import acknowledgement or disconnect.
#[derive(Clone)]
pub struct ExportLease(Arc<Transfer>);
impl ExportLease {
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.0.readiness.subscribe(signal)
    }
    pub fn claimed(&self) -> bool {
        self.0.claimed.load(Ordering::Acquire)
    }
}
fn registry() -> &'static Mutex<BTreeMap<Key, Entry>> {
    static FILES: OnceLock<Mutex<BTreeMap<Key, Entry>>> = OnceLock::new();
    FILES.get_or_init(Mutex::default)
}
pub(super) fn lock_error<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("shared storage lock poisoned")
}
pub(super) fn host_page() -> usize {
    static PAGE: OnceLock<usize> = OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: sysconf reads a process constant and retains no pointer.
        Some(trames_platform::page_size())
            .filter(|v| v.is_power_of_two() && *v <= MAP_BLOCK)
            .unwrap_or(MAP_BLOCK)
    })
}
pub(super) fn anonymous_file() -> io::Result<File> {
    for _ in 0..32 {
        let serial = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("trames-shared-{}-{serial}", std::process::id()));
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        #[cfg(windows)]
        trames_platform::mark_sparse(&file)?;
        // The descriptor alone owns the inode; no cleanup pathname is kept.
        std::fs::remove_file(&path)?;
        return Ok(file);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "shared inode name collision",
    ))
}

impl SharedFile {
    pub fn anonymous() -> io::Result<Self> {
        Self::anonymous_in(SharedBudget::default())
    }
    pub fn anonymous_in(budget: SharedBudget) -> io::Result<Self> {
        Self::register(anonymous_file()?, true, budget)
    }
    fn register(file: File, owned: bool, budget: SharedBudget) -> io::Result<Self> {
        let stat = file.metadata()?;
        if !stat.is_file() || stat.len() > MAX_SHARED_LENGTH as u64 {
            return Err(invalid());
        }
        #[cfg(unix)]
        let key = (stat.dev(), stat.ino());
        #[cfg(windows)]
        let key = trames_platform::file_key(&file)?;
        let mut registry = registry().lock().map_err(lock_error)?;
        if let Some(entry) = registry.get_mut(&key) {
            if let Some(owner) = entry.owner.upgrade() {
                // One acknowledgement per delivered FD, even when the same inode
                // is exported several times or across independent connections.
                let mut acknowledged = None;
                while let Some(weak) = entry.transfers.pop_front() {
                    if let Some(lease) = weak.upgrade() {
                        if !lease.claimed.swap(true, Ordering::AcqRel) {
                            acknowledged = Some(lease);
                            break;
                        }
                    }
                }
                drop(registry);
                if let Some(lease) = &acknowledged {
                    lease.readiness.notify_locked();
                }
                let context = acknowledged
                    .as_ref()
                    .and_then(|lease| lease.context.clone())
                    .or_else(|| owner.default_context.get().cloned());
                return Ok(Self(owner, context));
            }
        }
        registry.retain(|_, entry| entry.owner.strong_count() != 0);
        let size = stat.len() as usize;
        let shared = Self::new(Physical::new(file, owned), key, size, owned, budget);
        registry.insert(
            key,
            Entry {
                owner: Arc::downgrade(&shared.0),
                transfers: VecDeque::new(),
            },
        );
        Ok(shared)
    }
    /// Import an FD delivered by the native bridge. Known inodes recover their
    /// original logical-size/lifetime capability instead of inventing a copy.
    pub fn import(fd: OwnedFd) -> io::Result<Self> {
        Self::register(
            trames_platform::file_from_fd(fd)?,
            false,
            SharedBudget::default(),
        )
    }
    /// A raw consumer cannot resolve segmented data through our inode registry.
    pub fn duplicate_fd(&self) -> io::Result<OwnedFd> {
        if self.0.owned && self.len() > WINDOW {
            return Err(io::Error::from_raw_os_error(libc::EOVERFLOW));
        }
        self.0.physical.file.as_fd().try_clone_to_owned()
    }
    pub fn export(&self) -> io::Result<(OwnedFd, ExportLease)> {
        let _context = self.context_scope();
        // The receiver imports this identity with its lease and recovers all windows.
        let fd = self.0.physical.file.as_fd().try_clone_to_owned()?;
        let lease = Arc::new(Transfer {
            _file: self.clone(),
            claimed: AtomicBool::new(false),
            readiness: Arc::default(),
            context: self
                .0
                .accounting
                .get()
                .and_then(|accounting| accounting.context()),
        });
        let mut registry = registry().lock().map_err(lock_error)?;
        let entry = registry.get_mut(&self.key()).ok_or_else(invalid)?;
        entry.transfers.retain(|weak| weak.strong_count() != 0);
        entry.transfers.push_back(Arc::downgrade(&lease));
        Ok((fd, ExportLease(lease)))
    }
    fn clear_file_range(file: &File, offset: usize, length: usize) -> io::Result<()> {
        fn zeros(file: &File, mut start: usize, end: usize) -> io::Result<()> {
            let zeros = [0; 16384];
            let mut current = [0; 16384];
            while start < end {
                let count = (end - start).min(zeros.len());
                file.read_exact_at(&mut current[..count], start as u64)?;
                if current[..count].iter().any(|byte| *byte != 0) {
                    file.write_all_at(&zeros[..count], start as u64)?;
                }
                start += count;
            }
            Ok(())
        }
        if length == 0 {
            return Ok(());
        }
        let end = offset.checked_add(length).ok_or_else(invalid)?;
        let first = round(offset, host_page())?.min(end);
        let last = (end & !(host_page() - 1)).max(first);
        zeros(file, offset, first)?;
        if last > first {
            #[cfg(target_os = "linux")]
            // SAFETY: retained regular inode and validated nonnegative range.
            let punched = unsafe {
                libc::fallocate(
                    file.as_raw_fd(),
                    3,
                    first as libc::off_t,
                    (last - first) as libc::off_t,
                )
            } == 0;
            #[cfg(target_vendor = "apple")]
            let punched = {
                #[repr(C)]
                struct Punch {
                    flags: u32,
                    reserved: u32,
                    offset: i64,
                    length: i64,
                }
                let mut punch = Punch {
                    flags: 0,
                    reserved: 0,
                    offset: first as i64,
                    length: (last - first) as i64,
                };
                // SAFETY: Darwin F_PUNCHHOLE (99), a live regular FD, public
                // fpunchhole layout, and host-page-aligned retained extent.
                (unsafe { libc::fcntl(file.as_raw_fd(), 99, &mut punch) }) == 0
            };
            #[cfg(windows)]
            let punched =
                trames_platform::zero_file_range(file, first as u64, (last - first) as u64).is_ok();
            #[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
            let punched = false;
            if !punched {
                // A filesystem without hole punching must not materialize a
                // sparse window by writing zeroes into every hole.
                zeros(file, first, last)?;
            }
        }
        zeros(file, last, end)
    }

    pub(super) fn read_bytes(&self, offset: usize, out: &mut [u8]) -> io::Result<()> {
        if self.0.owned && offset + out.len() > WINDOW {
            self.read_windows(offset, out)
        } else {
            self.0.physical.file.read_exact_at(out, offset as u64)
        }
    }
    pub(super) fn map_physical(
        &self,
        offset: usize,
        length: usize,
        end: usize,
    ) -> io::Result<Mapping> {
        let start = offset & !(MAP_BLOCK - 1);
        let mapped_len = round(end - start, MAP_BLOCK)?.min(self.capacity() - start);
        let mut mappings = self.0.physical.mappings.lock().map_err(lock_error)?;
        let key = (start, mapped_len);
        let (region, accounting) = match mappings.get(&key).and_then(Weak::upgrade) {
            Some(region) => self.with_charge_and_pin(
                offset,
                length,
                SharedFileAccess::Map,
                |_| length,
                || Ok(region),
            )?,
            None => {
                let (region, accounting) = self.with_charge_and_pin(
                    offset,
                    length,
                    SharedFileAccess::Map,
                    |_| length,
                    || self.map_region(start, mapped_len).map(Arc::new),
                )?;
                mappings.retain(|_, p| p.strong_count() != 0);
                mappings.insert(key, Arc::downgrade(&region));
                (region, accounting)
            }
        };
        Ok(Mapping {
            region,
            offset: offset - start,
            length,
            _accounting: accounting,
        })
    }
}
impl AsFd for SharedFile {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.physical.file.as_fd()
    }
}
struct Region {
    pointer: NonNull<u8>,
    length: usize,
    file_offset: Option<u64>,
    window: Option<Arc<File>>,
    #[cfg(windows)]
    _native: trames_platform::Mapping,
    _owner: Arc<Inner>,
}
// SAFETY: metadata is immutable; raw mapped bytes have no Rust references here.
// Each user must retain its existing CPU-region or protocol buffer ownership.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}
impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: the final lease owns this exact complete mmap, with no refs.
        #[cfg(unix)]
        unsafe {
            libc::munmap(self.pointer.as_ptr().cast(), self.length);
        }
    }
}
#[derive(Clone)]
pub struct Mapping {
    region: Arc<Region>,
    offset: usize,
    length: usize,
    _accounting: Option<Arc<dyn Send + Sync>>,
}
impl Mapping {
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    pub fn pointer(&self) -> *mut u8 {
        self.region.pointer.as_ptr().wrapping_add(self.offset)
    }
    pub fn allocation_pointer(&self) -> *mut u8 {
        self.region.pointer.as_ptr()
    }
    pub fn allocation_len(&self) -> usize {
        self.region.length
    }
    pub fn allocation_offset(&self) -> usize {
        self.offset
    }
    /// Physical alias for an owned file whose retained storage never shrinks.
    /// Logical EOF remains independent. Foreign files and composite windows do
    /// not acquire this capability merely because they have a descriptor.
    pub fn file_alias(&self) -> Option<(BorrowedFd<'_>, u64)> {
        let offset = self.region.file_offset?;
        let file = self
            .region
            .window
            .as_deref()
            .unwrap_or(&self.region._owner.physical.file);
        Some((file.as_fd(), offset))
    }
    /// # Safety
    /// The caller excludes overlapping CPU writers for the callback. No borrowed
    /// slice may escape; native GPU users retain Mapping and use raw pointers.
    pub unsafe fn with_read<T>(&self, offset: usize, len: usize, f: impl FnOnce(&[u8]) -> T) -> T {
        assert!(offset <= self.length && len <= self.length - offset);
        // SAFETY: proven range and the caller's scoped region ownership.
        f(unsafe { core::slice::from_raw_parts(self.pointer().add(offset), len) })
    }
    /// # Safety
    /// The caller owns exclusive CPU access to this byte region for the callback.
    /// Protocol-invalid GPU races can change pixels, but must not create Rust refs.
    pub unsafe fn with_write<T>(
        &self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> T {
        assert!(offset <= self.length && len <= self.length - offset);
        // SAFETY: same retained range and caller's exclusive byte ownership.
        f(unsafe { core::slice::from_raw_parts_mut(self.pointer().add(offset), len) })
    }
}
