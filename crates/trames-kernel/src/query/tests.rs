// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::vec::Vec;

#[test]
fn kernel_version_is_a_terminated_linux_build_stamp() {
    let fields = uts(b"aarch64", b"debian", b"", false);
    let stamp = trames_shared::UTS_VERSION;
    assert!(stamp.len() <= 64);
    assert_eq!(&fields[195..195 + stamp.len()], stamp.as_bytes());
    assert_eq!(fields[195 + stamp.len()], 0);
    assert_eq!(
        &uts(b"aarch64", b"debian", b"", true)[195..260],
        &fields[195..260]
    );
    let parts: Vec<_> = stamp.split_ascii_whitespace().collect();
    assert!(matches!(
        parts.as_slice(),
        [
            "#1",
            "Trames",
            "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun",
            _,
            _,
            _,
            "UTC",
            _
        ]
    ));
}

#[derive(Default)]
struct Buffer {
    attempted: usize,
    wait: usize,
    stores: Vec<(u64, Vec<u8>)>,
}
impl UserMemory for Buffer {
    type Fault = u64;
    fn load(&mut self, _: u64, _: &mut [u8]) -> Result<(), Failure<u64>> {
        panic!()
    }
    fn store(&mut self, at: u64, data: &[u8]) -> Result<(), Failure<u64>> {
        self.attempted += 1;
        if self.attempted == self.wait {
            return Err(Failure::Page(at));
        }
        self.stores.push((at, data.to_vec()));
        Ok(())
    }
}
#[test]
fn times_uses_original_ticks_and_samples_return_clock_exactly_once() {
    let mut memory = Buffer {
        wait: 2,
        ..Buffer::default()
    };
    let mut query = Snapshot::new(
        153,
        [4090, 0, 0, 0, 0, 0],
        |_| panic!(),
        || (Duration::from_millis(199), Duration::from_millis(240)),
        |_| panic!(),
    )
    .unwrap();
    assert_eq!(
        query.advance(&mut memory, || panic!()),
        Err(Failure::Page(4096))
    );
    assert_eq!(
        query.advance(&mut memory, || Duration::from_millis(311)),
        Ok(31)
    );
    assert_eq!(query.advance(&mut memory, || panic!()), Ok(31));
    let mut bytes = [0; 32];
    bytes[0] = 19;
    bytes[16] = 24;
    assert_eq!(
        memory.stores,
        [(4090, bytes[..6].to_vec()), (4096, bytes[6..].to_vec())]
    );
    let mut query = Snapshot::new(153, [0; 6], |_| panic!(), || panic!(), |_| panic!()).unwrap();
    assert_eq!(
        query.advance(&mut memory, || Duration::from_secs(5)),
        Ok(500)
    );
    assert_eq!(memory.stores.len(), 2);
}
#[test]
fn robust_scalar_preserves_length_across_fault_even_with_aliasing() {
    let mut memory = Buffer {
        wait: 2,
        ..Buffer::default()
    };
    let mut q = Snapshot::new(
        100,
        [9, 4094, 4094, 0, 0, 0],
        |pid| {
            assert_eq!(pid, 9);
            Ok(123)
        },
        || panic!(),
        |_| panic!(),
    )
    .unwrap();
    assert_eq!(
        q.advance(&mut memory, || panic!()),
        Err(Failure::Page(4094))
    );
    assert_eq!(q.advance(&mut memory, || panic!()), Ok(0));
    assert_eq!(
        memory.stores,
        [
            (4094, 24u64.to_le_bytes().to_vec()),
            (4094, 123u64.to_le_bytes().to_vec())
        ]
    );
}
#[test]
fn rusage_selects_before_copy_and_encodes_peak_in_kib() {
    assert_eq!(
        Snapshot::new(165, [3; 6], |_| panic!(), || panic!(), |_| panic!()).err(),
        Some(22)
    );
    for (who, expected) in [
        (u64::MAX, Scope::Children),
        (0, Scope::Process),
        (1, Scope::Thread),
    ] {
        let mut q = Snapshot::new(
            165,
            [who, 4095, 0, 0, 0, 0],
            |_| panic!(),
            || panic!(),
            |scope| {
                assert_eq!(scope, expected);
                Usage {
                    cpu: Duration::new(3, 42000),
                    peak_bytes: 4095,
                    ..Usage::default()
                }
            },
        )
        .unwrap();
        let mut memory = Buffer {
            wait: 2,
            ..Buffer::default()
        };
        assert_eq!(
            q.advance(&mut memory, || panic!()),
            Err(Failure::Page(4096))
        );
        assert_eq!(q.advance(&mut memory, || panic!()), Ok(0));
        let mut bytes = [0; 144];
        bytes[0] = 3;
        bytes[8] = 42;
        bytes[32] = 3;
        assert_eq!(
            memory.stores,
            [(4095, bytes[..1].to_vec()), (4096, bytes[1..].to_vec())]
        );
    }
}

#[test]
fn cancelled_output_never_retries_and_late_cancel_keeps_a_completed_result() {
    let mut memory = Buffer {
        wait: 2,
        ..Buffer::default()
    };
    let mut query = Snapshot::robust(8192, 4096, 123);
    assert_eq!(
        query.advance(&mut memory, || panic!()),
        Err(Failure::Page(8192))
    );
    query.cancel();
    assert_eq!(
        query.advance(&mut memory, || panic!()),
        Err(Failure::Error(4))
    );
    assert_eq!(memory.stores.len(), 1);
    let mut complete = Snapshot::robust(8192, 4096, 456);
    assert_eq!(complete.advance(&mut memory, || panic!()), Ok(0));
    complete.cancel();
    assert_eq!(complete.advance(&mut memory, || panic!()), Ok(0));
    assert_eq!(memory.stores.len(), 3);
}

#[test]
fn uts_length_uses_the_low_signed_word() {
    assert_eq!(super::uts_length(0), Some(0));
    assert_eq!(super::uts_length(0x100000040), Some(64));
    assert_eq!(super::uts_length(65), None);
    assert_eq!(super::uts_length(u64::MAX), None);
}
