// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile the actual private Session adapter, independently for each profile.
#![allow(dead_code)]
extern crate alloc;
pub use trames_session::{RuntimeError, RuntimeOptions};
#[path = "../../crates/trames-session/src/profile.rs"]
mod profile;

#[no_mangle]
pub fn session_user_read(
    memory: &mut trames_memory::Memory,
    address: u64,
    out: &mut [u8],
) -> Result<(), trames_memory::MemoryError> {
    profile::user(memory, |memory| {
        trames_memory::CpuMemory::read(memory, address, out)
    })
}
#[no_mangle]
pub fn baseline_session_user_read(
    memory: &mut trames_memory::Memory,
    address: u64,
    out: &mut [u8],
) -> Result<(), trames_memory::MemoryError> {
    trames_memory::CpuMemory::read(memory, address, out)
}
#[no_mangle]
pub fn session_context_bytes() -> usize {
    std::mem::size_of::<profile::PendingSlot<trames_kernel::clock::sleep::Sleep>>()
}
#[no_mangle]
pub fn session_native_wire(number: u32) -> bool {
    profile::native_wire(number)
}

#[no_mangle]
pub fn session_record_lock_prepare(
    linux: &trames_linux::Linux,
    memory: &mut trames_memory::Memory,
    args: [u64; 6],
) -> Result<trames_vfs::RecordLockRequest, trames_vfs::Errno> {
    profile::prepare_record_lock(linux, memory, args)
}
#[no_mangle]
pub fn baseline_record_lock_prepare(
    linux: &trames_linux::Linux,
    memory: &mut trames_memory::Memory,
    args: [u64; 6],
) -> Result<trames_vfs::RecordLockRequest, trames_vfs::Errno> {
    linux.prepare_record_lock(memory, args)
}

#[cfg(test)]
#[test]
fn original_record_lock_admission_keeps_user_ranges_before_locking() {
    use trames_memory::{Permissions, PAGE_SIZE};
    for command in [7, 38] {
        for address in [0xab00_0000_0000_1000u64, 1 << 47] {
            let mut linux = trames_linux::Linux::new(0);
            let fd = linux.vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
            let mut memory = trames_memory::Memory::default();
            memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            memory.map(1 << 47, PAGE_SIZE, Permissions::RW).unwrap();
            let result = profile::prepare_record_lock(
                &linux,
                &mut memory,
                [fd as u64, command, address, 0, 0, 0],
            );
            #[cfg(feature = "guest-amd64")]
            assert!(matches!(result, Err(trames_vfs::Errno(14))));
            #[cfg(not(feature = "guest-amd64"))]
            assert_eq!(
                result.and_then(|request| request.try_lock()),
                if address >= trames_memory::ADDRESS_LIMIT {
                    Err(trames_vfs::Errno(14))
                } else {
                    Ok(())
                },
                "command={command}, address={address:#x}"
            );
        }
    }
}

#[cfg(test)]
#[test]
fn original_pin_entry_keeps_user_ranges_before_any_registration_effect() {
    use std::sync::Arc;
    use trames_memory::{Permissions, PAGE_SIZE};
    struct Target;
    impl trames_shared::IoWake for Target {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {}
    }
    let target: Arc<dyn trames_shared::IoWake> = Arc::new(Target);
    for address in [0xab00_0000_0000_2000u64, 1 << 47] {
        let mut linux = trames_linux::Linux::new(0);
        let mut memory = trames_memory::Memory::default();
        memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(1 << 47, PAGE_SIZE, Permissions::RW).unwrap();
        let (fd, ring) = linux.vfs.uring_create(2, 4).unwrap();
        memory.write_array(0x1100, address.to_le_bytes()).unwrap();
        memory.write_array(0x1108, 8u64.to_le_bytes()).unwrap();
        let source = trames_linux::DirectSyscalls::new(linux.vfs.direct_descriptors())
            .with_paths(linux.vfs.path_queries())
            .with_resources(linux.vfs.descriptor_factory())
            .with_urings(
                trames_linux::UringEpoch::default()
                    .capture(&linux.vfs, memory.instruction_identity().0, 7)
                    .with_actor(linux.uring_actor_root()),
            );
        let result = profile::start_memory(
            &source,
            &mut memory,
            427,
            [fd as u64, 0, 0x1100, 1, 0, 0],
            7,
            &Arc::downgrade(&target),
        )
        .unwrap();
        #[cfg(feature = "guest-amd64")]
        {
            assert!(matches!(
                result,
                trames_linux::IoAttempt::Complete(Err(trames_vfs::Errno(14)))
            ));
            assert!(ring.state.lock().unwrap().buffers.is_none());
        }
        #[cfg(not(feature = "guest-amd64"))]
        {
            assert!(matches!(result, trames_linux::IoAttempt::Complete(Ok(0))));
            assert!(ring.state.lock().unwrap().buffers.is_some());
        }
    }
}
