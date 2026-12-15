// SPDX-License-Identifier: GPL-3.0-or-later
//! Once-only opaque atomic callbacks over private host bytes, still region-owned.
use super::Guard;
impl Guard<'_> {
    pub(crate) fn with_read<T>(
        &self,
        offset: usize,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> T {
        self.callback_read::<false, _>(offset, len, operation)
    }
    pub(super) fn external_read<T>(
        &self,
        offset: usize,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> T {
        self.callback_read::<true, _>(offset, len, operation)
    }
    fn callback_read<const EXTERNAL: bool, T>(
        &self,
        offset: usize,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> T {
        if !matches!(self.page.addr() & 7, 5 | 6) && !(EXTERNAL && self.page().raw_compatible()) {
            return operation(self.read(offset, len));
        }
        let mut bytes = [0u8; super::PAGE];
        self.copy_read_into(offset, &mut bytes[..len]);
        operation(&bytes[..len])
    }
    pub(crate) fn with_write<T>(
        &mut self,
        offset: usize,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> T {
        self.callback_write::<false, _>(offset, len, operation)
    }
    pub(super) fn external_write<T>(
        &mut self,
        offset: usize,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> T {
        self.callback_write::<true, _>(offset, len, operation)
    }
    fn callback_write<const EXTERNAL: bool, T>(
        &mut self,
        offset: usize,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> T {
        if !matches!(self.page.addr() & 7, 5 | 6) && !(EXTERNAL && self.page().raw_compatible()) {
            return operation(self.write(offset, len));
        }
        struct Writeback {
            pointer: *mut u8,
            len: usize,
            before: [u8; super::PAGE],
            bytes: [u8; super::PAGE],
        }
        impl Drop for Writeback {
            fn drop(&mut self) {
                let mut at = 0;
                while at < self.len {
                    if self.before[at] == self.bytes[at] {
                        at += 1;
                        continue;
                    }
                    let first = at;
                    at += 1;
                    while at < self.len && self.before[at] != self.bytes[at] {
                        at += 1;
                    }
                    unsafe {
                        crate::raw::copy(
                            self.bytes.as_ptr().add(first),
                            self.pointer.add(first),
                            at - first,
                        );
                    }
                }
            }
        }
        let pointer = self.write_pointer(offset, len);
        let mut stage = Writeback {
            pointer,
            len,
            before: [0; super::PAGE],
            bytes: [0; super::PAGE],
        };
        self.copy_read_into(offset, &mut stage.before[..len]);
        stage.bytes[..len].copy_from_slice(&stage.before[..len]);
        operation(&mut stage.bytes[..len])
    }
    /// The original region/hardware guard stays held through callback, writeback
    /// and unwind. No guest slice is lent; callbacks still execute exactly once.
    pub(in crate::parallel) fn staged_atomic<T>(
        &mut self,
        offset: usize,
        len: usize,
        update: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> (T, bool) {
        assert!(len <= 16);
        struct Staged {
            pointer: *mut u8,
            len: usize,
            bytes: [u8; 16],
            before: [u8; 16],
            force: bool,
        }
        impl Drop for Staged {
            fn drop(&mut self) {
                if self.force || self.bytes[..self.len] != self.before[..self.len] {
                    // SAFETY: this local cannot outlive staged_atomic's original
                    // Guard borrow. Partial changes survive callback panic just
                    // as they did with an in-place guest callback. No retry.
                    unsafe { crate::raw::copy(self.bytes.as_ptr(), self.pointer, self.len) };
                }
            }
        }
        // Preserve original write admission/materialization even for a failed
        // compare-exchange. This returns geometry only, never a guest reference.
        let pointer = self.write_pointer(offset, len);
        let mut staged = Staged {
            pointer,
            len,
            bytes: [0; 16],
            before: [0; 16],
            force: false,
        };
        // SAFETY: exact original readable/writable transaction range; private
        // host destination, protected by the same complete region mask/gate.
        unsafe { crate::raw::copy(pointer, staged.bytes.as_mut_ptr(), len) };
        staged.before = staged.bytes;
        let result = update(&mut staged.bytes[..len]);
        staged.force = result.1;
        result // writeback Drop runs before the outer byte Guard can end
    }
}

#[cfg(test)]
mod tests {
    use super::super::MutablePage;
    use core::sync::atomic::{AtomicUsize, Ordering};
    #[test]
    fn opaque_callback_runs_once_and_preserves_partial_panic_bytes() {
        let page = MutablePage::new([41; 4096]);
        let calls = AtomicUsize::new(0);
        let unwind = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            let mut guard = page.lock(0, 8);
            guard.staged_atomic::<()>(0, 8, |bytes| {
                calls.fetch_add(1, Ordering::Relaxed);
                bytes[..4].fill(73);
                panic!("exercise opaque transaction unwind");
            })
        }));
        assert!(unwind.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let mut out = [0; 8];
        page.copy_read(0, &mut out);
        assert_eq!(out, [73, 73, 73, 73, 41, 41, 41, 41]);
        let mut guard = page.lock(0, 8);
        assert_eq!(guard.staged_atomic(0, 8, |_| (91, false)), (91, false));
    }
}
