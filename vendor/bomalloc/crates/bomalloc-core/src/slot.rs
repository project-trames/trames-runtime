//! An active slice has one consumer and arbitrarily many remote producers.
use crate::protocol;
use core::cell::UnsafeCell;
use core::ptr::{self, null_mut};
use core::sync::atomic::AtomicU64;

use crate::SLICE_SIZE;
use crate::class::{Class, MIN};

const WORDS: usize = SLICE_SIZE / MIN / 64;
const _: () = assert!(SLICE_SIZE % (MIN * 64) == 0);

// Keep the producer inbox off the consumer's write-intensive line,
// including on CPUs with 128-byte cache lines. All slots still fit
// entirely inside the existing 32 KiB segment header.
#[repr(C)]
pub(crate) struct Slot {
    incoming: [AtomicU64; WORDS],
    state: UnsafeCell<State>,
}

#[repr(align(128))]
pub(crate) struct State {
    class: usize,
    base: *mut u8,
    bump: *mut u8,
    free: *mut u8,
    ready: u64,
    offset: usize,
    cursor: usize,
    words: usize,
    fresh: u16,
    // Objects in transit and on incoming are still outstanding. Only the
    // consumer subtracts them, after acquiring their return bits.
    outstanding: u16,
}

impl Slot {
    pub const fn new() -> Self {
        Self {
            incoming: [const { AtomicU64::new(0) }; WORDS],
            state: UnsafeCell::new(State {
                class: 0,
                base: null_mut(),
                bump: null_mut(),
                free: null_mut(),
                ready: 0,
                offset: 0,
                cursor: 0,
                words: 0,
                fresh: 0,
                outstanding: 0,
            }),
        }
    }

    // SAFETY: only the lease holder, or a directory visitor that observes
    // the lease released, may access the state. Producers never touch it.
    pub unsafe fn state(&self) -> *mut State {
        self.state.get()
    }

    // SAFETY: block is a live object at an exact multiple of its stride.
    pub unsafe fn target(
        slot: *const Self,
        block: *mut u8,
        stride: usize,
    ) -> (*const AtomicU64, u64) {
        // SAFETY: every stride is at least MIN. The quotient is the
        // exact object index, including for non-power-of-two strides.
        let index = (block.addr() % SLICE_SIZE) / stride;
        (
            unsafe { &raw const (*slot).incoming[index / 64] },
            1 << (index % 64),
        )
    }

    // SAFETY: caller is the sole consumer. Move at most one word to its
    // private bitmap. The base carries the allocation's original provenance.
    pub unsafe fn drain(&self) {
        let state = unsafe { &mut *self.state.get() };
        debug_assert_eq!(state.ready, 0);
        for _ in 0..state.words {
            let idx = state.cursor;
            state.cursor = if idx + 1 == state.words { 0 } else { idx + 1 };
            let ready = protocol::take_returns(&self.incoming[idx]);
            if ready != 0 {
                state.ready = ready;
                state.offset = idx * 64;
                #[cfg(feature = "bench-counters")]
                crate::inspect::DRAINED.fetch_add(
                    ready.count_ones() as usize,
                    core::sync::atomic::Ordering::Relaxed,
                );
                state.outstanding -= ready.count_ones() as u16;
                return;
            }
        }
    }

    // SAFETY: a directory visitor exclusively owns the unleased state.
    pub unsafe fn matches(&self, class: Class) -> bool {
        unsafe { (*self.state.get()).class == class.index }
    }

    // SAFETY: same as matches. Prefer returned blocks to new capacity.
    pub unsafe fn adopt(&self) -> bool {
        let state = self.state.get();
        if unsafe { (*state).ready == 0 && (*state).outstanding != 0 } {
            unsafe { self.drain() };
        }
        let state = unsafe { &*state };
        !state.free.is_null() || state.fresh != 0 || state.ready != 0
    }

    // SAFETY: no new lease can be granted until the visitor finishes.
    pub unsafe fn retire(&self) -> bool {
        let state = unsafe { &mut *self.state.get() };
        if !protocol::retire_returns(&self.incoming[..state.words], state.outstanding) {
            return false;
        }
        #[cfg(feature = "bench-counters")]
        crate::inspect::DRAINED.fetch_add(
            state.outstanding as usize,
            core::sync::atomic::Ordering::Relaxed,
        );
        state.outstanding = 0;
        true
    }
}

impl State {
    // SAFETY: base starts a fresh, exclusively owned SLICE_SIZE region
    // in the segment, at least SLICE_SIZE-aligned.
    pub unsafe fn start(&mut self, class: Class, base: *mut u8) {
        debug_assert!(self.idle());
        self.class = class.index;
        self.cursor = 0;
        self.ready = 0;
        let capacity = SLICE_SIZE / class.stride;
        self.words = capacity.div_ceil(64);
        self.base = base;
        self.bump = base;
        self.free = null_mut();
        self.fresh = capacity as u16;
    }

    pub fn idle(&self) -> bool {
        self.outstanding == 0
    }

    #[inline]
    pub fn take(&mut self, class: Class) -> *mut u8 {
        debug_assert_eq!(self.class, class.index);
        let block = if !self.free.is_null() {
            let block = self.free;
            // SAFETY: put initialized this link and the consumer owns it.
            self.free = unsafe { block.cast::<*mut u8>().read() };
            block
        } else if self.ready != 0 {
            let index = self.offset + self.ready.trailing_zeros() as usize;
            self.ready &= self.ready - 1;
            // SAFETY: only releases of complete live objects can set
            // these bits. The current lease fixes the stride.
            unsafe { self.base.add(index * class.stride) }
        } else if self.fresh != 0 {
            let block = self.bump;
            self.fresh -= 1;
            // SAFETY: fresh counts only complete strides within the slice.
            self.bump = unsafe { block.add(class.stride) };
            block
        } else {
            return null_mut();
        };
        self.outstanding += 1;
        block
    }

    // SAFETY: block is a unique outstanding object of this class and slice.
    #[inline]
    pub unsafe fn put(&mut self, block: *mut u8) {
        // SAFETY: every slot has at least 16 bytes and 16-byte alignment.
        unsafe { ptr::write(block.cast::<*mut u8>(), self.free) };
        self.free = block;
        self.outstanding -= 1;
    }
}
