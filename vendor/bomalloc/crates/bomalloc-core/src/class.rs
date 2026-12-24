//! Layout classification must be identical at allocation and release.
use core::alloc::Layout;

use crate::{PAGE_SIZE, SEGMENT_SIZE, SLICE_SIZE};

pub(crate) const MIN: usize = 16;
const LINEAR: usize = 8;
const FIRST: usize = MIN * LINEAR;
// Seven 4608-byte objects fit in a 32 KiB slice. This also covers
// one page of data with a modest inline header. Stricter alignments
// that would exceed this stride still require two whole pages.
pub(crate) const MAX_SMALL: usize = PAGE_SIZE + PAGE_SIZE / LINEAR;
pub(crate) const CLASSES: usize = 1 + LINEAR * (1 + (PAGE_SIZE / FIRST).ilog2() as usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Class {
    pub index: usize,
    pub stride: usize,
}

// Round to the requested alignment before indexing. Every class step is
// a power of two, so rounding again to its stride preserves that alignment.
const TABLE: [Class; MAX_SMALL / MIN] = {
    let mut classes = [Class {
        index: 0,
        stride: MIN,
    }; MAX_SMALL / MIN];
    let mut i = 0;
    let mut stride = MIN;
    let mut index = 0;
    while i < classes.len() {
        if i * MIN >= stride {
            let band = if stride < FIRST {
                0
            } else {
                stride.ilog2() - FIRST.ilog2()
            };
            stride += MIN << band;
            index += 1;
        }
        classes[i] = Class { index, stride };
        i += 1;
    }
    assert!(index + 1 == CLASSES && stride == MAX_SMALL);
    classes
};

const MAX_PAGES: usize = 32;
// The page reserve records drained run lengths in one bit per page count.
const _: () = assert!(MAX_PAGES <= u32::BITS as usize);
pub(crate) const GUARANTEED_LIMIT: usize = 16 * PAGE_SIZE;
pub(crate) const BINS: usize = CLASSES + MAX_PAGES - 1;
const STEPS: usize = PAGE_SIZE / MIN;
const _: () = assert!(MAX_PAGES * PAGE_SIZE <= u32::MAX as usize);

// One byte per aligned size lets small objects and exact page runs use
// the same lookup. Keys for page counts 2..=MAX_PAGES follow the small
// classes. An alignment up to a page cannot change the page count.
const KEYS: [u8; MAX_PAGES * STEPS] = {
    assert!(BINS <= 256);
    let mut keys = [0; MAX_PAGES * STEPS];
    let mut i = 0;
    while i < keys.len() {
        let key = if i < TABLE.len() {
            TABLE[i].index
        } else {
            CLASSES - 1 + i / STEPS
        };
        assert!(key < BINS);
        keys[i] = key as u8;
        i += 1;
    }
    keys
};

// The final 16-byte step of each bin is its exact usable capacity.
pub(crate) const STRIDES: [u32; BINS] = {
    let mut bytes = [0; BINS];
    let mut i = 0;
    while i < KEYS.len() {
        bytes[KEYS[i] as usize] = ((i + 1) * MIN) as u32;
        i += 1;
    }
    bytes
};

pub(crate) const GUARANTEED_BYTES: usize = {
    let mut sum = 0;
    let mut i = 0;
    while i < BINS {
        let stride = STRIDES[i] as usize;
        assert!(stride != 0);
        if stride <= GUARANTEED_LIMIT {
            sum += stride;
        }
        i += 1;
    }
    sum
};

// Call with a nonempty layout. The const assertion in KEYS proves
// this min is an identity. It exposes the bound to the optimizer at
// both subsequent array accesses without unchecked indexing.
#[inline(always)]
pub(crate) fn bin(layout: Layout) -> Option<usize> {
    if layout.align() > PAGE_SIZE {
        return None;
    }
    let index = ((layout.size() - 1) | (layout.align() - 1)) / MIN;
    KEYS.get(index).map(|&key| (key as usize).min(BINS - 1))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Route {
    Small(Class),
    Pages { count: usize, align: usize },
    Direct,
}

impl Route {
    // Reuse the size class or exact page count already known during resize.
    #[inline(always)]
    pub(crate) fn bin(self) -> Option<usize> {
        match self {
            Self::Small(class) => Some(class.index),
            // A single page at unit alignment always falls in a small class.
            Self::Pages { count, align: 1 } if count <= MAX_PAGES => Some(CLASSES + count - 2),
            _ => None,
        }
    }
}

// For nonempty requests already known to be outside the small classes.
#[inline]
pub(crate) fn page_count(size: usize, align: usize) -> Option<usize> {
    debug_assert_ne!(size, 0);
    if size <= SEGMENT_SIZE / 2 && align <= SEGMENT_SIZE / 2 {
        Some(size.div_ceil(PAGE_SIZE))
    } else {
        None
    }
}

#[inline]
pub(crate) fn route(layout: Layout) -> Route {
    let size = layout.size().max(1);
    let last = (size - 1) | (layout.align() - 1);
    if last < MAX_SMALL {
        Route::Small(TABLE[last / MIN])
    } else if let Some(count) = page_count(size, layout.align()) {
        Route::Pages {
            count,
            align: (layout.align() / PAGE_SIZE).max(1),
        }
    } else {
        Route::Direct
    }
}

const _: () = assert!(SLICE_SIZE % PAGE_SIZE == 0 && PAGE_SIZE == 4096);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_are_dense_and_never_mix_strides() {
        let mut sizes = [0; CLASSES];
        for size in 1..=MAX_SMALL {
            for shift in 0..=PAGE_SIZE.ilog2() {
                let align = 1 << shift;
                let l = Layout::from_size_align(size, align).unwrap();
                let Route::Small(Class { index, stride }) = route(l) else {
                    assert!(size > PAGE_SIZE && align > PAGE_SIZE / LINEAR);
                    continue;
                };
                assert!(stride >= size && stride <= MAX_SMALL);
                assert_eq!(stride % align, 0);
                let prior = &mut sizes[index];
                assert!(*prior == 0 || *prior == stride);
                *prior = stride;
                if size >= FIRST && align <= MIN {
                    assert!(stride * 8 <= size * 9);
                }
            }
        }
        assert_eq!(sizes.iter().sum::<usize>(), 49 * 1024 + MAX_SMALL);
        assert_eq!(sizes[0], MIN);
        assert_eq!(sizes[CLASSES - 1], MAX_SMALL);
        assert!(sizes.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn every_buffered_request_matches_the_release_route() {
        assert_eq!(GUARANTEED_BYTES, 589 * 1024 + MAX_SMALL);
        for size in 1..=MAX_PAGES * PAGE_SIZE + 1 {
            for shift in 0..=PAGE_SIZE.ilog2() + 1 {
                let layout = Layout::from_size_align(size, 1 << shift).unwrap();
                let route = route(layout);
                assert_eq!(route.bin(), bin(layout), "{layout:?}");
                let expected = match route {
                    Route::Small(class) => Some((class.index, class.stride)),
                    Route::Pages { count, align: 1 } if count <= MAX_PAGES => {
                        Some((CLASSES + count - 2, count * PAGE_SIZE))
                    }
                    _ => None,
                };
                let got = bin(layout).map(|i| (i, STRIDES[i] as usize));
                assert_eq!(got, expected, "{layout:?}");
                if let Some((_, stride)) = got {
                    assert!(stride >= size && stride % layout.align() == 0);
                }
            }
        }
    }
}
