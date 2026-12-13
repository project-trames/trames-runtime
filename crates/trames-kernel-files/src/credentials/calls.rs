// SPDX-License-Identifier: GPL-3.0-or-later
//! Credential ABI shared by the task owner and workers. Memory access and
//! remote task lookup are synchronous borrows for this call only.
use super::{capabilities, Identity, Namespace, Result};
use alloc::vec::Vec;

pub trait UserMemory {
    fn read_u32(&self, address: u64) -> Result<u32>;
    fn write_u32(&mut self, address: u64, value: u32) -> Result<()>;
    fn check(&self, address: u64, length: usize, write: bool) -> Result<()>;
}

pub trait Dumpable {
    fn get(&self) -> bool;
    fn set(&self, value: bool);
}

pub fn credential_entry(number: u32, a: [u64; 6]) -> bool {
    matches!(number, 90 | 91 | 143..=152 | 158 | 159 | 174..=177)
        || number == 167
            && matches!(
                a[0] as u32,
                3 | 4 | 7 | 8 | 23 | 24 | 27 | 28 | 35 | 38 | 39 | 47
            )
}
pub fn credential_mutation(number: u32, a: [u64; 6]) -> bool {
    matches!(number, 91 | 143..=147 | 149 | 151 | 152 | 159)
        || number == 167
            && (matches!(a[0] as u32, 8 | 24 | 28 | 38) || a[0] as u32 == 47 && a[1] != 1)
}
pub struct CredentialResult {
    pub value: u64,
    pub changed: bool,
    pub sensitive: bool,
}
pub fn credential_call<N: Namespace>(
    credentials: &mut Identity<N>,
    dumpable: &impl Dumpable,
    local: u32,
    number: u32,
    a: [u64; 6],
    memory: &mut impl UserMemory,
    remote: impl FnOnce(u32) -> Result<capabilities::Capabilities>,
) -> Result<CredentialResult> {
    let mut a = a;
    if number == 167 {
        a[0] = a[0] as u32 as u64;
    }
    if number == 167 && matches!(a[0] as u32, 3 | 4) {
        if a[0] == 4 {
            if a[1] > 1 {
                return Err(22);
            }
            dumpable.set(a[1] != 0);
        }
        return Ok(CredentialResult {
            value: if a[0] == 3 {
                u64::from(dumpable.get())
            } else {
                0
            },
            changed: false,
            sensitive: false,
        });
    }
    let mut next = credential_mutation(number, a).then(|| credentials.clone());
    let value = invoke(
        next.as_mut().unwrap_or(credentials),
        local,
        number,
        a,
        memory,
        remote,
    )?;
    let changed = next.as_ref().is_some_and(|next| next != credentials);
    let sensitive = next.as_ref().is_some_and(|next| {
        next.fs_identity() != credentials.fs_identity()
            || next.caps.permitted & !credentials.caps.permitted != 0
    });
    if changed || number == 91 {
        if sensitive {
            dumpable.set(false);
        }
        *credentials = next.unwrap();
    }
    Ok(CredentialResult {
        value,
        changed: changed || number == 91,
        sensitive,
    })
}
fn map_optional<N: Namespace>(c: &Identity<N>, group: bool, id: u32) -> Result<u32> {
    if id == u32::MAX {
        Ok(id)
    } else {
        c.mapped_id(group, id)
    }
}
fn invoke<N: Namespace>(
    c: &mut Identity<N>,
    local: u32,
    number: u32,
    a: [u64; 6],
    memory: &mut impl UserMemory,
    remote: impl FnOnce(u32) -> Result<capabilities::Capabilities>,
) -> Result<u64> {
    match number {
        174..=177 => {
            let group = number >= 176;
            Ok(c.local_id(
                group,
                [c.uid, c.euid, c.gid, c.egid][(number - 174) as usize],
            ) as u64)
        }
        144 | 146 => c
            .set_id(number == 144, c.mapped_id(number == 144, a[0] as u32)?)
            .map(|()| 0),
        143 | 145 => c
            .set_re_ids(
                number == 143,
                map_optional(c, number == 143, a[0] as u32)?,
                map_optional(c, number == 143, a[1] as u32)?,
            )
            .map(|()| 0),
        147 | 149 => c
            .set_res_ids(
                number == 149,
                [
                    map_optional(c, number == 149, a[0] as u32)?,
                    map_optional(c, number == 149, a[1] as u32)?,
                    map_optional(c, number == 149, a[2] as u32)?,
                ],
            )
            .map(|()| 0),
        148 | 150 => {
            let values = if number == 148 {
                [c.uid, c.euid, c.suid]
            } else {
                [c.gid, c.egid, c.sgid]
            };
            for (pointer, value) in a[..3].iter().zip(values) {
                memory.write_u32(*pointer, c.local_id(number == 150, value))?;
            }
            Ok(0)
        }
        151 | 152 => {
            let group = number == 152;
            let value = c.mapped_id(group, a[0] as u32).unwrap_or(u32::MAX);
            let old = c.set_fs_id(group, value);
            Ok(c.local_id(group, old) as u64)
        }
        158 | 159 => {
            let count = a[0] as u32 as usize;
            if number == 158 {
                if (count as i32) < 0 {
                    return Err(22);
                }
                if count == 0 {
                    return Ok(c.groups.len() as u64);
                }
                if count < c.groups.len() {
                    return Err(22);
                }
                for (i, value) in c.groups.iter().enumerate() {
                    memory.write_u32(
                        a[1].checked_add((i * 4) as u64).ok_or(14u32)?,
                        c.local_id(true, *value),
                    )?;
                }
                Ok(c.groups.len() as u64)
            } else {
                if !c.has_local_cap(capabilities::SETGID) || !c.user_namespace.may_setgroups() {
                    return Err(1);
                }
                if count > 65536 {
                    return Err(22);
                }
                let mut groups = Vec::with_capacity(count);
                for i in 0..count {
                    let value = memory.read_u32(a[1].checked_add((i * 4) as u64).ok_or(14u32)?)?;
                    if value == u32::MAX {
                        return Err(22);
                    }
                    groups.push(c.mapped_id(true, value)?);
                }
                groups.sort_unstable();
                c.groups = groups;
                Ok(0)
            }
        }
        167 if a[0] == 35 => {
            // PR_SET_MM validates unused arguments before checking authority
            // in the initial guest user namespace. MM setters are unsupported.
            let option = a[1] as u32;
            if a[4] != 0 || a[3] != 0 && !matches!(option, 12 | 14 | 15) {
                Err(22)
            } else if !c.has_cap(capabilities::SYS_RESOURCE) {
                Err(1)
            } else {
                Err(22)
            }
        }
        167 => c.caps.prctl(a),
        90 | 91 => {
            let set = number == 91;
            let words = match memory.read_u32(a[0])? {
                0x1998_0330 => 1,
                0x2007_1026 | 0x2008_0522 => 2,
                _ => {
                    memory.write_u32(a[0], 0x2008_0522)?;
                    return if !set && a[1] == 0 { Ok(0) } else { Err(22) };
                }
            };
            let target = memory.read_u32(a[0].checked_add(4).ok_or(14u32)?)? as i32;
            if !set && target < 0 {
                return Err(22);
            }
            if set && target != 0 && target as u32 != local {
                return Err(1);
            }
            if !set && a[1] == 0 {
                return Ok(0);
            }
            if set {
                memory.check(a[1], words * 12, false)?;
                let mut masks = [0u64; 3];
                for word in 0..words {
                    for (field, mask) in masks.iter_mut().enumerate() {
                        *mask |= (memory.read_u32(a[1] + (word * 12 + field * 4) as u64)? as u64)
                            << (word * 32);
                    }
                }
                c.caps.set(masks[0], masks[1], masks[2])?;
            } else {
                let caps = if target == 0 || target as u32 == local {
                    c.caps.clone()
                } else {
                    remote(target as u32)?
                };
                memory.check(a[1], words * 12, true)?;
                for word in 0..words {
                    for (field, mask) in [caps.effective, caps.permitted, caps.inheritable]
                        .iter()
                        .enumerate()
                    {
                        memory.write_u32(
                            a[1] + (word * 12 + field * 4) as u64,
                            (mask >> (word * 32)) as u32,
                        )?;
                    }
                }
            }
            Ok(0)
        }
        _ => Err(38),
    }
}
