// SPDX-License-Identifier: GPL-3.0-or-later
//! Preflight an executable and its optional ELF interpreter before replacing any user mapping.
//! The provider supplies file bytes, paths and arguments, never user PTEs.
use super::{
    finish,
    root::{Root, FILE},
};
use alloc::vec::Vec;
#[path = "exec/stage.rs"]
mod stage;
use core::{ptr, slice};
pub use stage::Stage;
use trames_execution::{
    elf::{Error as ElfError, Header, LoadPlan, PAGE_SIZE},
    memory::Permissions,
    GuestAbi,
};
use trames_kernel::files::permission::Inode;

// The image and brk occupy the low user arena. File and anonymous
// mappings may also use the sparse arena below the grow-down stack.
// Keep the conventional AArch64 ET_EXEC link address available.
pub const BASE: u64 = 4 << 20;
pub const SIZE: u64 = 256 << 20;
// Small boot vectors are inline. Larger ones follow the immutable archive
// without changing its length or exposing the tail as filesystem data.
const BOOT_STRINGS: usize = 0x121000 - 0x120000;

pub fn vectors<E>(
    pointers: [u64; 2],
    soft: u64,
    filename: &[u8],
    read: impl Fn(u64, &mut [u8]) -> Result<(), E>,
    error: impl Fn(u32) -> E + Copy,
    save: impl FnMut(bool, Vec<u8>) -> Result<(), E>,
) -> Result<[usize; 2], E> {
    trames_kernel::image::import(
        pointers,
        soft,
        filename,
        |addr| {
            let mut word = [0; 8];
            read(addr, &mut word)?;
            Ok(u64::from_le_bytes(word))
        },
        |addr, limit| {
            let mut value = Vec::new();
            let mut part = [0u8; 256];
            while value.len() < limit {
                let at = addr
                    .checked_add(value.len() as u64)
                    .ok_or_else(|| error(14))?;
                let n = part
                    .len()
                    .min(limit - value.len())
                    .min((PAGE_SIZE - at % PAGE_SIZE) as usize);
                read(at, &mut part[..n])?;
                let len = part[..n].iter().position(|&b| b == 0).unwrap_or(n);
                value.try_reserve(len).map_err(|_| error(12))?;
                value.extend_from_slice(&part[..len]);
                if len < n {
                    return Ok(value);
                }
            }
            Err(error(7))
        },
        save,
        error,
    )
}

pub fn enabled() -> bool {
    // SAFETY: immutable supervisor launch mode, set by the runner.
    unsafe { (0x11f048 as *const u64).read() == 1 }
}

#[repr(C)]
pub struct Start {
    pub entry: u64,
    pub sp: u64,
}

/// Immutable archive data can be faulted in later. A mutable source
/// transfers its private staging frame at the successful exec commit.
pub struct ImagePage {
    pub data: PageData,
    pub implicit_read: bool,
    // BSS outside the file's last page is anonymous.
    pub file: Option<(bool, u64)>,
}

pub enum PageData {
    Archive(&'static [u8]),
    Staged(crate::memory::StagedPage),
}

struct Plan {
    staged: alloc::collections::VecDeque<crate::memory::StagedPage>,
    archive: Option<&'static [u8]>,
    interpreter: Option<Vec<u8>>,
    image: LoadPlan,
}

impl Plan {
    fn parse<A: GuestAbi>(
        mut header: Header<'_, A>,
        bias: u64,
        archive: Option<&'static [u8]>,
    ) -> Result<Self, u32> {
        // Keep the interval above brk contiguous for top-down mmap.
        // PT_INTERP must not bisect the arena or overlap the program.
        let bias = if bias == BASE {
            bias
        } else {
            header
                .place_high(BASE + SIZE, 65536)
                .map_err(|_| 0xe014u32)?
        };
        let interpreter = header.interpreter.map(<[u8]>::to_vec);
        let image = header.loads().map_err(|e| match e {
            ElfError::Allocation => 12u32,
            _ => 0xe016,
        })?;
        // The current EL1 leaf backend can install an executable only
        // inside the low user window. Placement does not change ELF rules.
        if image
            .loads
            .iter()
            .any(|s| s.base < bias || s.end() > BASE + SIZE)
            || (image.layout.bias != bias && !(bias == BASE && image.layout.bias == 0))
        {
            return Err(0xe014);
        }
        Ok(Self {
            staged: Default::default(),
            archive,
            interpreter,
            image,
        })
    }

    fn install(&mut self, loader: bool, page: &impl Fn(u64, Permissions, ImagePage)) {
        for s in &self.image.loads {
            for offset in (0..s.size).step_by(PAGE_SIZE as usize) {
                let at = (offset as usize).min(s.bytes);
                let limit = (at + PAGE_SIZE as usize).min(s.bytes);
                let data = if let Some(bytes) = self.archive {
                    PageData::Archive(&bytes[s.offset + at..s.offset + limit])
                } else if limit == at {
                    PageData::Archive(&[])
                } else {
                    PageData::Staged(self.staged.pop_front().unwrap())
                };
                let file = (offset < s.file_pages).then_some((loader, s.offset as u64 + offset));
                page(
                    s.base + offset,
                    s.permissions(offset),
                    ImagePage {
                        data,
                        file,
                        implicit_read: file.is_some() && s.implicit_read,
                    },
                );
            }
        }
    }
}

pub fn load<A: GuestAbi>(
    page: impl Fn(u64, Permissions, ImagePage),
    check: impl Fn(Inode) -> Result<u32, u32> + Copy,
) -> (
    Start,
    u64,
    Root,
    (usize, Option<usize>),
    trames_kernel::task::name::Name,
) {
    // SAFETY: boot owns the launch record and the fixed input windows.
    let [volume, argc, envc, size, path] = unsafe { (0x11f050 as *const [usize; 5]).read() };
    let window = super::memory::archive_window();
    if volume > window.len()
        || argc == 0
        || (size > BOOT_STRINGS && size > window.len() - volume)
        || argc > size
        || envc > size - argc
        || path == 0
        || path > 4096
    {
        finish(0xe011)
    }
    // SAFETY: the entire bounded archive is mapped read-only at EL1
    // until VM destruction. No user translation can alias these bytes.
    let (archive, name, strings) = unsafe {
        (
            slice::from_raw_parts(window.start as *const u8, volume),
            slice::from_raw_parts(0x121000 as *const u8, path),
            slice::from_raw_parts(
                if size <= BOOT_STRINGS {
                    0x120000
                } else {
                    window.start + volume
                } as *const u8,
                size,
            ),
        )
    };
    if !strings.ends_with(&[0]) || strings.iter().filter(|&&b| b == 0).count() != argc + envc {
        finish(0xe018);
    }
    let root = Root::mount(archive).unwrap_or_else(|| finish(0xe01a));
    let mut stage = Stage::default();
    let image = Image {
        root: &root,
        cwd: 0,
        name,
        strings,
        argc,
        envc,
        soft: trames_kernel::image::DEFAULT_STACK,
        ids: [0; 4],
        stage: &mut stage,
    };
    let (start, heap) = image
        .launch::<A>(page, check, |_| Err(2), None)
        .unwrap_or_else(|e| finish(e))
        .expect("boot image has no inherited address ceiling");
    (
        start,
        heap,
        root,
        stage.inputs,
        trames_kernel::task::name::executable(name),
    )
}

pub struct Image<'a> {
    pub root: &'a Root,
    pub cwd: usize,
    pub name: &'a [u8],
    pub strings: &'a [u8],
    pub argc: usize,
    pub envc: usize,
    pub soft: u64,
    pub ids: [u32; 4],
    pub stage: &'a mut Stage,
}

impl Image<'_> {
    /// None denotes a mapping failure past the Linux exec commit point.
    /// No old instruction may resume, even though we can preflight the VMAs.
    #[inline(never)]
    pub fn launch<A: GuestAbi>(
        self,
        page: impl Fn(u64, Permissions, ImagePage),
        check: impl Fn(Inode) -> Result<u32, u32> + Copy,
        descriptor: impl Fn(&[u8]) -> Result<usize, u32>,
        replace: Option<(fn(u64), [u8; 16])>,
    ) -> Result<Option<(Start, u64)>, u32> {
        let Self {
            root,
            cwd,
            name,
            strings,
            argc,
            envc,
            ids,
            soft,
            stage,
        } = self;
        let strings = strings.strip_suffix(&[0]).ok_or(0xe018u32)?;
        let resolve = |path: &[u8]| -> Result<usize, u32> {
            let id = root
                .walk(cwd, path, true, check, None, &descriptor)
                .map_err(|e| if replace.is_some() { e } else { 0xe013 })?;
            let node = root.node(id);
            if node.kind() != FILE || root.noexec(id) || check(node.inode()).is_err() {
                return Err(if replace.is_some() { 13 } else { 0xe01b });
            }
            Ok(id)
        };
        let (app, ld) = stage.prepare::<A>(root, name, resolve)?;
        let entropy = if let Some((_, sample)) = replace {
            sample
        } else {
            // SAFETY: immutable boot-time AT_RANDOM sample.
            unsafe { (0x11f080 as *const [u8; 16]).read() }
        };
        let plan = trames_kernel::image::Entry {
            top: super::memory::STACK_TOP,
            soft,
            filename: Some(name),
            platform: A::NAME.as_bytes(),
            ids,
            secure: ids[0] != ids[1] || ids[2] != ids[3],
            capabilities: (0, 0, None),
            entry: app.image.layout.entry,
            interpreter_base: ld.as_deref().map_or(0, |loader| loader.image.layout.bias),
            phdr: app.image.layout.phdr,
            phnum: app.image.layout.phnum,
            extra: &[],
        }
        .build(argc, envc, strings.split(|&b| b == 0), entropy)
        .map_err(|e| match e {
            trames_kernel::image::Error::Arguments(_) => 7u32,
            trames_kernel::image::Error::Allocation => 12,
        })?;
        let sp = plan.sp;
        if replace.is_some()
            && !trames_kernel::image::fits_space(crate::memory::address_limit(), || {
                // The segment plan resolves overlapping loads and places the
                // interpreter above the program. Holes between loads are free.
                let top = super::memory::STACK_TOP;
                let stack = trames_kernel::regions::initial_stack(top, sp, soft);
                let loads = app
                    .image
                    .loads
                    .iter()
                    .chain(ld.iter().flat_map(|plan| plan.image.loads.iter()));
                top - stack.start + loads.map(|segment| segment.size).sum::<u64>()
            })
        {
            return Ok(None);
        }
        // Reserve every data and table frame before retiring the old mappings.
        if plan.auxv().len() > super::memory::AUX_BYTES || !crate::memory::stack_room(sp) {
            return Err(12);
        }
        if let Some((reset, _)) = replace {
            reset(app.image.layout.end);
        }
        let entry = ld.as_deref().unwrap_or(app).image.layout.entry;
        app.install(false, &page);
        if let Some(loader) = ld {
            loader.install(true, &page)
        }
        super::memory::prepare_stack(sp, soft);
        super::memory::save_auxv(plan.auxv());
        // SAFETY: every page from sp through STACK_TOP is private and writable.
        // The prepared kernel buffer does not overlap the new user stack.
        unsafe { ptr::copy_nonoverlapping(plan.bytes.as_ptr(), sp as *mut u8, plan.bytes.len()) }
        Ok(Some((Start { entry, sp }, app.image.layout.end)))
    }
}
