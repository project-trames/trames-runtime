// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical storage for provided-buffer descriptors. An existing mapping keeps
//! its own region after unregistration, independently of the numeric group ID.
use super::*;
use trames_kernel_files::uring::buffers::DescriptorMemory;
use trames_memory::{MemoryError, PageBacking, SharedPage};

const PAGE: usize = PAGE_SIZE as usize;
pub struct DescriptorRing(Storage);
enum Storage {
    Pinned(Arc<UringPin>),
    Mapped {
        region: Arc<Region>,
        _charge: Option<Charge>,
    },
}
pub(super) struct Region {
    identity: u64,
    pages: Vec<Arc<SharedPage>>,
    owners: Owners,
}
enum Owners {
    File(Vec<Arc<mapped::FilePage>>),
    Local(Vec<trames_memory::MappedResidents>),
}
struct Page {
    region: Arc<Region>,
    index: usize,
    open: Arc<SharedOpenDescription>,
}
impl Uring {
    pub(crate) fn queue_source(
        &self,
        open: Arc<SharedOpenDescription>,
        offset: u64,
        len: u64,
        shared: bool,
    ) -> Result<Arc<dyn PageBacking>> {
        let base = self.mapping_offset(offset, len, shared)?;
        // Give each region an independent bound and stable alias identity.
        // Keep the exact pages and accounting from setup admission.
        let split = (self.ring_bytes / PAGE_SIZE) as usize;
        let range = if base == 0 {
            0..split
        } else {
            split..self.pages.len()
        };
        let region = self.regions[usize::from(base != 0)].get_or_publish(|| {
            Arc::new(Region {
                identity: trames_memory::new_backing_identity(),
                pages: self.pages[range.clone()].to_vec(),
                owners: Owners::File(self.file_pages[range].to_vec()),
            })
        });
        Ok(Arc::new(Page {
            region: region.clone(),
            index: 0,
            open,
        }))
    }

    pub fn allocate_descriptors(&self, size: u64, limit: u64) -> Result<DescriptorRing> {
        if size == 0 || size > 32768 * 16 || !size.is_multiple_of(PAGE_SIZE) {
            return Err(Errno(22));
        }
        let charge = self
            .account
            .as_ref()
            .map(|a| a.charge(0, size, limit))
            .transpose()?;
        let n = (size / PAGE_SIZE) as usize;
        let region = Region {
            identity: trames_memory::new_backing_identity(),
            pages: (0..n).map(|_| Arc::new(SharedPage::zero())).collect(),
            owners: Owners::Local((0..n).map(|_| Default::default()).collect()),
        };
        Ok(DescriptorRing(Storage::Mapped {
            region: Arc::new(region),
            _charge: charge,
        }))
    }
    pub(crate) fn descriptor_source(
        &self,
        open: Arc<SharedOpenDescription>,
        id: u16,
        len: u64,
    ) -> Result<Arc<dyn PageBacking>> {
        if len == 0 {
            return Err(Errno(22));
        }
        let region = {
            let state = self.state.lock().unwrap();
            let Some(DescriptorRing(Storage::Mapped { region, .. })) =
                state.provided.descriptors(id)
            else {
                return Err(Errno(12));
            };
            region.clone()
        };
        let n = usize::try_from(len.div_ceil(PAGE_SIZE)).map_err(|_| Errno(12))?;
        // vm_insert_pages requires room for the full region. Extra virtual
        // pages remain unpopulated and fault with SIGBUS on access.
        if n < region.pages.len() {
            return Err(Errno(14));
        }
        Ok(Arc::new(Page {
            region,
            index: 0,
            open,
        }))
    }
}
impl DescriptorRing {
    pub fn pinned(pin: Arc<UringPin>) -> Self {
        Self(Storage::Pinned(pin))
    }
}
impl DescriptorMemory for DescriptorRing {
    fn acquire_tail(&self) -> u16 {
        match &self.0 {
            Storage::Pinned(pin) => pin
                .load_acquire_u16(14)
                .expect("page-aligned descriptor pin"),
            // SAFETY: the tail is the aligned final halfword of descriptor zero.
            Storage::Mapped { region: r, .. } => unsafe { r.pages[0].load_acquire_u16(14) },
        }
    }
    fn load(&self, at: usize, b: &mut [u8]) {
        match &self.0 {
            Storage::Pinned(pin) => pin.read_into(at, b).expect("bounded descriptor"),
            Storage::Mapped { region: r, .. } => r.pages[at / PAGE].copy_read(at % PAGE, b),
        }
    }
    fn store(&self, at: usize, b: &[u8]) {
        match &self.0 {
            Storage::Pinned(pin) => pin.write(at, b).expect("bounded descriptor"),
            Storage::Mapped { region: r, .. } => r.pages[at / PAGE].copy_write(at % PAGE, b),
        }
    }
}
impl Page {
    fn bytes(&self, address: u64) -> core::result::Result<&SharedPage, MemoryError> {
        self.region
            .pages
            .get(self.index)
            .map(Arc::as_ref)
            .ok_or(MemoryError::Bus(address))
    }
}
impl PageBacking for Page {
    fn write_tracking(&self) -> trames_memory::WriteTracking {
        trames_memory::WriteTracking::Ram
    }
    fn proc_file(&self) -> Option<trames_memory::MappingFileInfo> {
        Some(trames_memory::MappingFileInfo {
            device: 16,
            inode: self.open.id,
            path: events::URING_NAME.into(),
            path_mount: None,
        })
    }
    fn mapped_residents(&self) -> Option<&trames_memory::MappedResidents> {
        match &self.region.owners {
            Owners::File(pages) => pages.get(self.index).map(|p| &p.owners),
            Owners::Local(owners) => owners.get(self.index),
        }
    }
    fn after_discard(&self) -> Option<Arc<dyn PageBacking>> {
        (self.index != usize::MAX).then(|| {
            Arc::new(Self {
                region: self.region.clone(),
                index: usize::MAX,
                open: self.open.clone(),
            }) as Arc<dyn PageBacking>
        })
    }
    fn mapping_remap(
        &self,
    ) -> core::result::Result<Option<Arc<dyn trames_memory::MappingRemap>>, MemoryError> {
        // io_uring_get_unmapped_area rejects a requested destination.
        Err(MemoryError::BackingIo(22))
    }
    fn expandable(&self) -> bool {
        false
    }
    fn retain_in_view(&self) -> bool {
        true
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        // The snapshot also needs a stable identity for an unpopulated
        // PTE. Its sentinel can never select a real page in this region.
        Some((self.region.identity, self.index as u64))
    }
    fn page_source(&self) -> Option<Arc<dyn trames_memory::PageSource>> {
        self.region
            .pages
            .get(self.index)
            .map(|page| page.retained_source())
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        self.region.pages.get(self.index).cloned()
    }
    fn parallel_versioned(&self) -> bool {
        true
    }
    fn parallel_commit_isolated(&self) -> bool {
        true
    }
    fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
        Some((self.region.identity, 0))
    }
    fn check(&self, address: u64) -> core::result::Result<(), MemoryError> {
        self.bytes(address).map(|_| ())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> core::result::Result<(), MemoryError> {
        self.bytes(offset as u64)?.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> core::result::Result<(), MemoryError> {
        self.bytes(offset as u64)?.copy_write(offset, bytes);
        Ok(())
    }
    fn with_read(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> core::result::Result<bool, MemoryError> {
        self.bytes(offset as u64)?.with_read(offset, len, f);
        Ok(true)
    }
    fn with_write(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> core::result::Result<bool, MemoryError> {
        self.bytes(offset as u64)?.with_write(offset, len, f);
        Ok(true)
    }
    fn publish_write(&self, _: usize, _: usize) -> core::result::Result<(), MemoryError> {
        Ok(())
    }
    fn sync(&self) -> core::result::Result<(), MemoryError> {
        Ok(())
    }
    fn sync_required(&self) -> bool {
        false
    }
    fn native_resident(&self) -> bool {
        self.index < self.region.pages.len()
    }
    fn executable(&self) -> bool {
        false
    }
    fn writable(&self) -> bool {
        true
    }
    fn version(&self) -> u64 {
        self.region
            .pages
            .get(self.index)
            .map_or(0, |p| p.revision())
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn fixed_storage(&self) -> bool {
        true
    }
    fn next_page(&self, pages: u64) -> core::result::Result<Arc<dyn PageBacking>, MemoryError> {
        // Both an oversized VMA and a discarded subrange keep holes. Do
        // not wrap them back into the queue or its neighbouring SQEs.
        let index = self.index.saturating_add(pages as usize);
        Ok(Arc::new(Self {
            region: self.region.clone(),
            index: if index < self.region.pages.len() {
                index
            } else {
                usize::MAX
            },
            open: self.open.clone(),
        }))
    }
}
