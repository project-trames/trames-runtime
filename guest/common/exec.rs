// SPDX-License-Identifier: GPL-3.0-or-later
//! Boot a PIE and its ELF interpreter from an immutable launch bundle.
//! The provider supplies file bytes, paths and arguments, never user PTEs.
use super::{
    finish,
    root::{Root, FILE},
    window,
};
use core::{ptr, slice};
use trames_execution::{
    elf::{Header, Layout, Segment, PAGE_SIZE, PH_SIZE},
    memory::Permissions,
    GuestAbi,
};
use trames_kernel::files::permission::Inode;

const INPUT: usize = 0x800000;
const LIMIT: usize = 10 << 20;
const STRINGS: u64 = 0x1ef000;
const MAX_ITEMS: usize = 128;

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
    fn parse<A: GuestAbi>(bytes: &'a [u8], bias: u64, interp: Option<&[u8]>) -> Self {
        let header = Header::<A>::parse(bytes, bias).unwrap_or_else(|_| finish(0xe012));
        if header.interpreter != interp {
            finish(0xe013)
        }
        let mut segments = [None; 16];
        let mut used = 0;
        let mut pages = [false; window::COUNT];
        let layout = header
            .plan(|s| {
                let Some(first) = window::start(s.base, s.size) else {
                    finish(0xe014)
                };
                if used == segments.len() || s.base < bias {
                    finish(0xe014)
                }
                let (start, end, file_pages) = s.file_range(bytes.len());
                if start > end || end - start > s.size as usize {
                    finish(0xe014)
                }
                let (file, anon) = s.protections::<A>();
                for (i, offset) in (0..s.size).step_by(PAGE_SIZE as usize).enumerate() {
                    let p = if offset < file_pages { file } else { anon };
                    if !p.read
                        || p.write && p.execute
                        || core::mem::replace(&mut pages[first + i], true)
                    {
                        finish(0xe015)
                    }
                }
                segments[used] = Some(s);
                used += 1;
            })
            .unwrap_or_else(|_| finish(0xe016));
        if layout.bias != bias {
            finish(0xe014)
        }
        Self {
            bytes,
            segments,
            layout,
        }
    }

    fn phdr(&self) -> u64 {
        for s in self.segments.iter().flatten() {
            let (start, end, _) = s.file_range(self.bytes.len());
            if start <= self.layout.phoff && self.layout.phend <= end {
                return s.base + (self.layout.phoff - start) as u64;
            }
        }
        finish(0xe017)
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
    let executable = |path: &[u8]| {
        let id = root
            .resolve(0, path, true, check)
            .unwrap_or_else(|_| finish(0xe013));
        let node = root.node(id);
        if node.kind() != FILE || check(node.inode(), 1).is_err() {
            finish(0xe01b)
        }
        node.data
    };
    let program = executable(name);
    let linker = Header::<A>::parse(program, window::BASE)
        .unwrap_or_else(|_| finish(0xe012))
        .interpreter
        .unwrap_or_else(|| finish(0xe013));
    let app = Plan::parse::<A>(program, window::BASE, Some(linker));
    let ld = Plan::parse::<A>(
        executable(linker),
        app.layout.end.next_multiple_of(65536),
        None,
    );
    let mut stack = [0u64; MAX_ITEMS + 48];
    stack[0] = argc as u64;
    let mut pos = 0;
    for item in 0..argc + envc {
        stack[1 + item + usize::from(item >= argc)] = STRINGS + pos as u64;
        pos += 1 + strings[pos..]
            .iter()
            .position(|&x| x == 0)
            .unwrap_or_else(|| finish(0xe018));
    }
    if pos != size {
        finish(0xe018)
    }
    let random = STRINGS - 16;
    let aux = [
        3,
        app.phdr(),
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
        0,
        12,
        0,
        13,
        0,
        14,
        0,
        17,
        100,
        23,
        0,
        25,
        random,
        31,
        STRINGS,
        0,
        0,
    ];
    let end = 3 + argc + envc + aux.len();
    stack[end - aux.len()..end].copy_from_slice(&aux);
    let sp = (random - (end * 8) as u64) & !15;
    app.install::<A>(&page);
    ld.install::<A>(&page);
    // SAFETY: checked strings fit one page and the bounded argc, envp
    // and auxiliary vector end below the private 16-byte entropy sample.
    unsafe {
        ptr::copy_nonoverlapping(strings.as_ptr(), STRINGS as *mut u8, size);
        ptr::copy_nonoverlapping(0x11f080 as *const u8, random as *mut u8, 16);
        ptr::copy_nonoverlapping(stack.as_ptr(), sp as *mut u64, end);
    }
    (
        Start {
            entry: ld.layout.entry,
            sp,
        },
        app.layout.end,
        root,
    )
}
