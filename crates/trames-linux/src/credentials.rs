// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared credential ABI. Only a successful prepared mutation replaces a task's
//! value; original objective publication and lifecycle effects belong to callers.
use trames_memory::{Access, CpuMemory};
use trames_vfs::{capabilities, Credentials, Dumpable, Errno};
type Result<T> = core::result::Result<T, Errno>;

pub use common::{credential_entry, credential_mutation, CredentialResult};
use trames_vfs::task_credentials as common;

struct MemoryView<'a, M>(&'a mut M);
impl<M: CpuMemory> common::UserMemory for MemoryView<'_, M> {
    fn read_u32(&self, address: u64) -> core::result::Result<u32, u32> {
        self.0
            .read_array::<4>(address)
            .map(u32::from_le_bytes)
            .map_err(|_| 14)
    }
    fn write_u32(&mut self, address: u64, value: u32) -> core::result::Result<(), u32> {
        self.0
            .write_array(address, value.to_le_bytes())
            .map_err(|_| 14)
    }
    fn check(&self, address: u64, length: usize, write: bool) -> core::result::Result<(), u32> {
        self.0
            .check(
                address,
                length,
                if write { Access::Write } else { Access::Read },
            )
            .map_err(|_| 14)
    }
}

pub fn credential_call(
    credentials: &mut Credentials,
    dumpable: &Dumpable,
    local: u32,
    number: u32,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
    remote: impl FnOnce(u32) -> Result<capabilities::Capabilities>,
) -> Result<CredentialResult> {
    let result = common::credential_call(
        &mut **credentials,
        dumpable,
        local,
        number,
        a,
        &mut MemoryView(memory),
        |target| remote(target).map_err(|e| e.0),
    )
    .map_err(Errno)?;
    if result.changed {
        credentials.renew_open_identity();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};

    fn memory() -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m
    }
    fn call(
        c: &mut Credentials,
        d: &Dumpable,
        m: &mut Memory,
        n: u32,
        a: [u64; 6],
    ) -> Result<CredentialResult> {
        credential_call(c, d, 7, n, a, m, |_| Err(Errno(3)))
    }
    #[test]
    fn invalid_fsids_are_queries_and_resid_noop_preserves_filesystem_identity() {
        let (mut c, d, mut m) = (Credentials::default(), Dumpable::default(), memory());
        for (n, id) in [(151, 1000), (152, 1001)] {
            assert!(
                call(&mut c, &d, &mut m, n, [id, 0, 0, 0, 0, 0])
                    .unwrap()
                    .changed
            );
            let original = c.clone();
            d.set(true);
            let query = call(&mut c, &d, &mut m, n, [u32::MAX as u64, 0, 0, 0, 0, 0]).unwrap();
            assert_eq!(query.value, id);
            assert!(!query.changed && d.get());
            assert_eq!(c, original);
        }
        let none = u32::MAX as u64;
        for n in [147, 149] {
            assert!(
                !call(&mut c, &d, &mut m, n, [none, none, none, 0, 0, 0])
                    .unwrap()
                    .changed
            );
        }
        assert_eq!((c.fsuid, c.fsgid), (1000, 1001));
        for n in [145, 143] {
            assert!(
                call(&mut c, &d, &mut m, n, [none, none, 0, 0, 0, 0])
                    .unwrap()
                    .changed
            );
        }
        assert_eq!((c.fsuid, c.fsgid), (0, 0));
    }
    #[test]
    fn denied_or_faulting_mutations_do_not_publish_partial_credentials() {
        let (mut c, d, mut m) = (Credentials::default(), Dumpable::default(), memory());
        m.write_array(0x1ffc, 17u32.to_le_bytes()).unwrap();
        assert_eq!(
            call(&mut c, &d, &mut m, 159, [2, 0x1ffc, 0, 0, 0, 0]).err(),
            Some(Errno(14))
        );
        assert_eq!(c, Credentials::default());
        c = Credentials::user(1000, 1000);
        c.euid = 1001;
        c.suid = 1002;
        let original = c.clone();
        for (n, a) in [
            (146, [1001, 0, 0, 0, 0, 0]),
            (145, [1002, u32::MAX as u64, 0, 0, 0, 0]),
        ] {
            assert_eq!(call(&mut c, &d, &mut m, n, a).err(), Some(Errno(1)));
            assert_eq!(c, original);
            assert!(d.get());
        }
    }
    #[test]
    fn capget_resolves_original_target_before_copyout_and_supports_version_queries() {
        let (mut c, d, mut m) = (Credentials::default(), Dumpable::default(), memory());
        m.write_array(0x1000, 0x20080522u32.to_le_bytes()).unwrap();
        m.write_array(0x1004, 42u32.to_le_bytes()).unwrap();
        assert_eq!(
            call(&mut c, &d, &mut m, 90, [0x1000, 0x8000, 0, 0, 0, 0]).err(),
            Some(Errno(3))
        );
        assert_eq!(
            call(&mut c, &d, &mut m, 90, [0x1000, 0, 0, 0, 0, 0])
                .unwrap()
                .value,
            0
        );
        let caps = capabilities::Capabilities::for_uid(1000);
        credential_call(
            &mut c,
            &d,
            7,
            90,
            [0x1000, 0x1100, 0, 0, 0, 0],
            &mut m,
            |pid| {
                assert_eq!(pid, 42);
                Ok(caps)
            },
        )
        .unwrap();
        assert_eq!(m.read_array::<24>(0x1100).unwrap(), [0; 24]);
    }
    #[test]
    fn groups_sort_atomically_and_sensitive_commits_clear_shared_dumpability_only() {
        let (mut c, d, mut m) = (Credentials::default(), Dumpable::default(), memory());
        let shared = d.clone();
        let fork = d.fork();
        for (i, gid) in [11u32, 7, 11].into_iter().enumerate() {
            m.write_array(0x1000 + i as u64 * 4, gid.to_le_bytes())
                .unwrap();
        }
        let result = call(&mut c, &d, &mut m, 159, [3, 0x1000, 0, 0, 0, 0]).unwrap();
        assert!(result.changed && !result.sensitive && d.get());
        assert_eq!(c.groups, [7, 11, 11]);
        let result = call(&mut c, &d, &mut m, 146, [1000, 0, 0, 0, 0, 0]).unwrap();
        assert!(result.changed && result.sensitive);
        assert!(!shared.get());
        assert!(fork.get());
        assert_eq!(c.caps.effective, 0);
    }
}
