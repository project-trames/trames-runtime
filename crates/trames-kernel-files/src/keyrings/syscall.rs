// SPDX-License-Identifier: GPL-3.0-or-later
//! Import operands before changing the graph. Replies own both the copy
//! and the accepted key until completion, cancellation or task exit.
use super::*;

pub trait Input {
    fn string(&self, at: u64, limit: usize) -> Result<Vec<u8>>;
    fn bytes(&self, at: u64, size: usize) -> Result<Vec<u8>>;
}

pub struct Reply<N: Domain> {
    pub value: u64,
    pub output: Option<(u64, Vec<u8>)>,
    pub lease: Option<KeyLease<N>>,
    pub zero: Option<(u64, usize)>,
}
impl<N: Domain> Reply<N> {
    pub fn number(value: u64) -> Self {
        Self {
            value,
            output: None,
            lease: None,
            zero: None,
        }
    }
}

impl<N: Domain> SessionKeys<N> {
    pub fn syscall(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        number: u32,
        [a, b, d, e, f, _]: [u64; 6],
        memory: &impl Input,
    ) -> Result<Reply<N>> {
        let payload = |at, len: u64| {
            if len > 32767 {
                return Err(Errno(22));
            }
            if len == 0 {
                Ok(Vec::new())
            } else {
                memory.bytes(at, len as usize)
            }
        };
        let kind = |at| Type::parse(&memory.string(at, 32)?);
        match number {
            217 => {
                if e > 1_048_575 {
                    return Err(Errno(22));
                }
                let ty = kind(a)?;
                let name = if b == 0 {
                    Vec::new()
                } else {
                    memory.string(b, 4096)?
                };
                let data = payload(d, e)?;
                return self
                    .add(registry, c, f as i32, ty, name, data)
                    .map(Reply::number);
            }
            218 => {
                let ty = kind(a)?;
                let name = memory.string(b, 4096)?;
                if d != 0 {
                    memory.string(d, 4096)?;
                }
                // No external construction helper is installed.
                return self
                    .search(registry, c, -3, ty, name, e as i32)
                    .map(Reply::number);
            }
            219 => {}
            _ => return Err(Errno(38)),
        }
        let id = b as i32;
        let op = match a as u32 {
            0 => KeyOperation::Lookup(d as i32 != 0),
            1 => {
                let name = if b == 0 {
                    None
                } else {
                    Some(memory.string(b, 4096)?)
                };
                return self.join(registry, c, name).map(Reply::number);
            }
            2 => {
                return self
                    .update(registry, c, id, payload(d, e)?)
                    .map(Reply::number)
            }
            3 | 21 => {
                return self
                    .revoke(registry, c, id, a as u32 == 21)
                    .map(Reply::number)
            }
            5 => KeyOperation::SetPermissions(d as u32),
            6 => KeyOperation::Describe,
            7 => return self.clear(registry, c, id).map(Reply::number),
            8 | 9 => {
                return self
                    .link(registry, c, id, d as i32, a as u32 == 9)
                    .map(Reply::number)
            }
            10 => {
                return self
                    .search(registry, c, id, kind(d)?, memory.string(e, 4096)?, f as i32)
                    .map(Reply::number)
            }
            11 => KeyOperation::Read,
            31 => {
                // CAPABILITIES, INVALIDATE, MOVE, namespace-local keyring
                // names and NOTIFICATIONS. Do not advertise optional types.
                let caps = [0xa1u8, 0x05];
                let count = (d as usize).min(caps.len());
                let mut reply = Reply::number(caps.len() as u64);
                if count != 0 {
                    let tail = b.checked_add(count as u64).ok_or(Errno(14))?;
                    reply.output = Some((b, caps[..count].to_vec()));
                    if d as usize > count {
                        reply.zero = Some((tail, d as usize - count));
                    }
                }
                return Ok(reply);
            }
            30 => {
                return self
                    .move_key(registry, c, id, d as i32, e as i32, f as u32)
                    .map(Reply::number)
            }
            _ => return Err(Errno(95)),
        };
        let capacity = if d == 0 { 0 } else { e as usize };
        let (value, lease) = self.access_sized(registry, c, id, op, capacity)?;
        let (bytes, capacity) = match value {
            KeyResult::Number(n) => return Ok(Reply::number(n)),
            KeyResult::Description(b) => (b, e as u32 as usize),
            KeyResult::Bytes(b) => (b, e as usize),
            KeyResult::Payload(b) => (b, e as usize),
        };
        let value = bytes.len() as u64;
        // keyctl_read_key returns the required length without copying a prefix.
        let output = (d != 0 && capacity >= bytes.len() && !bytes.is_empty()).then_some((d, bytes));
        Ok(Reply {
            value,
            output,
            lease,
            zero: None,
        })
    }
}
