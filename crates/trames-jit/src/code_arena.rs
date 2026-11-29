// SPDX-License-Identifier: GPL-3.0-or-later
//! Cache-private packed code. Publication happens only while this cache is cold.
use super::Code;
use std::{
    cell::Cell,
    io,
    marker::PhantomData,
    rc::{Rc, Weak},
};

#[derive(Default)]
pub(super) struct Arena {
    current: std::cell::RefCell<Weak<Page>>,
    granule: Cell<usize>,
}
pub(super) struct Page {
    pointer: *mut libc::c_void,
    length: usize,
    used: Cell<usize>,
}
#[cfg(test)]
thread_local! { static FAIL_RX: Cell<u32> = const { Cell::new(0) }; }

fn protect(page: &Page, flags: i32) -> io::Result<()> {
    #[cfg(test)]
    if flags & libc::PROT_EXEC != 0
        && FAIL_RX.with(|n| {
            let count = n.get();
            n.set(count.saturating_sub(1));
            count != 0
        })
    {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    // SAFETY: the full live anonymous mapping is owned by this thread's cache.
    if unsafe { libc::mprotect(page.pointer, page.length, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
impl Page {
    fn new(length: usize) -> io::Result<Rc<Self>> {
        // SAFETY: fresh anonymous storage, never writable and executable together.
        let pointer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if pointer == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Rc::new(Self {
            pointer,
            length,
            used: Cell::new(0),
        }))
    }
    unsafe fn append(
        owner: &Rc<Self>,
        words: &[u32],
        fixups: &[(usize, usize)],
    ) -> io::Result<Option<Code>> {
        let used = owner.used.get();
        let start = used.next_multiple_of(64);
        let bytes = std::mem::size_of_val(words);
        if start
            .checked_add(bytes)
            .is_none_or(|end| end > owner.length)
        {
            return Ok(None);
        }
        if used != 0 {
            protect(owner, libc::PROT_READ | libc::PROT_WRITE)?;
        }
        // Nothing in this RW interval allocates, calls user code or can unwind.
        // Existing fragments are quiescent and their bytes are never rewritten.
        let pointer = unsafe { owner.pointer.cast::<u8>().add(start) };
        unsafe {
            std::ptr::copy_nonoverlapping(words.as_ptr(), pointer.cast(), words.len());
            super::flush(pointer as usize, bytes);
        }
        if let Err(error) = protect(owner, libc::PROT_READ | libc::PROT_EXEC) {
            if used != 0 && protect(owner, libc::PROT_READ | libc::PROT_EXEC).is_err() {
                // A previously published page must never escape in NX/RW state.
                // Lost executable protection is fatal, just like allocator OOM;
                // no guest state or unrelated host memory is accessed afterward.
                std::process::abort();
            }
            return Err(error);
        }
        owner.used.set(start + bytes);
        let mut code = Code {
            pointer: pointer.cast(),
            words: words.len(),
            fixups: None,
            _owner: Rc::clone(owner),
            _thread: PhantomData,
        };
        if !fixups.is_empty() {
            let pairs: Vec<_> = fixups
                .iter()
                .map(|&(pc, recovery)| (pointer as usize + pc, pointer as usize + recovery))
                .collect();
            // SAFETY: exact sites in this RX fragment; Code retires the token
            // before its owner reference, including publication failure.
            code.fixups = Some(unsafe { trames_memory::NativeCodeFixups::register(&pairs) }?);
        }
        Ok(Some(code))
    }
}
impl Arena {
    /// # Safety
    /// No native frame from this arena may be executing or suspended. Cache
    /// borrows enforce this: lookup/connect run outside its native calls. Each
    /// cache has its own arena; reentrant independent engines cannot share it.
    /// Leaf helpers use independent arenas. Nothing here adds a hot entry check.
    pub(super) unsafe fn publish(
        &self,
        words: &[u32],
        fixups: &[(usize, usize)],
    ) -> io::Result<Code> {
        if words.is_empty() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let granule = if self.granule.get() != 0 {
            self.granule.get()
        } else {
            let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if size <= 0 {
                return Err(io::Error::last_os_error());
            }
            self.granule.set(size as usize);
            size as usize
        };
        let bytes = std::mem::size_of_val(words);
        if bytes <= granule {
            let current = self.current.borrow().upgrade();
            if let Some(owner) = current {
                // A failed RW transition leaves the old page RX. A failed RX
                // transition restores it before returning; either can use a new
                // page without invalidating existing code or its links.
                if let Ok(Some(code)) = unsafe { Page::append(&owner, words, fixups) } {
                    return Ok(code);
                }
            }
        }
        let owner = Page::new(bytes.div_ceil(granule) * granule)?;
        let code =
            unsafe { Page::append(&owner, words, fixups) }?.expect("fresh code mapping fits");
        if bytes <= granule {
            *self.current.borrow_mut() = Rc::downgrade(&owner);
        }
        // Large dedicated mappings never pin small survivors. One host page per
        // surviving small fragment is still the original worst-case RX bound.
        Ok(code)
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        // All fragment fixups were retired before the last owning Code dropped.
        unsafe {
            libc::munmap(self.pointer, self.length);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RET: u32 = 0xd65f03c0;
    fn words(value: u32) -> [u32; 2] {
        [0xd2800000 | (value << 5), RET]
    }
    fn permissions(code: &Code) -> String {
        let address = code.pointer as usize;
        std::fs::read_to_string("/proc/self/maps")
            .unwrap()
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let range = fields.next()?;
                let (a, b) = range.split_once('-')?;
                (usize::from_str_radix(a, 16).ok()? <= address
                    && address < usize::from_str_radix(b, 16).ok()?)
                .then(|| fields.next().unwrap().to_owned())
            })
            .unwrap()
    }
    #[test]
    fn fragments_pack_without_rewriting_live_bytes_and_retire_with_their_last_owner() {
        let arena = Arena::default();
        let a = unsafe { arena.publish(&words(42), &[]) }.unwrap();
        let expected = a.published_words().to_vec();
        let weak = Rc::downgrade(&a._owner);
        let b = unsafe { arena.publish(&words(99), &[]) }.unwrap();
        assert!(Rc::ptr_eq(&a._owner, &b._owner));
        assert_eq!(b.pointer as usize - a.pointer as usize, 64);
        assert_eq!(a.published_words(), expected);
        assert_eq!(permissions(&a), "r-xp");
        assert_eq!(unsafe { a.call_memory(std::ptr::null_mut(), 0) }, 42);
        assert_eq!(unsafe { b.call_memory(std::ptr::null_mut(), 0) }, 99);
        drop(a);
        assert!(weak.upgrade().is_some());
        drop(b);
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn independent_caches_and_large_fragments_keep_separate_page_owners() {
        let arena = Arena::default();
        let other = Arena::default();
        let a = unsafe { arena.publish(&words(1), &[]) }.unwrap();
        let b = unsafe { other.publish(&words(2), &[]) }.unwrap();
        assert!(!Rc::ptr_eq(&a._owner, &b._owner));
        let mut large = vec![0xd503201f; a._owner.length / 4 + 1];
        large[0] = RET;
        let big = unsafe { arena.publish(&large, &[]) }.unwrap();
        let c = unsafe { arena.publish(&words(3), &[]) }.unwrap();
        assert!(Rc::ptr_eq(&a._owner, &c._owner));
        assert!(!Rc::ptr_eq(&big._owner, &c._owner));
        assert_eq!(c._owner.length, arena.granule.get());
    }
    #[test]
    fn failed_append_restores_rx_before_falling_back_to_a_new_page() {
        let arena = Arena::default();
        let a = unsafe { arena.publish(&words(42), &[]) }.unwrap();
        FAIL_RX.with(|n| n.set(1));
        let b = unsafe { arena.publish(&words(99), &[]) }.unwrap();
        assert!(!Rc::ptr_eq(&a._owner, &b._owner));
        assert_eq!(permissions(&a), "r-xp");
        assert_eq!(permissions(&b), "r-xp");
        assert_eq!(unsafe { a.call_memory(std::ptr::null_mut(), 0) }, 42);
        assert_eq!(unsafe { b.call_memory(std::ptr::null_mut(), 0) }, 99);
    }
}
