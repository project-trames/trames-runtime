// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical memfd RAM. Only the KVM alias is revoked during host byte borrows.
use crate::{Error, Result};
use kvm_bindings::*;
#[cfg(target_arch = "x86_64")]
use kvm_ioctls::VcpuFd;
use kvm_ioctls::{Kvm, VmFd};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr::{self, NonNull},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};
use trames_memory::{HardwareRange, HardwareStorage, HardwareWait, MemoryError};

pub(crate) const PAGE: usize = 4096;
const ARENA: usize = 64 << 20;
// At most 31 retired pages per live arena await a joined reclamation batch.
// They stay unavailable for allocation until hole punching has zeroed them.
const RETIRE_PAGES: usize = 32;
const GPA_BASE: u64 = 0x4000_0000;
mod imports;
use imports::ImportedChunk;
static CURRENT: Mutex<Weak<Vm>> = Mutex::new(Weak::new());

pub(crate) struct Vm {
    pub fd: VmFd,
    pub kvm: Kvm,
    #[cfg(target_arch = "aarch64")]
    pub smccc: bool,
    arenas: Mutex<Vec<Weak<Arena>>>,
    imports: Mutex<BTreeMap<(u64, u64, u64), Weak<ImportedChunk>>>,
    slots: Mutex<BTreeSet<u32>>,
    #[cfg(target_arch = "aarch64")]
    cpus: Mutex<BTreeSet<u64>>,
    #[cfg(target_arch = "x86_64")]
    cpus: Mutex<Cpus>,
    #[cfg(target_arch = "x86_64")]
    control_free: Mutex<Vec<Arc<Allocation>>>,
    leases: Mutex<Leases>,
}
#[cfg(target_arch = "x86_64")]
#[derive(Default)]
struct Cpus {
    next: u64,
    free: Vec<(u64, VcpuFd)>,
}
#[derive(Default)]
struct Leases {
    count: usize,
    generation: u64,
    waiters: Vec<Arc<HardwareWait>>,
}
impl Vm {
    pub fn shared() -> Result<Arc<Self>> {
        let mut current = CURRENT.lock().unwrap();
        if let Some(vm) = current.upgrade() {
            return Ok(vm);
        }
        #[cfg(target_arch = "aarch64")]
        crate::Doctor::inspect().require_probe()?;
        #[cfg(target_arch = "x86_64")]
        crate::x86_64::machine::require_host()?;
        let kvm = Kvm::new().map_err(|e| Error::context("open shared KVM", e))?;
        let fd = kvm
            .create_vm()
            .map_err(|e| Error::context("create shared KVM", e))?;
        let requested: crate::Transport = std::env::var("TRAMES_KVM_TRANSPORT")
            .unwrap_or_else(|_| "auto".into())
            .parse()?;
        #[cfg(target_arch = "aarch64")]
        let (smccc, ipa_limit) = crate::aarch64::engine::configure_vm(&fd, requested)?;
        #[cfg(target_arch = "x86_64")]
        let (_, ipa_limit) = crate::x86_64::machine::configure_vm(&fd, requested)?;
        let maximum = kvm
            .get_nr_memslots()
            .min((ipa_limit - GPA_BASE) as usize / ARENA);
        let vm = Arc::new(Self {
            fd,
            kvm,
            #[cfg(target_arch = "aarch64")]
            smccc,
            arenas: Mutex::new(Vec::new()),
            imports: Mutex::new(BTreeMap::new()),
            slots: Mutex::new((0..maximum as u32).collect()),
            #[cfg(target_arch = "aarch64")]
            cpus: Mutex::new(BTreeSet::new()),
            #[cfg(target_arch = "x86_64")]
            cpus: Mutex::new(Cpus::default()),
            #[cfg(target_arch = "x86_64")]
            control_free: Mutex::new(Vec::new()),
            leases: Mutex::new(Leases::default()),
        });
        *current = Arc::downgrade(&vm);
        Ok(vm)
    }
    #[cfg(target_arch = "aarch64")]
    pub fn cpu_id(&self) -> Result<u64> {
        let mut ids = self.cpus.lock().unwrap();
        let id = (0..self.kvm.get_max_vcpus() as u64)
            .find(|id| !ids.contains(id))
            .ok_or_else(|| Error("KVM vCPU capacity exhausted".into()))?;
        ids.insert(id);
        Ok(id)
    }
    #[cfg(target_arch = "aarch64")]
    pub fn release_cpu(&self, id: u64) {
        self.cpus.lock().unwrap().remove(&id);
    }
    // KVM retains an ID until VM destruction, even after its FD is closed.
    // Pool the stopped FD, never recreate a released ID in a live VM.
    #[cfg(target_arch = "x86_64")]
    pub fn acquire_cpu(&self) -> Result<(u64, VcpuFd, bool)> {
        let mut cpus = self.cpus.lock().unwrap();
        if let Some(cpu) = cpus.free.pop() {
            return Ok((cpu.0, cpu.1, false));
        }
        let id = cpus.next;
        if id >= (self.kvm.get_max_vcpus() as u64).min(64) {
            return Err(Error("KVM vCPU capacity exhausted".into()));
        }
        let cpu = self
            .fd
            .create_vcpu(id)
            .map_err(|e| Error::context("create KVM worker", e))?;
        cpus.next += 1;
        Ok((id, cpu, true))
    }
    #[cfg(target_arch = "x86_64")]
    pub fn return_cpu(&self, id: u64, cpu: VcpuFd) {
        self.cpus.lock().unwrap().free.push((id, cpu));
    }
    #[cfg(target_arch = "x86_64")]
    pub fn control_page(self: &Arc<Self>) -> Result<ControlPage> {
        let cached = self.control_free.lock().unwrap().pop();
        let allocation = match cached {
            Some(page) => page,
            None => self.allocate(PAGE)?,
        };
        Ok(ControlPage {
            allocation: Some(allocation),
            vm: Arc::downgrade(self),
        })
    }
    pub fn allocate(self: &Arc<Self>, length: usize) -> Result<Arc<Allocation>> {
        assert!(length > 0 && length.is_multiple_of(PAGE) && length <= ARENA);
        let mut arenas = self.arenas.lock().unwrap();
        arenas.retain(|a| a.strong_count() != 0);
        for arena in arenas.iter().filter_map(Weak::upgrade) {
            if let Some(offset) = arena.claim(length) {
                return Ok(Allocation::new(arena, offset, length));
            }
        }
        let slot = self
            .slots
            .lock()
            .unwrap()
            .pop_first()
            .ok_or_else(|| Error("bounded KVM RAM slots exhausted".into()))?;
        let arena = match Arena::new(self, slot) {
            Ok(a) => Arc::new(a),
            Err(e) => {
                self.slots.lock().unwrap().insert(slot);
                return Err(e);
            }
        };
        let offset = arena.claim(length).unwrap();
        arenas.push(Arc::downgrade(&arena));
        Ok(Allocation::new(arena, offset, length))
    }
    pub fn page(
        self: &Arc<Self>,
        bytes: Option<&[u8]>,
    ) -> std::result::Result<Arc<dyn HardwareStorage>, MemoryError> {
        let allocation = self
            .allocate(PAGE)
            .map_err(|_| MemoryError::BackingIo(libc::ENOMEM as u32))?;
        if let Some(bytes) = bytes {
            assert_eq!(bytes.len(), PAGE);
            // SAFETY: fresh allocation has no published hardware or host actor.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), allocation.pointer(), PAGE);
            }
        }
        Ok(allocation)
    }
    pub fn range(self: &Arc<Self>) -> std::result::Result<Arc<dyn HardwareRange>, MemoryError> {
        self.allocate(trames_memory::HARDWARE_MAPPING_CHUNK_SIZE as usize)
            .map(|a| a as Arc<dyn HardwareRange>)
            .map_err(|_| MemoryError::BackingIo(libc::ENOMEM as u32))
    }
    pub fn wait_for_lease(&self) -> (Option<Arc<HardwareWait>>, u64) {
        let mut leases = self.leases.lock().unwrap();
        let wait = if leases.count == 0 {
            None
        } else {
            let wait = Arc::new(HardwareWait::default());
            leases.waiters.push(wait.clone());
            Some(wait)
        };
        (wait, leases.generation)
    }
    pub fn slot_count(&self) -> usize {
        let private = self
            .arenas
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.strong_count() != 0)
            .count();
        private
            + self
                .imports
                .lock()
                .unwrap()
                .values()
                .filter(|chunk| chunk.strong_count() != 0)
                .count()
    }
    #[cfg(all(target_arch = "x86_64", feature = "guest-amd64"))]
    pub fn registered_memory(&self) -> (usize, usize) {
        let arenas: Vec<_> = self
            .arenas
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let imports: Vec<_> = self
            .imports
            .lock()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        (
            arenas.len() + imports.len(),
            arenas.len() * ARENA
                + imports
                    .iter()
                    .map(|chunk| chunk.registered_bytes())
                    .sum::<usize>(),
        )
    }
    pub fn publish_code(&self, gpa: u64, pointer: *mut u8) -> Result<()> {
        let arenas = self.arenas.lock().unwrap();
        if let Some(arena) = arenas
            .iter()
            .filter_map(Weak::upgrade)
            .find(|a| (a.gpa..a.gpa + ARENA as u64).contains(&gpa))
        {
            let offset = (gpa - arena.gpa) as usize;
            arena.executable[offset / PAGE].store(true, Ordering::Relaxed);
        } else {
            drop(arenas);
            self.publish_imported_code(gpa)?;
        }
        publish(pointer, PAGE);
        Ok(())
    }
}
/// Dedicated zeroed walker memory: never a pageable guest allocation or a
/// Rust byte slice. Table implementations expose only raw atomic descriptors.
#[cfg(target_arch = "x86_64")]
pub(crate) struct ControlPage {
    allocation: Option<Arc<Allocation>>,
    vm: Weak<Vm>,
}
#[cfg(target_arch = "x86_64")]
impl ControlPage {
    fn allocation(&self) -> &Allocation {
        self.allocation.as_ref().unwrap()
    }
}
#[cfg(target_arch = "x86_64")]
unsafe impl trames_x86_64::paging::TablePage for ControlPage {
    fn physical_address(&self) -> u64 {
        self.allocation().gpa()
    }
    fn pointer(&self) -> NonNull<u64> {
        NonNull::new(self.allocation().pointer().cast()).unwrap()
    }
}
#[cfg(target_arch = "x86_64")]
impl Drop for ControlPage {
    fn drop(&mut self) {
        let allocation = self.allocation.take().unwrap();
        // Only the shared table's post-TLB retirement drops this page. No
        // walker can retain it; zero before publishing it back to the pool.
        unsafe {
            ptr::write_bytes(allocation.pointer(), 0, PAGE);
        }
        if let Some(vm) = self.vm.upgrade() {
            let mut free = vm.control_free.lock().unwrap();
            if free.len() < 256 {
                free.push(allocation);
            }
        }
    }
}
struct Mapping {
    pointer: NonNull<u8>,
    length: usize,
}
impl Mapping {
    fn new(fd: &OwnedFd) -> Result<Self> {
        // SAFETY: independent MAP_SHARED views of the same retained memfd.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                ARENA,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Error::context(
                "map canonical RAM",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(Self {
            pointer: NonNull::new(p.cast()).unwrap(),
            length: ARENA,
        })
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.pointer.as_ptr().cast(), self.length);
        }
    }
}
struct Pool {
    used: Vec<bool>,
    cursor: usize,
    retired: Vec<(usize, usize)>,
    retired_pages: usize,
    #[cfg(test)]
    punches: usize,
}
impl Pool {
    fn reclaim(&mut self, file: &OwnedFd) {
        self.retired.sort_unstable();
        let mut i = 0;
        while i < self.retired.len() {
            let (start, length) = self.retired[i];
            let mut end = start + length;
            i += 1;
            while i < self.retired.len() && self.retired[i].0 == end {
                end += self.retired[i].1;
                i += 1;
            }
            // Every extent has lost its last Allocation/PTE/host-borrow owner.
            // Adjacent retired extents can share one synchronous MMU withdrawal.
            if unsafe {
                libc::fallocate(
                    file.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    start as _,
                    (end - start) as _,
                )
            } != 0
            {
                std::process::abort();
            }
            #[cfg(test)]
            {
                self.punches += 1;
            }
            self.used[start / PAGE..end / PAGE].fill(false);
            self.cursor = self.cursor.min(start / PAGE);
        }
        self.retired.clear();
        self.retired_pages = 0;
    }
    fn available(&self, pages: usize) -> Option<usize> {
        if pages == 1 {
            (self.cursor..self.used.len()).find(|&i| !self.used[i])
        } else {
            (0..self.used.len()).step_by(pages).find(|&i| {
                i + pages <= self.used.len() && self.used[i..i + pages].iter().all(|&used| !used)
            })
        }
    }
}
struct Arena {
    host: Mapping,
    hardware: Mapping,
    _file: OwnedFd,
    vm: Weak<Vm>,
    slot: u32,
    gpa: u64,
    allocated: Mutex<Pool>,
    executable: Vec<AtomicBool>,
}
// SAFETY: mappings are stable; no references are exposed without the allocation
// gate. The kernel invalidates every hardware alias before mprotect returns.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}
impl Arena {
    fn new(vm: &Arc<Vm>, slot: u32) -> Result<Self> {
        let raw = unsafe {
            libc::memfd_create(
                c"trames-ram".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(Error::context("memfd RAM", std::io::Error::last_os_error()));
        }
        let file = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { libc::ftruncate(file.as_raw_fd(), ARENA as _) } != 0 {
            return Err(Error::context("size RAM", std::io::Error::last_os_error()));
        }
        if unsafe {
            libc::fcntl(
                file.as_raw_fd(),
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
            )
        } < 0
        {
            return Err(Error::context(
                "seal RAM geometry",
                std::io::Error::last_os_error(),
            ));
        }
        let host = Mapping::new(&file)?;
        let hardware = Mapping::new(&file)?;
        let gpa = GPA_BASE + slot as u64 * ARENA as u64;
        let region = kvm_userspace_memory_region {
            slot,
            flags: 0,
            guest_phys_addr: gpa,
            memory_size: ARENA as u64,
            userspace_addr: hardware.pointer.as_ptr() as u64,
        };
        // SAFETY: Arena and each installed PTE retain these complete mappings.
        unsafe { vm.fd.set_user_memory_region(region) }
            .map_err(|e| Error::context("register RAM arena", e))?;
        Ok(Self {
            host,
            hardware,
            _file: file,
            vm: Arc::downgrade(vm),
            slot,
            gpa,
            allocated: Mutex::new(Pool {
                used: vec![false; ARENA / PAGE],
                cursor: 0,
                retired: Vec::new(),
                retired_pages: 0,
                #[cfg(test)]
                punches: 0,
            }),
            executable: (0..ARENA / PAGE).map(|_| AtomicBool::new(false)).collect(),
        })
    }
    fn claim(&self, length: usize) -> Option<usize> {
        let pages = length / PAGE;
        let mut pool = self.allocated.lock().unwrap();
        let index = match pool.available(pages) {
            Some(index) => index,
            None => {
                // Pressure drains even a partial batch before allocating another
                // arena. A dirty retired page is never returned as fresh RAM.
                pool.reclaim(&self._file);
                pool.available(pages)?
            }
        };
        pool.used[index..index + pages].fill(true);
        if index == pool.cursor {
            pool.cursor = index + pages;
        }
        Some(index * PAGE)
    }
}
impl Drop for Arena {
    fn drop(&mut self) {
        if let Some(vm) = self.vm.upgrade() {
            let region = kvm_userspace_memory_region {
                slot: self.slot,
                ..Default::default()
            };
            if unsafe { vm.fd.set_user_memory_region(region) }.is_err() {
                // Failing to withdraw must never free still-registered bytes.
                // This is a host transport invariant, so fail closed.
                std::process::abort();
            }
            vm.slots.lock().unwrap().insert(self.slot);
        }
    }
}
pub(crate) struct Allocation {
    arena: Arc<Arena>,
    offset: usize,
    length: usize,
    hosts: Mutex<HostLeases>,
}
#[derive(Default)]
struct HostLeases {
    whole: usize,
    pages: BTreeMap<usize, usize>,
}
impl Allocation {
    fn new(arena: Arc<Arena>, offset: usize, length: usize) -> Arc<Self> {
        // claim() returns only fresh or synchronously hole-punched extents.
        Arc::new(Self {
            arena,
            offset,
            length,
            hosts: Mutex::new(HostLeases::default()),
        })
    }
    pub fn gpa(&self) -> u64 {
        self.arena.gpa + self.offset as u64
    }
    fn hardware(&self) -> *mut u8 {
        unsafe { self.arena.hardware.pointer.as_ptr().add(self.offset) }
    }
    pub fn publish(&self) {
        publish(self.pointer(), self.length);
    }
    fn protect(&self, offset: usize, length: usize, flags: i32) {
        if length != 0 {
            assert_eq!(
                unsafe { libc::mprotect(self.hardware().add(offset).cast(), length, flags) },
                0,
                "cannot change KVM byte access"
            );
        }
    }
    fn begin_scope(&self, page: Option<usize>) {
        let mut hosts = self.hosts.lock().unwrap();
        let count = match page {
            Some(offset) => hosts.pages.entry(offset).or_default(),
            None => &mut hosts.whole,
        };
        let first = *count == 0;
        *count += 1;
        if first {
            if let Some(vm) = self.arena.vm.upgrade() {
                let mut leases = vm.leases.lock().unwrap();
                leases.count += 1;
                leases.generation = leases.generation.wrapping_add(1);
            }
            if page.is_none() || hosts.whole == 0 {
                self.protect(
                    page.unwrap_or(0),
                    page.map_or(self.length, |_| PAGE),
                    libc::PROT_NONE,
                );
            }
        }
    }
    fn end_scope(&self, page: Option<usize>) {
        let mut hosts = self.hosts.lock().unwrap();
        let count = match page {
            Some(offset) => hosts.pages.get_mut(&offset).expect("active page lease"),
            None => &mut hosts.whole,
        };
        assert!(*count != 0);
        *count -= 1;
        if *count != 0 {
            return;
        }
        if let Some(offset) = page {
            hosts.pages.remove(&offset);
            if hosts.whole == 0 {
                self.protect(offset, PAGE, libc::PROT_READ | libc::PROT_WRITE);
            }
        } else {
            // Restore only gaps. Restoring the entire alias then re-revoking
            // pages would briefly expose bytes with a still-live Rust borrow.
            let mut start = 0;
            for &offset in hosts.pages.keys() {
                self.protect(start, offset - start, libc::PROT_READ | libc::PROT_WRITE);
                start = offset + PAGE;
            }
            self.protect(
                start,
                self.length - start,
                libc::PROT_READ | libc::PROT_WRITE,
            );
        }
        let waiters = if let Some(vm) = self.arena.vm.upgrade() {
            let mut leases = vm.leases.lock().unwrap();
            leases.count -= 1;
            leases.generation = leases.generation.wrapping_add(1);
            std::mem::take(&mut leases.waiters)
        } else {
            Vec::new()
        };
        drop(hosts);
        for wait in waiters {
            wait.fire();
        }
    }
}
// SAFETY: same retained memfd bytes in host and hardware views. A first host
// borrower revokes only the hardware view synchronously through MMU notifiers.
// Original SharedPage region locks arbitrate host/host byte overlaps.
unsafe impl HardwareStorage for Allocation {
    fn pointer(&self) -> *mut u8 {
        unsafe { self.arena.host.pointer.as_ptr().add(self.offset) }
    }
    fn physical_address(&self) -> u64 {
        self.gpa()
    }
    fn is_live(&self) -> bool {
        self.arena.vm.strong_count() != 0
    }
    fn page_resident(&self) -> std::result::Result<u8, MemoryError> {
        let mut pages = [0];
        self.residency(0, &mut pages)?;
        Ok(pages[0])
    }
    fn publish_host_write(&self, offset: usize, length: usize) {
        assert!(offset <= self.length && length <= self.length - offset);
        if length != 0 {
            let first = (self.offset + offset) / PAGE;
            let last = (self.offset + offset + length - 1) / PAGE;
            if (first..=last).any(|i| self.arena.executable[i].load(Ordering::Relaxed)) {
                publish(unsafe { self.pointer().add(offset) }, length);
            }
        }
    }
    fn begin_host_access(&self) {
        self.begin_scope(None);
    }
    fn end_host_access(&self) {
        self.end_scope(None);
    }
}
// SAFETY: complete stable initialized range; residency is kernel metadata only.
unsafe impl HardwareRange for Allocation {
    fn begin_host_page(&self, offset: usize) {
        assert!(offset.is_multiple_of(PAGE) && offset < self.length);
        self.begin_scope(Some(offset));
    }
    fn end_host_page(&self, offset: usize) {
        assert!(offset.is_multiple_of(PAGE) && offset < self.length);
        self.end_scope(Some(offset));
    }
    fn len(&self) -> usize {
        self.length
    }
    fn resident_bytes(&self) -> usize {
        let mut pages = vec![0; self.length / PAGE];
        self.residency(0, &mut pages).map_or(self.length, |_| {
            pages.iter().filter(|&&p| p != 0).count() * PAGE
        })
    }
    fn residency(&self, offset: usize, pages: &mut [u8]) -> std::result::Result<(), MemoryError> {
        if !offset.is_multiple_of(PAGE)
            || offset > self.length
            || pages.len() > (self.length - offset) / PAGE
        {
            return Err(MemoryError::InvalidRange);
        }
        if pages.is_empty() {
            return Ok(());
        }
        if unsafe {
            libc::mincore(
                self.pointer().add(offset).cast(),
                pages.len() * PAGE,
                pages.as_mut_ptr(),
            )
        } != 0
        {
            return Err(MemoryError::BackingIo(libc::EIO as u32));
        }
        for page in pages {
            *page &= 1;
        }
        Ok(())
    }
    // Keep the default populated_pages: swapped/nonresident bytes may be dirty.
}
impl Drop for Allocation {
    fn drop(&mut self) {
        let hosts = self.hosts.get_mut().unwrap();
        assert_eq!(hosts.whole, 0);
        assert!(hosts.pages.is_empty());
        // No live frame/host-borrow or shared-table owner remains. Hardware
        // bindings must detach/retire behind their preentry TLB barrier before
        // releasing the final owner. Keep the extent occupied until punching
        // it; claim() cannot expose old bytes.
        // Dropping the last arena releases its remaining retired memfd pages.
        let mut pool = self.arena.allocated.lock().unwrap();
        pool.retired.push((self.offset, self.length));
        pool.retired_pages += self.length / PAGE;
        if pool.retired_pages >= RETIRE_PAGES {
            pool.reclaim(&self.arena._file);
        }
    }
}
#[cfg(target_arch = "aarch64")]
pub(crate) fn publish(pointer: *mut u8, length: usize) {
    if length == 0 {
        return;
    }
    unsafe {
        let ctr: u64;
        core::arch::asm!("mrs {0}, ctr_el0", out(reg) ctr, options(nomem, nostack));
        let dline = 4usize << ((ctr >> 16) & 15);
        let iline = 4usize << (ctr & 15);
        let begin = pointer as usize;
        let end = begin + length;
        for a in (begin / dline * dline..end).step_by(dline) {
            core::arch::asm!("dc cvau, {0}",in(reg)a,options(nostack));
        }
        core::arch::asm!("dsb ish", options(nostack));
        for a in (begin / iline * iline..end).step_by(iline) {
            core::arch::asm!("ic ivau, {0}",in(reg)a,options(nostack));
        }
        core::arch::asm!("dsb ish", "isb", options(nostack));
    }
}

// x86 has coherent instruction/data caches. Entry/guest ordering remains the
// transport and original algorithm's responsibility, without ARM maintenance.
#[cfg(target_arch = "x86_64")]
pub(crate) fn publish(_: *mut u8, _: usize) {}

fn begin_alias(weak: &Weak<Vm>, hosts: &Mutex<usize>, pointer: *mut u8, length: usize) {
    let mut hosts = hosts.lock().unwrap();
    if *hosts == 0 {
        if let Some(vm) = weak.upgrade() {
            {
                let mut leases = vm.leases.lock().unwrap();
                leases.count += 1;
                leases.generation = leases.generation.wrapping_add(1);
            }
            assert_eq!(
                unsafe { libc::mprotect(pointer.cast(), length, libc::PROT_NONE) },
                0,
                "cannot revoke KVM byte access"
            );
        }
    }
    *hosts += 1;
}
fn end_alias(weak: &Weak<Vm>, hosts: &Mutex<usize>, pointer: *mut u8, length: usize) {
    let mut hosts = hosts.lock().unwrap();
    assert!(*hosts != 0);
    *hosts -= 1;
    if *hosts == 0 {
        if let Some(vm) = weak.upgrade() {
            assert_eq!(
                unsafe {
                    libc::mprotect(pointer.cast(), length, libc::PROT_READ | libc::PROT_WRITE)
                },
                0,
                "cannot restore KVM byte access"
            );
            let waiters = {
                let mut leases = vm.leases.lock().unwrap();
                leases.count -= 1;
                leases.generation = leases.generation.wrapping_add(1);
                std::mem::take(&mut leases.waiters)
            };
            drop(hosts);
            for wait in waiters {
                wait.fire();
            }
        }
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    fn protection(pointer: *mut u8) -> String {
        let address = pointer as usize;
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        for line in maps.lines() {
            let mut words = line.split_whitespace();
            let (start, end) = words.next().unwrap().split_once('-').unwrap();
            if (usize::from_str_radix(start, 16).unwrap()..usize::from_str_radix(end, 16).unwrap())
                .contains(&address)
            {
                return words.next().unwrap().to_owned();
            }
        }
        panic!("missing hardware alias");
    }
    #[test]
    #[ignore = "requires real same-ISA Linux KVM and 4KiB host pages"]
    fn page_leases_exclude_only_the_borrowed_page_and_preserve_overlapping_whole_leases() {
        let vm = Vm::shared().unwrap();
        let allocation = vm.allocate(4 * PAGE).unwrap();
        let base = allocation.hardware();
        let third = unsafe { base.add(2 * PAGE) };
        allocation.begin_host_page(PAGE);
        allocation.begin_host_page(PAGE);
        assert!(protection(unsafe { base.add(PAGE) }).starts_with("---"));
        assert!(protection(base).starts_with("rw"));
        assert!(protection(third).starts_with("rw"));
        allocation.begin_host_access();
        assert!(protection(base).starts_with("---"));
        allocation.begin_host_page(3 * PAGE);
        allocation.end_host_access();
        assert!(protection(base).starts_with("rw"));
        assert!(protection(third).starts_with("rw"));
        assert!(protection(unsafe { base.add(PAGE) }).starts_with("---"));
        assert!(protection(unsafe { base.add(3 * PAGE) }).starts_with("---"));
        allocation.end_host_page(PAGE);
        assert!(protection(unsafe { base.add(PAGE) }).starts_with("---"));
        allocation.end_host_page(PAGE);
        assert!(protection(unsafe { base.add(PAGE) }).starts_with("rw"));
        allocation.begin_host_access();
        allocation.end_host_page(3 * PAGE);
        assert!(protection(unsafe { base.add(3 * PAGE) }).starts_with("---"));
        allocation.end_host_access();
        assert!(protection(base).starts_with("rw"));
        assert!(protection(unsafe { base.add(3 * PAGE) }).starts_with("rw"));
        assert!(vm.wait_for_lease().0.is_none());
    }

    #[test]
    #[ignore = "requires real same-ISA Linux KVM and 4KiB host pages"]
    fn retired_pages_coalesce_and_pressure_reuse_is_zero_in_both_aliases() {
        let vm = Vm::shared().unwrap();
        let slot = vm.slots.lock().unwrap().pop_first().unwrap();
        let arena = Arc::new(Arena::new(&vm, slot).unwrap());
        let anchor = Allocation::new(arena.clone(), arena.claim(PAGE).unwrap(), PAGE);
        let mut pages = Vec::new();
        for _ in 0..RETIRE_PAGES {
            let page = Allocation::new(arena.clone(), arena.claim(PAGE).unwrap(), PAGE);
            unsafe {
                page.pointer().write_bytes(0xa5, PAGE);
            }
            pages.push(page);
        }
        let first = pages[0].gpa();
        // Reverse retirement still coalesces all adjacent physical extents.
        while let Some(page) = pages.pop() {
            drop(page);
        }
        {
            let pool = arena.allocated.lock().unwrap();
            assert_eq!(pool.punches, 1);
            assert_eq!(pool.retired_pages, 0);
        }
        let page = Allocation::new(arena.clone(), arena.claim(PAGE).unwrap(), PAGE);
        assert_eq!(page.gpa(), first);
        unsafe {
            assert!(std::slice::from_raw_parts(page.pointer(), PAGE)
                .iter()
                .all(|&b| b == 0));
            assert!(std::slice::from_raw_parts(page.hardware(), PAGE)
                .iter()
                .all(|&b| b == 0));
            page.pointer().write_bytes(0x5a, PAGE);
        }
        // Simulate pressure on all other slots. A partial batch must drain,
        // rather than returning dirty bytes or needlessly growing a new arena.
        arena.allocated.lock().unwrap().used.fill(true);
        drop(page);
        assert_eq!(arena.allocated.lock().unwrap().retired_pages, 1);
        let reused = Allocation::new(arena.clone(), arena.claim(PAGE).unwrap(), PAGE);
        assert_eq!(reused.gpa(), first);
        unsafe {
            assert!(std::slice::from_raw_parts(reused.pointer(), PAGE)
                .iter()
                .all(|&b| b == 0));
            assert!(std::slice::from_raw_parts(reused.hardware(), PAGE)
                .iter()
                .all(|&b| b == 0));
        }
        assert_eq!(arena.allocated.lock().unwrap().punches, 2);
        drop(reused);
        drop(anchor);
    }
}
