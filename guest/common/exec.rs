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
    elf::{Header, Layout, Segment, PAGE_SIZE, PH_SIZE},
    memory::Permissions,
    GuestAbi,
};
use trames_kernel::files::permission::Inode;

// The image and brk occupy the low user arena. File and anonymous
// mappings may also use the sparse arena below the grow-down stack.
// Keep the conventional AArch64 ET_EXEC link address available.
pub const BASE: u64 = 4 << 20;
pub const SIZE: u64 = 256 << 20;
const STRINGS: u64 = super::memory::STACK_TOP - PAGE_SIZE;
pub const MAX_ITEMS: usize = 128;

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
    // BSS outside the file's last page is anonymous.
    pub file: Option<(bool, u64)>,
}

pub enum PageData {
    Archive(&'static [u8]),
    Staged(crate::memory::StagedPage),
}

struct Plan {
    staged: alloc::collections::VecDeque<crate::memory::StagedPage>,
    length: usize,
    archive: Option<&'static [u8]>,
    interpreter: Option<Vec<u8>>,
    segments: Vec<Segment>,
    layout: Layout,
}

impl Plan {
    fn parse<A: GuestAbi>(
        mut header: Header<'_, A>,
        bias: u64,
        length: usize,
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
        let mut segments: Vec<Segment> = Vec::new();

        let mut error = None;
        let layout = header
            .plan(|s| {
                if error.is_some() {
                    return;
                }
                if s.base < bias
                    || s.base
                        .checked_add(s.size)
                        .is_none_or(|end| end > BASE + SIZE)
                {
                    error = Some(0xe014);
                    return;
                }
                let (start, end, file_pages) = s.file_range(length);
                if start > end || end - start > s.size as usize {
                    error = Some(0xe014);
                    return;
                }
                let (file, anon) = s.protections::<A>();
                if segments
                    .iter()
                    .any(|other| s.base < other.base + other.size && other.base < s.base + s.size)
                {
                    error = Some(0xe015);
                    return;
                }
                for offset in (0..s.size).step_by(PAGE_SIZE as usize) {
                    let p = if offset < file_pages { file } else { anon };
                    if !p.read || p.write && p.execute {
                        error = Some(0xe015);
                        return;
                    }
                }
                if segments.try_reserve(1).is_err() {
                    error = Some(12);
                    return;
                }
                segments.push(s);
            })
            .map_err(|_| 0xe016u32)?;
        if let Some(e) = error {
            return Err(e);
        }
        // Only the main executable may have fixed addresses. PT_LOAD
        // bounds above apply to both formats, and the interpreter must
        // still be relocatable above the last application segment.
        if layout.bias != bias && !(bias == BASE && layout.bias == 0) {
            return Err(0xe014);
        }
        Ok(Self {
            staged: Default::default(),
            length,
            archive,
            interpreter,
            segments,
            layout,
        })
    }

    fn phdr(&self) -> Result<u64, u32> {
        for s in &self.segments {
            let (start, end, _) = s.file_range(self.length);
            if start <= self.layout.phoff && self.layout.phend <= end {
                return Ok(s.base + (self.layout.phoff - start) as u64);
            }
        }
        Err(0xe017)
    }

    fn install<A: GuestAbi>(&mut self, loader: bool, page: &impl Fn(u64, Permissions, ImagePage)) {
        for s in &self.segments {
            let (start, end, file_pages) = s.file_range(self.length);
            let (file, anon) = s.protections::<A>();
            for offset in (0..s.size).step_by(PAGE_SIZE as usize) {
                let p = if offset < file_pages { file } else { anon };
                let at = (offset as usize).min(end - start);
                let limit = (at + PAGE_SIZE as usize).min(end - start);
                let data = if let Some(bytes) = self.archive {
                    PageData::Archive(&bytes[start + at..start + limit])
                } else {
                    if limit == at {
                        PageData::Archive(&[])
                    } else {
                        PageData::Staged(self.staged.pop_front().unwrap())
                    }
                };
                let file = (offset < file_pages).then_some((loader, start as u64 + offset));
                page(s.base + offset, p, ImagePage { data, file });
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
        || argc > MAX_ITEMS
        || envc > MAX_ITEMS - argc
        || size > 4096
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
            slice::from_raw_parts(0x120000 as *const u8, size),
        )
    };
    let root = Root::mount(archive).unwrap_or_else(|| finish(0xe01a));
    let mut stage = Stage::default();
    let image = Image {
        root: &root,
        cwd: 0,
        name,
        strings,
        argc,
        envc,
        ids: [0; 4],
        stage: &mut stage,
    };
    let (start, heap) = image
        .launch::<A>(page, check, |_| Err(2), None)
        .unwrap_or_else(|e| finish(e));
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
    pub ids: [u32; 4],
    pub stage: &'a mut Stage,
}

impl Image<'_> {
    #[inline(never)]
    pub fn launch<A: GuestAbi>(
        self,
        page: impl Fn(u64, Permissions, ImagePage),
        check: impl Fn(Inode) -> Result<u32, u32> + Copy,
        descriptor: impl Fn(&[u8]) -> Result<usize, u32>,
        replace: Option<(fn(u64), [u8; 16])>,
    ) -> Result<(Start, u64), u32> {
        let Self {
            root,
            cwd,
            name,
            strings,
            argc,
            envc,
            ids,
            stage,
        } = self;
        let size = strings.len();
        if size > 4096 || name.len() > 4096 || argc == 0 || argc + envc > MAX_ITEMS {
            return Err(7);
        }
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
        let mut stack = [0u64; MAX_ITEMS + 48];
        stack[0] = argc as u64;
        let mut pos = 0;
        for item in 0..argc + envc {
            stack[1 + item + usize::from(item >= argc)] = STRINGS + pos as u64;
            pos += 1 + strings[pos..]
                .iter()
                .position(|&x| x == 0)
                .ok_or(0xe018u32)?;
        }
        if pos != size {
            return Err(0xe018);
        }
        let filename = STRINGS - name.len() as u64 - 1;
        let random = (filename - 16) & !15;
        let aux = [
            3,
            app.phdr()?,
            4,
            PH_SIZE as u64,
            5,
            u64::from(app.layout.phnum),
            6,
            PAGE_SIZE,
            7,
            ld.as_deref().map_or(0, |loader| loader.layout.bias),
            9,
            app.layout.entry,
            11,
            ids[0] as u64,
            12,
            ids[1] as u64,
            13,
            ids[2] as u64,
            14,
            ids[3] as u64,
            17,
            100,
            23,
            u64::from(ids[0] != ids[1] || ids[2] != ids[3]),
            25,
            random,
            31,
            filename,
            0,
            0,
        ];
        let end = 3 + argc + envc + aux.len();
        stack[end - aux.len()..end].copy_from_slice(&aux);
        let sp = (random - (end * 8) as u64) & !15;
        // All image frames are pinned. Reserve capacity for the new stack
        // and its three table levels before discarding the old image.
        if !crate::memory::stack_room(sp) {
            return Err(12);
        }
        let entropy = if let Some((reset, sample)) = replace {
            reset(app.layout.end);
            sample
        } else {
            // SAFETY: immutable boot-time AT_RANDOM sample.
            unsafe { (0x11f080 as *const [u8; 16]).read() }
        };
        let entry = ld.as_deref().unwrap_or(app).layout.entry;
        app.install::<A>(false, &page);
        if let Some(loader) = ld {
            loader.install::<A>(true, &page)
        }
        super::memory::prepare_stack(sp);
        super::memory::save_auxv(aux);
        // SAFETY: checked strings fit one page and the bounded argc, envp
        // and auxiliary vector end below the private 16-byte entropy sample.
        unsafe {
            ptr::copy_nonoverlapping(strings.as_ptr(), STRINGS as *mut u8, size);
            ptr::copy_nonoverlapping(name.as_ptr(), filename as *mut u8, name.len());
            ((STRINGS - 1) as *mut u8).write(0);
            ptr::copy_nonoverlapping(entropy.as_ptr(), random as *mut u8, 16);
            ptr::copy_nonoverlapping(stack.as_ptr(), sp as *mut u64, end);
        }
        Ok((Start { entry, sp }, app.layout.end))
    }
}
