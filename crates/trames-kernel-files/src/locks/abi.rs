// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux LP64 struct flock. Keep the caller's padding and untouched
//! fields on GETLK. Only the caller knows the visible PID namespace.
use super::{RecordLock, OFD_LOCK_OWNER, UNLOCK};

pub struct Input {
    pub kind: u16,
    pub whence: u16,
    pub start: i64,
    pub length: i64,
    pub pid: i32,
}

// Decode only. Linux validates the OFD pid after the range and file mode.
pub fn decode(bytes: &[u8; 32]) -> Input {
    Input {
        kind: u16::from_le_bytes(bytes[..2].try_into().unwrap()),
        whence: u16::from_le_bytes(bytes[2..4].try_into().unwrap()),
        start: i64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        length: i64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        pid: i32::from_le_bytes(bytes[24..28].try_into().unwrap()),
    }
}

pub fn report(
    bytes: &mut [u8; 32],
    conflict: Option<RecordLock>,
    visible: impl FnOnce(u32) -> u32,
) {
    let Some(lock) = conflict else {
        bytes[..2].copy_from_slice(&UNLOCK.to_le_bytes());
        return;
    };
    let len = if lock.end == u64::MAX {
        0
    } else {
        lock.end - lock.start
    };
    let pid = if lock.owner & OFD_LOCK_OWNER != 0 {
        u32::MAX
    } else {
        visible(lock.owner as u32)
    };
    bytes[..2].copy_from_slice(&lock.kind.to_le_bytes());
    bytes[2..4].fill(0);
    bytes[8..16].copy_from_slice(&lock.start.to_le_bytes());
    bytes[16..24].copy_from_slice(&len.to_le_bytes());
    bytes[24..28].copy_from_slice(&pid.to_le_bytes());
}

#[test]
fn query_fields_and_padding() {
    let mut bytes = [0xab; 32];
    assert_eq!(decode(&bytes).pid, i32::from_le_bytes([0xab; 4]));
    report(&mut bytes, None, |_| unreachable!());
    assert_eq!(&bytes[2..], &[0xab; 30]);
    let mut lock = RecordLock::normalize(1, 7, -5, 0, 9).unwrap();
    report(&mut bytes, Some(lock), |id| id + 2);
    let view = decode(&bytes);
    assert_eq!(view.pid, 11);
    assert_eq!(
        (view.kind, view.whence, view.start, view.length),
        (1, 0, 2, 5)
    );
    assert_eq!(&bytes[24..28], &11u32.to_le_bytes());
    lock.owner = OFD_LOCK_OWNER | 33;
    lock.end = u64::MAX;
    report(&mut bytes, Some(lock), |_| unreachable!());
    assert_eq!(&bytes[16..24], &[0; 8]);
    assert_eq!(&bytes[24..28], &[255; 4]);
    assert_eq!(&bytes[4..8], &[0xab; 4]);
    assert_eq!(&bytes[28..], &[0xab; 4]);
}
