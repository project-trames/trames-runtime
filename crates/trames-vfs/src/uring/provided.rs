// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical storage for provided-buffer descriptors. An existing mapping keeps
//! its own region after unregistration, independently of the numeric group ID.
use super::*;
use trames_kernel_files::uring::buffers::{Buffer, Descriptors};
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
    owners: Vec<Arc<trames_memory::MappedResidents>>,
}
struct Page {
    region: Arc<Region>,
    index: usize,
    _open: Arc<SharedOpenDescription>,
}
impl Uring {
    pub(crate) fn map_queue(
        &self,
        open: Arc<SharedOpenDescription>,
        offset: u64,
        len: u64,
        shared: bool,
    ) -> Result<Vec<Arc<dyn PageBacking>>> {
        let base = self.mapping_offset(offset, len, shared)?;
        // Give each region an independent bound and stable alias identity.
        // Keep the exact pages and accounting from setup admission.
        let split = (self.ring_bytes / PAGE_SIZE) as usize;
        let range = if base == 0 {
            0..split
        } else {
            split..self.pages.len()
        };
        let region = self.regions[usize::from(base != 0)].get_or_init(|| {
            Arc::new(Region {
                identity: trames_memory::new_backing_identity(),
                pages: self.pages[range.clone()].to_vec(),
                owners: self.file_pages[range]
                    .iter()
                    .map(|page| page.owners.clone())
                    .collect(),
            })
        });
        region.map(open, len)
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
            owners: (0..n).map(|_| Default::default()).collect(),
        };
        Ok(DescriptorRing(Storage::Mapped {
            region: Arc::new(region),
            _charge: charge,
        }))
    }
    pub(crate) fn descriptor_pages(
        &self,
        open: Arc<SharedOpenDescription>,
        id: u16,
        len: u64,
    ) -> Result<Vec<Arc<dyn PageBacking>>> {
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
        region.map(open, len)
    }
}
impl Region {
    fn map(
        self: &Arc<Self>,
        open: Arc<SharedOpenDescription>,
        len: u64,
    ) -> Result<Vec<Arc<dyn PageBacking>>> {
        let n = usize::try_from(len.div_ceil(PAGE_SIZE)).map_err(|_| Errno(12))?;
        let mut pages = Vec::<Arc<dyn PageBacking>>::new();
        pages.try_reserve_exact(n).map_err(|_| Errno(12))?;
        for index in 0..n.min(self.pages.len()) {
            pages.push(Arc::new(Page {
                region: self.clone(),
                index,
                _open: open.clone(),
            }));
        }
        if pages.len() < n {
            pages.resize(
                n,
                Arc::new(Page {
                    region: self.clone(),
                    index: usize::MAX,
                    _open: open,
                }),
            );
        }
        Ok(pages)
    }
}
impl DescriptorRing {
    pub fn pinned(pin: Arc<UringPin>) -> Self {
        Self(Storage::Pinned(pin))
    }
}
impl Descriptors for DescriptorRing {
    fn tail_acquire(&self) -> u16 {
        match &self.0 {
            Storage::Pinned(pin) => pin
                .load_acquire_u16(14)
                .expect("page-aligned descriptor pin"),
            // SAFETY: the tail is the aligned final halfword of descriptor zero.
            Storage::Mapped { region: r, .. } => unsafe { r.pages[0].load_acquire_u16(14) },
        }
    }
    fn read(&self, index: usize) -> Buffer {
        let at = index * 16;
        let mut b = [0; 14];
        match &self.0 {
            Storage::Pinned(pin) => pin.read_into(at, &mut b).expect("bounded descriptor"),
            Storage::Mapped { region: r, .. } => r.pages[at / PAGE].copy_read(at % PAGE, &mut b),
        }
        Buffer {
            address: u64::from_le_bytes(b[..8].try_into().unwrap()),
            length: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            id: u16::from_le_bytes(b[12..14].try_into().unwrap()),
        }
    }
    fn update(&self, index: usize, address: Option<u64>, length: u32) {
        let mut b = [0; 12];
        let start = if let Some(a) = address {
            b[..8].copy_from_slice(&a.to_le_bytes());
            0
        } else {
            8
        };
        b[8..].copy_from_slice(&length.to_le_bytes());
        let at = index * 16 + start;
        match &self.0 {
            Storage::Pinned(pin) => pin.write(at, &b[start..]).expect("bounded descriptor"),
            Storage::Mapped { region: r, .. } => {
                r.pages[at / PAGE].copy_write(at % PAGE, &b[start..])
            }
        }
    }
}
impl Page {
    fn bytes(&self, address: u64) -> std::result::Result<&SharedPage, MemoryError> {
        self.region
            .pages
            .get(self.index)
            .map(Arc::as_ref)
            .ok_or(MemoryError::Bus(address))
    }
}
impl PageBacking for Page {
    fn mapped_residents(&self) -> Option<&trames_memory::MappedResidents> {
        self.region.owners.get(self.index).map(Arc::as_ref)
    }
    fn after_discard(&self) -> Option<Arc<dyn PageBacking>> {
        (self.index != usize::MAX).then(|| {
            Arc::new(Self {
                region: self.region.clone(),
                index: usize::MAX,
                _open: self._open.clone(),
            }) as Arc<dyn PageBacking>
        })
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
    fn check(&self, address: u64) -> std::result::Result<(), MemoryError> {
        self.bytes(address).map(|_| ())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> std::result::Result<(), MemoryError> {
        self.bytes(offset as u64)?.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> std::result::Result<(), MemoryError> {
        self.bytes(offset as u64)?.copy_write(offset, bytes);
        Ok(())
    }
    fn with_read(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> std::result::Result<bool, MemoryError> {
        self.bytes(offset as u64)?.with_read(offset, len, f);
        Ok(true)
    }
    fn with_write(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> std::result::Result<bool, MemoryError> {
        self.bytes(offset as u64)?.with_write(offset, len, f);
        Ok(true)
    }
    fn publish_write(&self, _: usize, _: usize) -> std::result::Result<(), MemoryError> {
        Ok(())
    }
    fn sync(&self) -> std::result::Result<(), MemoryError> {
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
    fn next_page(&self, _: u64) -> std::result::Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::BackingIo(14))
    }
}
