// SPDX-License-Identifier: GPL-3.0-or-later
//! Private runtime diagnostics. Never send register values or host errors to
//! a process's fd 2, the virtual console, or the Linux /dev/kmsg stream.
#[cfg(feature = "hosted")]
pub use std::eprintln;

/// One preformatted, newline-terminated record. A logging error must not
/// change syscall completion.
#[cfg(feature = "hosted")]
pub fn line(text: &str) {
    use std::io::Write as _;
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

#[cfg(not(feature = "hosted"))]
#[macro_export]
macro_rules! eprintln {
    () => { $crate::diagnostics::line("\n") };
    ($($arg:tt)*) => {
        $crate::diagnostics::line_args(core::format_args!("{}\n", core::format_args!($($arg)*)))
    };
}

#[cfg(not(feature = "hosted"))]
pub use guest::{line, line_args, Record, JOURNAL};

#[cfg(any(test, not(feature = "hosted")))]
mod guest {
    use core::{
        cell::UnsafeCell,
        fmt::{self, Write},
        sync::atomic::{
            AtomicBool, AtomicU64,
            Ordering::{Acquire, Relaxed, Release},
        },
    };

    // Only the debug history is bounded. Neither the execution path nor the
    // lifetime of an accepted operation depends on an attached reader.
    const BYTES: usize = 384;
    pub struct Record {
        pub sequence: u64,
        pub truncated: bool,
        len: usize,
        bytes: [u8; BYTES],
    }
    impl Record {
        pub fn text(&self) -> &str {
            core::str::from_utf8(&self.bytes[..self.len]).expect("whole UTF-8 segments")
        }
    }
    impl Write for Record {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let count = s.floor_char_boundary(BYTES - self.len);
            self.bytes[self.len..self.len + count].copy_from_slice(&s.as_bytes()[..count]);
            self.len += count;
            if count == s.len() {
                Ok(())
            } else {
                Err(fmt::Error)
            }
        }
    }

    struct Slot {
        busy: AtomicBool,
        data: UnsafeCell<Option<Record>>,
    }
    // SAFETY: both readers and writers exclusively exchange owned records.
    // No reference to the cell escapes exchange, even on recursive logging.
    unsafe impl Sync for Slot {}
    impl Slot {
        fn exchange(&self, value: Option<Record>) -> Result<Option<Record>, ()> {
            self.busy
                .compare_exchange(false, true, Acquire, Relaxed)
                .map_err(|_| ())?;
            // SAFETY: the previous owner's release precedes this acquisition.
            // Only a fixed-size move occurs here, with no formatting or waits.
            let old = unsafe { self.data.replace(value) };
            self.busy.store(false, Release);
            Ok(old)
        }
    }

    pub struct Journal<const N: usize> {
        slots: [Slot; N],
        next: AtomicU64,
        lost: AtomicU64,
    }
    impl<const N: usize> Journal<N> {
        const fn new() -> Self {
            assert!(N > 0);
            Self {
                slots: [const {
                    Slot {
                        busy: AtomicBool::new(false),
                        data: UnsafeCell::new(None),
                    }
                }; N],
                next: AtomicU64::new(0),
                lost: AtomicU64::new(0),
            }
        }
        fn push(&self, args: fmt::Arguments<'_>) {
            let mut record = Record {
                sequence: 0,
                truncated: false,
                len: 0,
                bytes: [0; BYTES],
            };
            record.truncated = record.write_fmt(args).is_err();
            let index = self.next.fetch_add(1, Relaxed);
            record.sequence = index;
            if !matches!(
                self.slots[index as usize % N].exchange(Some(record)),
                Ok(None)
            ) {
                self.lost.fetch_add(1, Relaxed);
            }
        }
        pub fn lost(&self) -> u64 {
            self.lost.load(Relaxed)
        }
        /// A single sweep. A busy slot remains available for the next sweep.
        /// Delivery is in slot order. Consumers can sort by sequence if needed.
        pub fn drain(&self, mut receive: impl FnMut(Record)) {
            for slot in &self.slots {
                if let Ok(Some(record)) = slot.exchange(None) {
                    receive(record);
                }
            }
        }
    }

    #[cfg(not(feature = "hosted"))]
    pub static JOURNAL: Journal<64> = Journal::new();
    #[cfg(not(feature = "hosted"))]
    pub fn line_args(args: fmt::Arguments<'_>) {
        JOURNAL.push(args);
    }
    #[cfg(not(feature = "hosted"))]
    pub fn line(text: &str) {
        line_args(format_args!("{text}"));
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn contention_overwrite_and_utf8_truncation_are_visible() {
            let log = Journal::<1>::new();
            log.push(format_args!("first"));
            log.slots[0].busy.store(true, Relaxed);
            log.push(format_args!("busy"));
            log.slots[0].busy.store(false, Release);
            let prefix = "x".repeat(BYTES - 1);
            log.push(format_args!("{prefix}界!"));
            assert_eq!(log.lost(), 2);
            let mut seen = 0;
            log.drain(|r| {
                assert!(r.truncated);
                assert_eq!(r.sequence, 2);
                assert_eq!(r.text(), prefix);
                seen += 1;
                log.push(format_args!("recursive"));
            });
            log.drain(|r| {
                assert_eq!(r.text(), "recursive");
                seen += 1;
            });
            assert_eq!(seen, 2);
            assert_eq!(log.lost(), 2);
        }
        #[test]
        fn concurrent_writers_account_for_every_record() {
            extern crate std;
            let log = Journal::<8>::new();
            std::thread::scope(|scope| {
                for id in 0..4 {
                    let log = &log;
                    scope.spawn(move || {
                        for _ in 0..1000 {
                            log.push(format_args!("{id}:{id}"));
                        }
                    });
                }
            });
            let mut seen = 0;
            log.drain(|r| {
                assert!(matches!(r.text(), "0:0" | "1:1" | "2:2" | "3:3"));
                seen += 1;
            });
            assert_eq!(log.lost() + seen, 4000);
        }
    }
}
