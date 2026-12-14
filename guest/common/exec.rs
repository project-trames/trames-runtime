// SPDX-License-Identifier: GPL-3.0-or-later
//! Preflight a PIE and its interpreter before replacing any user mapping.
//! The provider supplies file bytes, paths and arguments, never user PTEs.
use super::{
    finish,
    root::{Root, FILE},
};
use alloc::{borrow::Cow, vec::Vec};
use core::{cell::Cell, ptr, slice};
use trames_execution::{
    elf::{Header, Layout, Segment, PAGE_SIZE, PH_SIZE},
    memory::Permissions,
    GuestAbi,
};
use trames_kernel::files::permission::Inode;

// The provider supplies no stage-1 user mappings. The image, brk and
// file/anonymous mmap occupy one contiguous user arena above device VAs.
pub const BASE: u64 = 512 << 20;
pub const SIZE: u64 = 64 << 20;
const INPUT: usize = 0x800000;
const LIMIT: usize = 10 << 20;
const STRINGS: u64 = 0x1ef000;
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

struct Plan<'a> {
    bytes: &'a [u8],
    segments: [Option<Segment>; 16],
    layout: Layout,
}

impl<'a> Plan<'a> {
    fn parse<A: GuestAbi>(bytes: &'a [u8], bias: u64, interp: Option<&[u8]>) -> Result<Self, u32> {
        let header = Header::<A>::parse(bytes, bias).map_err(|_| 0xe012u32)?;
        if header.interpreter != interp {
            return Err(0xe013);
        }
        let mut segments: [Option<Segment>; 16] = [None; 16];
        let mut used = 0;

        let mut error = None;
        let layout =
            header
                .plan(|s| {
                    if error.is_some() {
                        return;
                    }
                    if used == segments.len()
                        || s.base < bias
                        || s.base
                            .checked_add(s.size)
                            .is_none_or(|end| end > BASE + SIZE)
                    {
                        error = Some(0xe014);
                        return;
                    }
                    let (start, end, file_pages) = s.file_range(bytes.len());
                    if start > end || end - start > s.size as usize {
                        error = Some(0xe014);
                        return;
                    }
                    let (file, anon) = s.protections::<A>();
                    if segments[..used].iter().flatten().any(|other| {
                        s.base < other.base + other.size && other.base < s.base + s.size
                    }) {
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
                    segments[used] = Some(s);
                    used += 1;
                })
                .map_err(|_| 0xe016u32)?;
        if let Some(e) = error {
            return Err(e);
        }
        if layout.bias != bias {
            return Err(0xe014);
        }
        Ok(Self {
            bytes,
            segments,
            layout,
        })
    }

    fn phdr(&self) -> Result<u64, u32> {
        for s in self.segments.iter().flatten() {
            let (start, end, _) = s.file_range(self.bytes.len());
            if start <= self.layout.phoff && self.layout.phend <= end {
                return Ok(s.base + (self.layout.phoff - start) as u64);
            }
        }
        Err(0xe017)
    }

    fn install<A: GuestAbi>(&self, page: &impl Fn(u64, Permissions, &[u8])) {
        for s in self.segments.iter().flatten() {
            let (start, end, file_pages) = s.file_range(self.bytes.len());
            let data = &self.bytes[start..end];
            let (file, anon) = s.protections::<A>();
            for offset in (0..s.size).step_by(PAGE_SIZE as usize) {
                let p = if offset < file_pages { file } else { anon };
                let part = data.get(offset as usize..).unwrap_or_default();
                page(
                    s.base + offset,
                    p,
                    &part[..part.len().min(PAGE_SIZE as usize)],
                );
            }
        }
    }
}

pub fn load<A: GuestAbi>(
    page: impl Fn(u64, Permissions, &[u8]),
    check: impl Fn(Inode, u32) -> Result<(), u32> + Copy,
) -> (Start, u64, Root) {
    // SAFETY: boot owns the launch record and the fixed input windows.
    let [volume, argc, envc, size, path] = unsafe { (0x11f050 as *const [usize; 5]).read() };
    if volume > LIMIT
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
            slice::from_raw_parts(INPUT as *const u8, volume),
            slice::from_raw_parts(0x121000 as *const u8, path),
            slice::from_raw_parts(0x120000 as *const u8, size),
        )
    };
    let root = Root::mount(archive).unwrap_or_else(|| finish(0xe01a));
    let image = Image {
        root: &root,
        cwd: 0,
        name,
        strings,
        argc,
        envc,
        ids: [0; 4],
        missing: &Cell::new(None),
    };
    let (start, heap) = image
        .launch::<A>(page, check, None)
        .unwrap_or_else(|e| finish(e));
    (start, heap, root)
}

pub struct Image<'a> {
    pub root: &'a Root,
    pub cwd: usize,
    pub name: &'a [u8],
    pub strings: &'a [u8],
    pub argc: usize,
    pub envc: usize,
    pub ids: [u32; 4],
    pub missing: &'a Cell<Option<(usize, usize)>>,
}

impl Image<'_> {
    #[inline(never)]
    pub fn launch<A: GuestAbi>(
        self,
        page: impl Fn(u64, Permissions, &[u8]),
        check: impl Fn(Inode, u32) -> Result<(), u32> + Copy,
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
            missing,
        } = self;
        let size = strings.len();
        if size > 4096 || name.len() > 4096 || argc == 0 || argc + envc > MAX_ITEMS {
            return Err(7);
        }
        let mut available = super::root::BLOCKS;
        let mut executable = |path: &[u8]| -> Result<Cow<'_, [u8]>, u32> {
            let id = root.resolve(cwd, path, true, check).map_err(|e| {
                if replace.is_some() {
                    e
                } else {
                    0xe013
                }
            })?;
            let node = root.node(id);
            if node.kind() != FILE || check(node.inode(), 1).is_err() {
                return Err(if replace.is_some() { 13 } else { 0xe01b });
            }
            if !root.writable(id) {
                return Ok(Cow::Borrowed(node.data));
            }
            // Both writable inputs need to be resident before commit.
            // Never fault in more blocks than can coexist in the cache.
            let size = root.length(id);
            available = available
                .checked_sub(size.div_ceil(super::root::BLOCK_SIZE))
                .ok_or(8u32)?;
            // Check residency before allocating or copying the image.
            for pos in (0..size).step_by(super::root::BLOCK_SIZE) {
                if root.range(id, pos).is_none() {
                    missing.set(Some((id, pos)));
                    return Err(11);
                }
            }
            let mut image = Vec::new();
            image.try_reserve_exact(size).map_err(|_| 12u32)?;
            while image.len() < size {
                image.extend_from_slice(root.range(id, image.len()).unwrap());
            }
            Ok(Cow::Owned(image))
        };
        let program = executable(name)?;
        let linker = Header::<A>::parse(&program, BASE)
            .map_err(|_| 0xe012u32)?
            .interpreter
            .ok_or(0xe013u32)?;
        let app = Plan::parse::<A>(&program, BASE, Some(linker))?;
        let loader = executable(linker)?;
        let ld = Plan::parse::<A>(
            &loader,
            app.layout.end.next_multiple_of(65536).max(BASE + SIZE / 2),
            None,
        )?;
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
            ld.layout.bias,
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
            0,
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
        // All fallible work precedes the commit. The two layouts occupy
        // disjoint ranges in a fully backed fixed-size address space.
        let entropy = if let Some((reset, sample)) = replace {
            reset(app.layout.end);
            sample
        } else {
            // SAFETY: immutable boot-time AT_RANDOM sample.
            unsafe { (0x11f080 as *const [u8; 16]).read() }
        };
        app.install::<A>(&page);
        ld.install::<A>(&page);
        // SAFETY: checked strings fit one page and the bounded argc, envp
        // and auxiliary vector end below the private 16-byte entropy sample.
        unsafe {
            ptr::copy_nonoverlapping(strings.as_ptr(), STRINGS as *mut u8, size);
            ptr::copy_nonoverlapping(name.as_ptr(), filename as *mut u8, name.len());
            ((STRINGS - 1) as *mut u8).write(0);
            ptr::copy_nonoverlapping(entropy.as_ptr(), random as *mut u8, 16);
            ptr::copy_nonoverlapping(stack.as_ptr(), sp as *mut u64, end);
        }
        Ok((
            Start {
                entry: ld.layout.entry,
                sp,
            },
            app.layout.end,
        ))
    }
}
