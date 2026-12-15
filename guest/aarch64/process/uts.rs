// SPDX-License-Identifier: GPL-3.0-or-later
//! One initial UTS namespace shared by all dynamic tasks, including across exec.
use super::{memory, smp, sys_admin, SpinLock};
use trames_kernel::query;

static NAMES: SpinLock<[Option<[u8; 64]>; 2]> = SpinLock::new([None; 2]);

fn snapshot(legacy: bool) -> [u8; 390] {
    let names = *smp::lock(&NAMES);
    query::uts(
        b"aarch64",
        names[0].as_ref().map(|n| n.as_slice()).unwrap_or(b"trames"),
        names[1].as_ref().map(|n| n.as_slice()).unwrap_or(b"(none)"),
        legacy,
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Field {
    Type,
    Host,
    Release,
    Version,
    Domain,
}
impl Field {
    pub(crate) fn mutable(self) -> Option<usize> {
        match self {
            Self::Host => Some(0),
            Self::Domain => Some(1),
            _ => None,
        }
    }
    pub(crate) fn line(self) -> alloc::vec::Vec<u8> {
        let fields = snapshot(false);
        let offset = 65
            * match self {
                Self::Type => 0,
                Self::Host => 1,
                Self::Release => 2,
                Self::Version => 3,
                Self::Domain => 5,
            };
        let bytes = &fields[offset..offset + 65];
        let len = bytes.iter().position(|&b| b == 0).unwrap();
        let mut line = bytes[..len].to_vec();
        line.push(b'\n');
        line
    }
    // The caller consumes the whole input even when a write starts
    // beyond the current string. In that case the OFD cursor stays put.
    pub(crate) fn write(self, pos: u64, input: &[u8]) -> Result<bool, u32> {
        let i = self.mutable().ok_or(13u32)?;
        let mut names = smp::lock(&NAMES);
        let name = names[i].get_or_insert_with(|| {
            let mut n = [0; 64];
            n[..6].copy_from_slice(if i == 0 { b"trames" } else { b"(none)" });
            n
        });
        let len = name.iter().position(|&b| b == 0).unwrap_or(64);
        if pos > len as u64 || input.is_empty() {
            return Ok(false);
        }
        let tail = &mut name[pos as usize..];
        tail.fill(0);
        for (out, &b) in tail.iter_mut().zip(input) {
            if b == 0 || b == b'\n' {
                break;
            }
            *out = b;
        }
        Ok(true)
    }
}

pub fn uts(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    if number == 160 {
        let bytes = snapshot(crate::schedule::with_state(|s| s.personality.uname26()));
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
        let i = usize::from(number == 171);
        smp::lock(&NAMES)[i] = Some(name);
        crate::files::name_changed(i);
    }
    Ok(0)
}
