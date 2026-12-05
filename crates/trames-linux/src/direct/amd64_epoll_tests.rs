// SPDX-License-Identifier: GPL-3.0-or-later
//! Native wire cases use the original retained I/O and controlled page waits.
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
        panic!("the original epoll operation must release its execution slot");
    };
    wait
}

#[test]
fn amd64_epoll_imports_exactly_twelve_bytes_and_del_ignores_its_pointer() {
    let mut vfs = trames_vfs::Vfs::default();
    let epoll = vfs.epoll_create(0).unwrap();
    let fd = vfs.eventfd(1, 0).unwrap();
    let direct = DirectSyscalls::new(vfs.direct_descriptors()).with_membership(vfs.shared_files());
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    let value = 0xfedc_ba98_7654_3210u64;
    memory.write_array(0x10ff4, 1u32.to_le_bytes()).unwrap();
    memory.write_array(0x10ff8, value.to_le_bytes()).unwrap();
    let mut memory = X86_64UserMemory::new(&mut memory);
    let ctl = call(233, [epoll as u64, 1, fd as u64, 0x10ff4, 0, 0]);
    assert_eq!(
        direct.invoke_file(ctl.number, ctl.args, &mut memory),
        Some(Ok(0))
    );
    assert_eq!(
        vfs.epoll_wait(epoll, 1, |_, _| Ok(None)).unwrap(),
        vec![(1, value)]
    );
    let tagged = call(
        233,
        [epoll as u64, 3, fd as u64, 0xab00_0000_0001_0ff4, 0, 0],
    );
    assert_eq!(
        direct.invoke_file(tagged.number, tagged.args, &mut memory),
        Some(Err(Errno(14)))
    );
    let del = call(233, [epoll as u64, 2, fd as u64, u64::MAX, 0, 0]);
    assert_eq!(
        direct.invoke_file(del.number, del.args, &mut memory),
        Some(Ok(0))
    );
    assert!(vfs
        .epoll_wait(epoll, 1, |_, _| Ok(None))
        .unwrap()
        .is_empty());
}

#[test]
fn amd64_epoll_multiple_events_use_packed_stride_and_preserve_canaries() {
    let mut vfs = trames_vfs::Vfs::default();
    let epoll = vfs.epoll_create(0).unwrap();
    let values = [0xfedc_ba98_7654_3210u64, 0x0123_4567_89ab_cdef];
    for value in values {
        let fd = vfs.eventfd(1, 0).unwrap();
        vfs.epoll_ctl(epoll, 1, fd, 1, value).unwrap();
    }
    let direct = DirectSyscalls::new(vfs.direct_descriptors()).with_membership(vfs.shared_files());
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(0x10000, [0xa5; 32]).unwrap();
    let mut view = X86_64UserMemory::new(&mut memory);
    // The non-arguments r8/r9 must never be interpreted as a signal mask.
    let wait = call(232, [epoll as u64, 0x10001, 2, 0, u64::MAX, 1]);
    let target: Arc<dyn IoWake> = Arc::new(Target);
    assert!(matches!(
        direct.start(
            wait.number,
            wait.args,
            &mut view,
            1,
            &Arc::downgrade(&target),
            None
        ),
        Some(IoAttempt::Complete(Ok(2)))
    ));
    let bytes = memory.read_array::<32>(0x10000).unwrap();
    assert_eq!(bytes[0], 0xa5);
    assert_eq!(&bytes[25..], &[0xa5; 7]);
    let mut actual = Vec::new();
    for i in [1, 13] {
        assert_eq!(&bytes[i..i + 4], &1u32.to_le_bytes());
        actual.push(u64::from_le_bytes(bytes[i + 4..i + 12].try_into().unwrap()));
    }
    actual.sort();
    let mut expected = values.to_vec();
    expected.sort();
    assert_eq!(actual, expected);
    for address in [0xab00_0000_0001_0001, (1u64 << 47) - 8] {
        let wait = call(232, [epoll as u64, address, 1, 0, 0, 0]);
        assert!(matches!(
            direct.start(
                wait.number,
                wait.args,
                &mut X86_64UserMemory::new(&mut memory),
                1,
                &Arc::downgrade(&target),
                None
            ),
            Some(IoAttempt::Complete(Err(Errno(14))))
        ));
    }
    let max = (i32::MAX / 12) as u64;
    assert!(epoll_buffer(&memory, [0, 0x10000, max, 0, 0, 0]).is_ok());
    assert_eq!(epoll_count([0, 0, max + 1, 0, 0, 0]), Err(Errno(22)));
}

#[test]
fn amd64_epoll_output_fault_retains_original_event_and_ofd_after_reuse() {
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut vfs = trames_vfs::Vfs::default();
    let epoll = vfs.epoll_create(0).unwrap();
    let duplicate = vfs.dup(epoll, 0, false).unwrap();
    let fd = vfs.eventfd(1, 0).unwrap();
    vfs.epoll_ctl(epoll, 1, fd, 1 | 0x4000_0000, 0xfedc_ba98_7654_3210)
        .unwrap();
    let direct = DirectSyscalls::new(vfs.direct_descriptors()).with_membership(vfs.shared_files());
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    let page = file::copyout_tests::install(&mut memory, 0x11000);
    let wait = call(232, [epoll as u64, 0x10ff8, 1, 0, 0, 0]);
    let wait = blocked(
        direct
            .start(
                wait.number,
                wait.args,
                &mut X86_64UserMemory::new(&mut memory),
                1,
                &Arc::downgrade(&target),
                None,
            )
            .unwrap(),
    );
    memory.write_array(0x10ff8, *b"KEEP").unwrap();
    vfs.shared_files().close_range(epoll, epoll, 0, 1).unwrap();
    assert_eq!(vfs.epoll_create(0).unwrap(), epoll);
    page.finish();
    assert!(matches!(
        direct.resume(wait, &mut X86_64UserMemory::new(&mut memory)),
        IoAttempt::Complete(Ok(1))
    ));
    assert_eq!(memory.read_array::<4>(0x10ff8).unwrap(), *b"KEEP");
    assert_eq!(
        memory.read_array::<8>(0x10ffc).unwrap(),
        0xfedc_ba98_7654_3210u64.to_le_bytes()
    );
    assert!(vfs
        .epoll_wait(duplicate, 1, |_, _| Ok(None))
        .unwrap()
        .is_empty());
    assert!(vfs
        .epoll_wait(epoll, 1, |_, _| Ok(None))
        .unwrap()
        .is_empty());
}

#[test]
fn amd64_epoll_partial_copy_commits_only_complete_packed_records() {
    let target: Arc<dyn IoWake> = Arc::new(Target);
    for prior in [0, 1u64] {
        let mut vfs = trames_vfs::Vfs::default();
        let epoll = vfs.epoll_create(0).unwrap();
        for i in 0..=prior {
            let fd = vfs.eventfd(1, 0).unwrap();
            vfs.epoll_ctl(epoll, 1, fd, 1 | 0x4000_0000, 101 + i)
                .unwrap();
        }
        let direct =
            DirectSyscalls::new(vfs.direct_descriptors()).with_membership(vfs.shared_files());
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        let wait = call(
            232,
            [epoll as u64, 0x10ff8 - prior * 12, prior + 1, 0, 0, 0],
        );
        let result = direct
            .start(
                wait.number,
                wait.args,
                &mut X86_64UserMemory::new(&mut memory),
                1,
                &Arc::downgrade(&target),
                None,
            )
            .unwrap();
        if prior == 0 {
            assert!(matches!(result, IoAttempt::Complete(Err(Errno(14)))));
        } else {
            assert!(matches!(result, IoAttempt::Complete(Ok(1))));
        }
        assert_eq!(
            vfs.epoll_wait(epoll, 4, |_, _| Ok(None)).unwrap(),
            vec![(1, 101 + prior)]
        );
    }
}

#[test]
fn amd64_epoll_control_page_wait_keeps_copied_mask_and_resolves_current_fd() {
    let target: Arc<dyn IoWake> = Arc::new(Target);
    let mut vfs = trames_vfs::Vfs::default();
    let fd = vfs.eventfd(1, 0).unwrap();
    let epoll = vfs.epoll_create(0).unwrap();
    let duplicate = vfs.dup(epoll, 0, false).unwrap();
    let direct = DirectSyscalls::new(vfs.direct_descriptors()).with_membership(vfs.shared_files());
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(0x10ffc, 1u32.to_le_bytes()).unwrap();
    let page = file::copyout_tests::install(&mut memory, 0x11000);
    let ctl = call(233, [epoll as u64, 1, fd as u64, 0x10ffc, 0, 0]);
    assert_eq!(
        direct.invoke_epoll_control(ctl.number, ctl.args, &X86_64UserMemory::new(&mut memory)),
        None
    );
    let wait = blocked(
        direct
            .start_file_call(
                ctl.number,
                ctl.args,
                &mut X86_64UserMemory::new(&mut memory),
                1,
                &Arc::downgrade(&target),
            )
            .unwrap(),
    );
    memory.write_array(0x10ffc, 4u32.to_le_bytes()).unwrap();
    vfs.shared_files().close_range(epoll, epoll, 0, 1).unwrap();
    assert_eq!(vfs.epoll_create(0).unwrap(), epoll);
    page.finish();
    memory
        .write_array(0x11000, 0xfedc_ba98_7654_3210u64.to_le_bytes())
        .unwrap();
    assert!(matches!(
        direct.resume(wait, &mut X86_64UserMemory::new(&mut memory)),
        IoAttempt::Complete(Ok(0))
    ));
    assert_eq!(
        vfs.epoll_wait(epoll, 1, |_, _| Ok(None)).unwrap(),
        vec![(1, 0xfedc_ba98_7654_3210)]
    );
    assert!(vfs
        .epoll_wait(duplicate, 1, |_, _| Ok(None))
        .unwrap()
        .is_empty());
}
