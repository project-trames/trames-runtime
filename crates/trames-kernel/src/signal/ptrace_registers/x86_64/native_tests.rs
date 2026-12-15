// SPDX-License-Identifier: GPL-3.0-or-later
//! Native oracle traces only this test's stopped child; no guest VM or host service.
use trames_shared::io;

struct Child(libc::pid_t);
impl Drop for Child {
    fn drop(&mut self) {
        if self.0 <= 0 {
            return;
        }
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            let mut status = 0;
            while libc::waitpid(self.0, &mut status, 0) == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {}
        }
    }
}
fn child(bad_return: u8) -> Child {
    #[repr(align(64))]
    struct Frame([u8; 1024]);
    let mut frame = Frame([0; 1024]);
    // Independent Linux LP64 rt_sigframe wire image; invalid MXCSR makes
    // restore_sigcontext fail only after its scalar restores have completed.
    set_word(&mut frame.0, 1, 6); // uc_flags
    set_word(&mut frame.0, 6 + 7, 99); // R15
    set_word(&mut frame.0, 6 + 13, 42); // RAX
    set_word(&mut frame.0, 6 + 15, 0x8000); // RSP
    set_word(&mut frame.0, 6 + 16, 0x400003); // RIP
    set_word(&mut frame.0, 6 + 17, 0x202); // RFLAGS
    frame.0[192..194].copy_from_slice(&0x33u16.to_le_bytes());
    frame.0[198..200].copy_from_slice(&0x2bu16.to_le_bytes());
    let fp = frame.0.as_ptr() as u64 + 512;
    set_word(&mut frame.0, 29, fp);
    frame.0[536..540].copy_from_slice(&u32::MAX.to_le_bytes());
    let fake_sp = if bad_return == 1 {
        0
    } else {
        frame.0.as_ptr() as u64 + 8
    };

    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", io::Error::last_os_error());
    if pid == 0 {
        // After fork use only libc syscalls and _exit, never Rust allocation,
        // unwinding or locks inherited from the test runner's other thread.
        unsafe {
            if libc::ptrace(libc::PTRACE_TRACEME, 0, 0usize, 0usize) == -1 {
                libc::_exit(99);
            }
            libc::kill(libc::getpid(), libc::SIGSTOP);
            if bad_return != 0 {
                core::arch::asm!("mov rsp, {stack}", "mov eax, 15", "syscall", "ud2", stack = in(reg) fake_sp, options(noreturn));
            }
            libc::_exit(0);
        }
    }
    let mut child = Child(pid);
    wait_stop(&mut child);
    child
}
fn wait_stop(child: &mut Child) -> i32 {
    let pid = child.0;
    let mut status = 0;
    let result = loop {
        let result = unsafe { libc::waitpid(pid, &mut status, 0) };
        if result != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break result;
        }
    };
    // A terminal wait already reaped the child: never signal a recycled PID.
    if result == pid && (libc::WIFEXITED(status) || libc::WIFSIGNALED(status)) {
        child.0 = 0;
    }
    assert_eq!(result, pid);
    assert!(
        libc::WIFSTOPPED(status),
        "oracle child must be stopped, status={status}"
    );
    libc::WSTOPSIG(status)
}
fn regset(
    child: &Child,
    write: bool,
    kind: usize,
    bytes: &mut [u8],
    requested: usize,
) -> Result<usize, i32> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: requested,
    };
    let result = unsafe {
        libc::ptrace(
            if write {
                libc::PTRACE_SETREGSET
            } else {
                libc::PTRACE_GETREGSET
            },
            child.0,
            kind,
            &raw mut iov,
        )
    };
    if result == -1 {
        Err(io::Error::last_os_error().raw_os_error().unwrap())
    } else {
        Ok(iov.iov_len)
    }
}
fn set_word(bytes: &mut [u8], index: usize, value: u64) {
    bytes[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
}
fn word(bytes: &[u8], index: usize) -> u64 {
    u64::from_le_bytes(bytes[index * 8..index * 8 + 8].try_into().unwrap())
}

#[test]
#[ignore = "requires native Linux/amd64 ptrace of an owned child"]
fn native_linux_regset_wire_and_partial_effects_match_task_contract() {
    assert_eq!(core::mem::size_of::<libc::user_regs_struct>(), 216);
    assert_eq!(
        core::mem::offset_of!(libc::user_regs_struct, orig_rax),
        15 * 8
    );
    assert_eq!(core::mem::offset_of!(libc::user_regs_struct, rip), 16 * 8);
    assert_eq!(
        core::mem::offset_of!(libc::user_regs_struct, fs_base),
        21 * 8
    );
    assert_eq!(core::mem::size_of::<libc::user_fpregs_struct>(), 512);
    let child = child(0);
    let mut gp = [0u8; 216];
    assert_eq!(regset(&child, false, 1, &mut gp, 4096), Ok(216));
    assert_eq!(regset(&child, false, 1, &mut gp, 7), Err(libc::EINVAL));
    set_word(&mut gp, 0, 99);
    assert_eq!(regset(&child, true, 1, &mut gp, 8), Ok(8));
    regset(&child, false, 1, &mut gp, 216).unwrap();
    assert_eq!(word(&gp, 0), 99);
    set_word(&mut gp, 10, 42);
    set_word(&mut gp, 15, 0x1234_0000_0039);
    regset(&child, true, 1, &mut gp, 216).unwrap();
    regset(&child, false, 1, &mut gp, 216).unwrap();
    assert_eq!((word(&gp, 10), word(&gp, 15)), (42, 0x1234_0000_0039));
    let fs = word(&gp, 21);
    set_word(&mut gp, 0, 100);
    set_word(&mut gp, 21, u64::MAX);
    assert_eq!(regset(&child, true, 1, &mut gp, 216), Err(libc::EIO));
    regset(&child, false, 1, &mut gp, 216).unwrap();
    assert_eq!(
        (word(&gp, 0), word(&gp, 21)),
        (100, fs),
        "completed native prefix survives later EIO"
    );
    let mut fp = [0u8; 512];
    regset(&child, false, 2, &mut fp, 512).unwrap();
    assert_eq!(regset(&child, true, 2, &mut fp, 8), Err(libc::EINVAL));
    let original = fp;
    fp[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(regset(&child, true, 2, &mut fp, 512), Err(libc::EINVAL));
    regset(&child, false, 2, &mut fp, 512).unwrap();
    assert_eq!(&fp[160..416], &original[160..416]);
    fp[400..416].fill(0x5a);
    regset(&child, true, 2, &mut fp, 512).unwrap();
    regset(&child, false, 2, &mut fp, 512).unwrap();
    assert_eq!(&fp[400..416], &[0x5a; 16]);
    std::println!("native Linux ptrace oracle: LP64 layout, prefix length, raw orig_rax, later EIO prefix, complete FP image, invalid MXCSR, XMM15 passed");
}

#[test]
#[ignore = "requires native Linux/amd64 ptrace of an owned child"]
fn native_linux_bad_sigreturn_uses_zero_result_and_si_kernel() {
    for mode in [1, 2] {
        let mut child = child(mode);
        assert_ne!(
            unsafe { libc::ptrace(libc::PTRACE_CONT, child.0, 0usize, 0usize) },
            -1
        );
        assert_eq!(wait_stop(&mut child), libc::SIGSEGV);
        let mut gp = [0u8; 216];
        regset(&child, false, 1, &mut gp, 216).unwrap();
        assert_eq!(
            word(&gp, 10),
            0,
            "bad rt_sigreturn's syscall result is zero"
        );
        assert_eq!(word(&gp, 15), if mode == 1 { 15 } else { u64::MAX });
        if mode == 2 {
            assert_eq!(
                (word(&gp, 0), word(&gp, 16), word(&gp, 19)),
                (99, 0x400003, 0x8000)
            );
        }
        let mut info: libc::siginfo_t = unsafe { core::mem::zeroed() };
        assert_ne!(
            unsafe { libc::ptrace(libc::PTRACE_GETSIGINFO, child.0, 0usize, &raw mut info) },
            -1
        );
        assert_eq!(info.si_code, 128);
        assert!(unsafe { info.si_addr() }.is_null());
    }
    std::println!("native Linux bad sigreturn oracle: zero RAX, SI_KERNEL, scalar prefix and orig_rax stage passed");
}
