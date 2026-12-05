// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::SessionSyscallAbi;
use trames_execution::{SyscallEntry, X86_64Abi};
use trames_memory::{Memory, Permissions, X86_64UserMemory, PAGE_SIZE};

struct Target;
impl IoWake for Target {
    fn wake_io(&self, _: &Arc<IoSignal>) {}
}
fn call(number: u64, args: [u64; 6]) -> crate::SessionCall {
    X86_64Abi::session_call(SyscallEntry::new(number, args, 0x4000, 0x4002))
}
fn blocked(attempt: IoAttempt) -> PendingIo {
    let IoAttempt::Blocked(wait) = attempt else {
        panic!("expected the original retained message to park");
    };
    wait
}
fn header(memory: &mut Memory, address: u64, vector: u64, buffer: u64) {
    memory.write_array(address, [0u8; 56]).unwrap();
    memory
        .write_array(address + 16, vector.to_le_bytes())
        .unwrap();
    memory
        .write_array(address + 24, 1u64.to_le_bytes())
        .unwrap();
    memory.write_array(vector, buffer.to_le_bytes()).unwrap();
    memory.write_array(vector + 8, 3u64.to_le_bytes()).unwrap();
}

#[test]
fn amd64_mmsg_length_page_wait_never_replays_a_sent_packet_after_fd_reuse() {
    let mut vfs = trames_vfs::Vfs::default();
    let [tx, rx] = vfs.socketpair(1, 2, 0).unwrap();
    let direct =
        DirectSyscalls::new(vfs.direct_descriptors()).with_resources(vfs.descriptor_factory());
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let page = file::copyout_tests::install(&mut memory, 0x2000);
    // The message header is resident; msg_len alone straddles the absent page.
    let address = 0x2000 - 56 - 2;
    header(&mut memory, address, 0x1100, 0x1200);
    memory.write(0x1200, b"one").unwrap();
    let entry = call(307, [tx as u64, address, 1, 0x4000, 0, u64::MAX]);
    let wait = blocked(
        direct
            .start(
                entry.number,
                entry.args,
                &mut X86_64UserMemory::new(&mut memory),
                1,
                &Arc::downgrade(&target),
                None,
            )
            .unwrap(),
    );
    assert_eq!(vfs.read(rx, 3).unwrap(), b"one");
    memory.write(0x1ffe, b"ZZ").unwrap();
    memory.write(0x1200, b"two").unwrap();
    vfs.close(tx).unwrap();
    assert_eq!(vfs.eventfd(7, 0).unwrap(), tx);
    page.finish();
    assert!(matches!(
        direct.resume(wait, &mut X86_64UserMemory::new(&mut memory)),
        IoAttempt::Complete(Ok(1))
    ));
    assert_eq!(memory.read_array::<2>(0x1ffe).unwrap(), *b"ZZ");
    assert_eq!(memory.read_array::<2>(0x2000).unwrap(), [0; 2]);
    assert_eq!(vfs.read(rx, 3), Err(Errno(11)));
    assert_eq!(vfs.read(tx, 8).unwrap(), 7u64.to_le_bytes());
}

#[test]
fn amd64_mmsg_receive_wait_keeps_original_ofd_and_validated_output() {
    let mut vfs = trames_vfs::Vfs::default();
    let [tx, rx] = vfs.socketpair(1, 2, 0).unwrap();
    let direct =
        DirectSyscalls::new(vfs.direct_descriptors()).with_resources(vfs.descriptor_factory());
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (address, vector, buffer) in [(0x1000, 0x1100, 0x1200), (0x1040, 0x1110, 0x1210)] {
        header(&mut memory, address, vector, buffer);
        memory.write_array(address + 60, *b"KEEP").unwrap();
    }
    vfs.write(tx, b"one").unwrap();
    let entry = call(299, [rx as u64, 0x1000, 2, 0, 0, u64::MAX]);
    let wait = blocked(
        direct
            .start(
                entry.number,
                entry.args,
                &mut X86_64UserMemory::new(&mut memory),
                1,
                &Arc::downgrade(&target),
                None,
            )
            .unwrap(),
    );
    assert_eq!(memory.read_array::<3>(0x1200).unwrap(), *b"one");
    vfs.close(rx).unwrap();
    assert_eq!(vfs.eventfd(9, 0).unwrap(), rx);
    // The accepted second output must not be reimported from a now-tagged iovec.
    memory
        .write_array(0x1110, 0xab00_0000_0000_1210u64.to_le_bytes())
        .unwrap();
    vfs.write(tx, b"two").unwrap();
    assert!(wait.signal.ready());
    assert!(matches!(
        direct.resume(wait, &mut X86_64UserMemory::new(&mut memory)),
        IoAttempt::Complete(Ok(2))
    ));
    assert_eq!(memory.read_array::<3>(0x1210).unwrap(), *b"two");
    for address in [0x1000, 0x1040] {
        assert_eq!(
            memory.read_array::<4>(address + 56).unwrap(),
            3u32.to_le_bytes()
        );
        assert_eq!(memory.read_array::<4>(address + 60).unwrap(), *b"KEEP");
    }
    assert_eq!(vfs.read(rx, 8).unwrap(), 9u64.to_le_bytes());
}
