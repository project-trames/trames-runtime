// SPDX-License-Identifier: GPL-3.0-or-later
//! Names describe intervals, never resident pages. No per-page allocations
//! or walks over the size of a sparse reservation.
use super::*;
use core::ops::Range;

#[derive(Clone)]
struct Span {
    area: Range<u64>,
    label: Rc<[u8]>,
}

#[derive(Clone, Default)]
pub(super) struct Names(Vec<Span>);

impl Names {
    // At most one original interval can be split in two. Reserve before
    // changing any mapping so unmap and fixed replacement cannot fail late.
    fn reserve(&mut self, extra: usize) -> Result<(), u32> {
        self.0.try_reserve(extra).map_err(|_| 12)
    }

    fn replace(&mut self, area: Range<u64>, label: Option<&Rc<[u8]>>) {
        let spans = &mut self.0;
        let mut i = spans.partition_point(|s| s.area.end <= area.start);
        let end = spans.partition_point(|s| s.area.start < area.end);
        if i < end {
            let last = &spans[end - 1];
            let right = (last.area.end > area.end).then(|| Span {
                area: area.end..last.area.end,
                label: last.label.clone(),
            });
            if spans[i].area.start < area.start {
                spans[i].area.end = area.start;
                i += 1;
            }
            spans.drain(i..end);
            if let Some(next) = right {
                spans.insert(i, next);
            }
        }
        if let Some(label) = label {
            let mut area = area;
            if i > 0 && spans[i - 1].area.end == area.start && spans[i - 1].label == *label {
                i -= 1;
                area.start = spans.remove(i).area.start;
            }
            if i < spans.len() && spans[i].area.start == area.end && spans[i].label == *label {
                area.end = spans.remove(i).area.end;
            }
            spans.insert(
                i,
                Span {
                    area,
                    label: label.clone(),
                },
            );
        }
    }

    pub(super) fn piece(&self, at: u64, end: u64) -> (u64, Option<&[u8]>) {
        let i = self.0.partition_point(|s| s.area.end <= at);
        match self.0.get(i) {
            Some(s) if s.area.start <= at => (end.min(s.area.end), Some(&s.label)),
            Some(s) => (end.min(s.area.start), None),
            None => (end, None),
        }
    }
}

impl Map {
    pub(super) fn forget(&mut self, area: Range<u64>) -> Result<(), u32> {
        if let Some(names) = &mut self.names {
            names.reserve(1)?;
            names.replace(area, None);
        }
        Ok(())
    }
}

pub(in crate::memory::address) fn changing<T>(
    area: Range<u64>,
    change: impl FnOnce() -> Result<T, u32>,
) -> Result<T, u32> {
    with_map(|m| {
        if let Some(names) = &mut m.names {
            names.reserve(1)?;
            let result = change()?;
            names.replace(area, None);
            Ok(result)
        } else {
            change()
        }
    })
}

pub(crate) fn name_area(start: u64, len: u64, ptr: u64) -> Result<u64, u32> {
    let label = if ptr == 0 {
        None
    } else {
        let mut bytes = [0; 80];
        let n = crate::memory::read_string(ptr, &mut bytes)?;
        if n == bytes.len()
            || bytes[..n]
                .iter()
                .any(|&c| !(32..=126).contains(&c) || b"\\`$[]".contains(&c))
        {
            return Err(22);
        }
        Some(Rc::<[u8]>::from(&bytes[..n]))
    };
    if !start.is_multiple_of(PAGE_SIZE) {
        return Err(22);
    }
    let end = start
        .checked_add(len.checked_next_multiple_of(PAGE_SIZE).ok_or(22u32)?)
        .ok_or(22u32)?;
    if start == end {
        return Ok(0);
    }

    with_map(|m| {
        let mut cursor = start;
        let mut hole = false;
        // Linux edits both sides of a hole before reporting ENOMEM.
        // A file-backed VMA instead stops the walk immediately with EBADF.
        let mut visit = |range: Range<u64>, file: bool| {
            let lo = range.start.max(start);
            let hi = range.end.min(end);
            if lo >= hi {
                return Ok(());
            }
            if file {
                return Err(9u32);
            }
            hole |= lo > cursor;
            cursor = hi;
            if label.is_some() || m.names.is_some() {
                let names = m.names.get_or_insert_with(Default::default);
                names.reserve(2)?;
                names.replace(lo..hi, label.as_ref());
            }
            Ok(())
        };
        if start < BASE + SIZE && end > BASE {
            let mut i = index(start.max(BASE));
            let stop = index(end.min(BASE + SIZE));
            while i < stop {
                if !m.mapped[i] {
                    i += 1;
                    continue;
                }
                let first = i;
                while i < stop
                    && m.mapped[i]
                    && matches!(m.pages[i].origin, Origin::Anonymous | Origin::Heap)
                {
                    i += 1;
                }
                if i == first {
                    return Err(9);
                }
                visit(address(first)..address(i), false)?;
            }
        }
        if start >= BASE + SIZE && sparse::anonymous(start..end) {
            visit(start..end, false)?;
        } else if end > BASE + SIZE {
            sparse::visit(owner_id(), |area, _, backing, _| {
                visit(area, backing.is_some())
            })?;
        }
        if hole || cursor != end {
            Err(12)
        } else {
            Ok(0)
        }
    })
}
