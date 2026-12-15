// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic boot always supplies a seeded page before EL0 runs. The
//! device nodes share that VM cursor with getrandom and ELF startup.
use super::{memory, process, Node, ResultCode, NULL};
use trames_kernel::entropy::BITS;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Device {
    Random,
    Urandom,
}

pub(super) fn device(node: &Node) -> Option<Device> {
    if node.kind() != NULL {
        return None;
    }
    match node.name {
        b"/dev/random" => Some(Device::Random),
        b"/dev/urandom" => Some(Device::Urandom),
        _ => None,
    }
}

const GET_COUNT: u32 = 0x80045200;
const ADD_COUNT: u32 = 0x40045201;
pub(crate) const ADD_ENTROPY: u32 = 0x40085203;
const ZERO_COUNT: u32 = 0x5204;
const CLEAR_POOL: u32 = 0x5206;
const RESEED: u32 = 0x5207;

pub(super) fn buffer(cmd: u32) -> Option<(usize, bool)> {
    match cmd {
        GET_COUNT => Some((4, true)),
        ADD_COUNT if process::sys_admin() => Some((4, false)),
        ADD_ENTROPY if process::sys_admin() => Some((8, false)),
        _ => None,
    }
}

pub(crate) fn length(header: u64) -> Result<usize, u32> {
    let bits = header as i32;
    let size = (header >> 32) as i32;
    if bits < 0 || size < 0 {
        return Err(22);
    }
    Ok(size as usize)
}

pub(super) fn ioctl(cmd: u32, arg: u64) -> ResultCode {
    match cmd {
        GET_COUNT => memory::store(arg, &BITS.to_le_bytes())?,
        ADD_COUNT | ADD_ENTROPY | ZERO_COUNT | CLEAR_POOL | RESEED if !process::sys_admin() => {
            return Err(1)
        }
        ADD_COUNT => {
            let mut bytes = [0; 4];
            memory::read(arg, &mut bytes)?;
            if i32::from_le_bytes(bytes) < 0 {
                return Err(22);
            }
        }
        ADD_ENTROPY => {
            let mut header = [0; 8];
            memory::read(arg, &mut header)?;
            let mut left = length(u64::from_le_bytes(header))?;
            let mut at = arg.checked_add(8).ok_or(14u32)?;
            let mut bytes = [0; 256];
            while left != 0 {
                let n = left.min(bytes.len());
                memory::read(at, &mut bytes[..n])?;
                memory::entropy::absorb(&bytes[..n]);
                at += n as u64;
                left -= n;
            }
        }
        // Accounting is saturated once the provider has seeded the VM.
        ZERO_COUNT | CLEAR_POOL => {}
        RESEED => memory::entropy::reseed(),
        _ => return Err(22),
    }
    Ok(0)
}
