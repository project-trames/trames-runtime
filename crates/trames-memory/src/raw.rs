// SPDX-License-Identifier: GPL-3.0-or-later
//! Keep host guard-page probes with the memory adapter.
pub(crate) use trames_shared::memory::raw::*;

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};
    #[cfg(any(unix, windows))]
    struct Guarded {
        base: *mut u8,
        size: usize,
    }
    #[cfg(any(unix, windows))]
    impl Guarded {
        fn new() -> Self {
            let size = trames_platform::page_size();
            #[cfg(unix)]
            let base = unsafe {
                let base = libc::mmap(
                    core::ptr::null_mut(),
                    size * 3,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                assert_ne!(base, libc::MAP_FAILED);
                assert_eq!(
                    libc::mprotect(
                        base.cast::<u8>().add(size).cast(),
                        size,
                        libc::PROT_READ | libc::PROT_WRITE
                    ),
                    0
                );
                base.cast()
            };
            #[cfg(windows)]
            let base = unsafe {
                use windows_sys::Win32::System::Memory::*;
                let base = VirtualAlloc(
                    core::ptr::null(),
                    size * 3,
                    MEM_RESERVE | MEM_COMMIT,
                    PAGE_NOACCESS,
                )
                .cast::<u8>();
                assert!(!base.is_null());
                let mut previous = 0;
                assert_ne!(
                    VirtualProtect(base.add(size).cast(), size, PAGE_READWRITE, &mut previous),
                    0
                );
                base
            };
            Self { base, size }
        }
        fn bytes(&self) -> *mut u8 {
            self.base.wrapping_add(self.size)
        }
    }
    #[cfg(any(unix, windows))]
    impl Drop for Guarded {
        fn drop(&mut self) {
            #[cfg(unix)]
            assert_eq!(unsafe { libc::munmap(self.base.cast(), self.size * 3) }, 0);
            #[cfg(windows)]
            assert_ne!(
                unsafe {
                    windows_sys::Win32::System::Memory::VirtualFree(
                        self.base.cast(),
                        0,
                        windows_sys::Win32::System::Memory::MEM_RELEASE,
                    )
                },
                0
            );
        }
    }
    #[cfg(any(unix, windows))]
    #[test]
    fn exact_copy_never_reads_or_writes_a_guard_page() {
        let source = Guarded::new();
        let destination = Guarded::new();
        unsafe {
            source.bytes().write_bytes(0x5a, source.size);
        }
        for len in (0..=257).chain([source.size - 1, source.size]) {
            for input in [0, source.size - len] {
                for output in [0, destination.size - len] {
                    unsafe {
                        destination.bytes().write_bytes(0x93, destination.size);
                        super::copy(
                            source.bytes().add(input),
                            destination.bytes().add(output),
                            len,
                        );
                        let bytes =
                            core::slice::from_raw_parts(destination.bytes(), destination.size);
                        assert!(bytes[..output].iter().all(|&x| x == 0x93));
                        assert!(bytes[output..output + len].iter().all(|&x| x == 0x5a));
                        assert!(bytes[output + len..].iter().all(|&x| x == 0x93));
                    }
                }
            }
        }
    }
    #[test]
    fn exact_copies_preserve_unaligned_ranges_and_neighbors() {
        let source: Vec<u8> = (0..4352).map(|i| (i * 37) as u8).collect();
        for start in 0..16 {
            for out in 0..16 {
                for len in (0..40).chain([63, 64, 65, 127, 255, 256, 257, 4095, 4096]) {
                    let mut destination = vec![0x93; len + 32];
                    unsafe {
                        super::copy(
                            source.as_ptr().add(start),
                            destination.as_mut_ptr().add(out),
                            len,
                        );
                    }
                    assert_eq!(&destination[out..out + len], &source[start..start + len]);
                    assert!(destination[..out]
                        .iter()
                        .chain(&destination[out + len..])
                        .all(|&v| v == 0x93));
                }
            }
        }
    }
}

#[cfg(test)]
mod scalar_tests {
    use alloc::vec::Vec;
    #[test]
    fn ordinary_exact_width_reads_preserve_unaligned_and_tail_bytes() {
        let bytes: Vec<u8> = (0..65).map(|i| (i * 19) as u8).collect();
        macro_rules! check {
            ($n:literal) => {
                for at in [1, bytes.len() - $n] {
                    // SAFETY: initialized private host input, exact bounded tail.
                    let result = unsafe { super::read_array::<$n>(bytes.as_ptr().add(at)) };
                    assert_eq!(result, bytes[at..at + $n]);
                }
            };
        }
        check!(1);
        check!(2);
        check!(4);
        check!(8);
        check!(16);
        check!(32);
    }
}

#[cfg(test)]
mod scalar_write_tests {
    #[test]
    fn exact_width_writes_preserve_unaligned_values_and_adjacent_host_bytes() {
        macro_rules! check {
            ($n:literal) => {
                for at in [1, 65 - $n] {
                    let mut bytes = [0xa5; 65];
                    let value = core::array::from_fn::<_, $n, _>(|i| (i * 19) as u8);
                    // SAFETY: initialized private host buffers, exact live range.
                    unsafe { super::write_array(bytes.as_mut_ptr().add(at), value) };
                    assert_eq!(bytes[at..at + $n], value);
                    assert!(bytes[..at].iter().all(|&x| x == 0xa5));
                    assert!(bytes[at + $n..].iter().all(|&x| x == 0xa5));
                }
            };
        }
        check!(1);
        check!(2);
        check!(4);
        check!(8);
        check!(16);
        check!(32);
    }
}
