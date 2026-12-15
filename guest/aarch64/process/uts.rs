// SPDX-License-Identifier: GPL-3.0-or-later
//! One initial UTS namespace shared by all dynamic tasks, including across exec.
use super::{memory, smp, sys_admin, SpinLock};
use trames_kernel::query;

static NAMES: SpinLock<[Option<[u8; 64]>; 2]> = SpinLock::new([None; 2]);

pub fn uts(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    if number == 160 {
        let names = *smp::lock(&NAMES);
        let bytes = query::uts(
            b"aarch64",
            names[0].as_ref().map(|n| n.as_slice()).unwrap_or(b"trames"),
            names[1].as_ref().map(|n| n.as_slice()).unwrap_or(b"(none)"),
            crate::schedule::with_state(|s| s.personality.uname26()),
        );
        memory::store(args[0], &bytes)?;
    } else {
        if !sys_admin() {
            return Err(1);
        }
        let len = query::uts_length(args[1]).ok_or(22u32)?;
        let mut name = [0; 64];
        if len > 0 {
            memory::read(args[0], &mut name[..len])?;
        }
        smp::lock(&NAMES)[usize::from(number == 171)] = Some(name);
    }
    Ok(0)
}
