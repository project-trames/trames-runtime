// SPDX-License-Identifier: GPL-3.0-or-later
//! Stage the program and any interpreter before replacing the active user mappings. Only owned
//! metadata and offsets survive an I/O wait. The cache may evict every block
//! already consumed, including block zero.
use super::{Header, Plan, Root, BASE, SIZE};
use alloc::{boxed::Box, vec::Vec};
use core::ops::Range;
use trames_execution::GuestAbi;

#[derive(Default)]
pub struct Stage {
    app: Input,
    ld: Input,
    // Valid after successful prepare. IDs from the last resolution
    // refer to the paths actually installed, including hardlink aliases.
    pub inputs: (usize, Option<usize>),
    pub missing: Option<(usize, usize)>,
}

#[derive(Default)]
struct Input {
    identity: Option<(u64, u64)>,
    metadata: Vec<(Range<usize>, Vec<u8>)>,
    plan: Option<Box<Plan>>,
    segment: usize,
    copied: usize,
}

struct Reader<'a> {
    root: &'a Root,
    missing: &'a mut Option<(usize, usize)>,
}

impl Reader<'_> {
    fn read(
        &mut self,
        id: usize,
        at: usize,
        out: &mut [u8],
        copied: &mut usize,
    ) -> Result<(), u32> {
        while *copied < out.len() {
            let pos = at + *copied;
            let Some(bytes) = self.root.range(id, pos) else {
                *self.missing = Some((id, pos));
                return Err(11);
            };
            let n = bytes.len().min(out.len() - *copied);
            if n == 0 {
                return Err(5);
            }
            out[*copied..*copied + n].copy_from_slice(&bytes[..n]);
            *copied += n;
        }
        Ok(())
    }
}

impl Input {
    fn inspect<A: GuestAbi>(
        &mut self,
        reader: &mut Reader<'_>,
        id: usize,
        bias: u64,
    ) -> Result<(), u32> {
        let root = reader.root;
        // Re-resolve on resume. A replacement or even a same-size write
        // through another hardlink must never splice two executable images.
        let identity = (root.number(id), root.revision(id));
        if *self.identity.get_or_insert(identity) != identity {
            return Err(26);
        }
        if self.plan.is_some() {
            return Ok(());
        }
        let length = root.length(id);
        let archive = (!root.writable(id)).then(|| root.node(id).data);
        let plan = if let Some(bytes) = archive {
            let header = Header::<A>::parse(bytes, bias).map_err(|_| 0xe012u32)?;
            Plan::parse(header, bias, length, archive)?
        } else {
            loop {
                // At most three bounded records. Fill a missing record
                // completely before lending any part of it to the parser.
                if let Some((range, buf)) = self.metadata.last_mut() {
                    reader.read(id, range.start, buf, &mut self.copied)?;
                }
                let mut need = None;
                let result = Header::<A>::parse_with(length, bias, |range| {
                    if let Some((_, bytes)) = self.metadata.iter().find(|(r, _)| *r == range) {
                        Some(bytes.as_slice())
                    } else {
                        need = Some(range);
                        None
                    }
                });
                if let Some(range) = need {
                    let mut bytes = Vec::new();
                    bytes.try_reserve_exact(range.len()).map_err(|_| 12u32)?;
                    bytes.resize(range.len(), 0);
                    self.metadata.push((range, bytes));
                    self.copied = 0;
                    continue;
                }
                break Plan::parse(result.map_err(|_| 0xe012u32)?, bias, length, None)?;
            }
        };
        if bias != BASE && plan.interpreter.is_some() {
            return Err(0xe013);
        }
        self.metadata.clear();
        self.copied = 0;
        self.plan = Some(Box::new(plan));
        Ok(())
    }

    fn stage(
        &mut self,
        reader: &mut Reader<'_>,
        id: usize,
        scratch: &mut [u8],
    ) -> Result<&Plan, u32> {
        let plan = self.plan.as_deref().unwrap();
        if plan.archive.is_some() {
            return Ok(plan);
        }
        // Plan::parse checks the full virtual span and forbids overlapping
        // segments. The interpreter's bias is above the application's end.
        for segment in &plan.segments[self.segment..] {
            let (start, end, _) = segment.file_range(plan.length);
            let at = (segment.base - BASE) as usize;
            let dest = scratch.get_mut(at..at + (end - start)).ok_or(12u32)?;
            reader.read(id, start, dest, &mut self.copied)?;
            self.copied = 0;
            self.segment += 1;
        }
        Ok(plan)
    }
}

impl Stage {
    pub(super) fn prepare<A: GuestAbi>(
        &mut self,
        root: &Root,
        name: &[u8],
        resolve: impl Fn(&[u8]) -> Result<usize, u32>,
        scratch: &mut [u8],
    ) -> Result<(&Plan, Option<&Plan>), u32> {
        self.missing = None;
        let mut reader = Reader {
            root,
            missing: &mut self.missing,
        };
        let program = resolve(name)?;
        self.app.inspect::<A>(&mut reader, program, BASE)?;
        let app = self.app.stage(&mut reader, program, scratch)?;
        let Some(path) = app.interpreter.as_deref() else {
            self.inputs = (program, None);
            return Ok((app, None));
        };
        let loader = resolve(path)?;
        let bias = app.layout.end.next_multiple_of(65536).max(BASE + SIZE / 2);
        self.ld.inspect::<A>(&mut reader, loader, bias)?;
        let ld = self.ld.stage(&mut reader, loader, scratch)?;
        self.inputs = (program, Some(loader));
        Ok((app, Some(ld)))
    }
}
