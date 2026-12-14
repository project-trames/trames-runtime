// SPDX-License-Identifier: GPL-3.0-or-later
//! Power requests belong to one launch. A terminal reason goes to the
//! instance owner after teardown. No host power API or host key binding.
use crate::{memory, schedule};
use core::sync::atomic::{AtomicBool, Ordering};
use trames_kernel::{credentials::capabilities::SYS_BOOT, power::Request};

pub const MAX_COMMAND: usize = 255;
static CTRL_ALT_DEL: AtomicBool = AtomicBool::new(true);

pub fn request(args: [u64; 6]) -> Result<Request, u32> {
    // Dynamic launch has a single initial PID and user namespace.
    let boot = crate::process::has_cap(SYS_BOOT);
    trames_kernel::power::request(boot, false, args)
}

pub fn reboot(args: [u64; 6]) -> Result<u64, u32> {
    let mut command = [0; MAX_COMMAND];
    let (reason, len) = match request(args)? {
        Request::CtrlAltDel(enable) => {
            CTRL_ALT_DEL.store(enable, Ordering::Relaxed);
            return Ok(0);
        }
        Request::Halt => (0, 0),
        Request::PowerOff => (1, 0),
        Request::Restart => (2, 0),
        Request::RestartWithCommand => (3, memory::read_string(args[3], &mut command)?),
    };
    let pid = schedule::current().tgid;
    // SAFETY: single-vCPU launch owns the supervisor report area after
    // PROCESS. The owner reads only on power exit. No EL0 pointer escapes.
    unsafe {
        let report = 0xab00 as *mut u32;
        report.write(pid);
        report
            .add(1)
            .write(CTRL_ALT_DEL.load(Ordering::Relaxed) as u32);
        report.add(2).write(len as u32);
        report
            .add(3)
            .cast::<u8>()
            .copy_from_nonoverlapping(command.as_ptr(), len);
    }
    crate::finish_instance(0x4d350100 + reason)
}
