// SPDX-License-Identifier: GPL-3.0-or-later
#[cfg(feature = "hosted")]
use trames_memory::CpuMemory;
#[cfg(feature = "hosted")]
use trames_vfs::Errno;

pub const SS_DISABLE: u32 = 2;
pub const SS_AUTODISARM: u32 = 0x8000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AltStack {
    pub sp: u64,
    pub size: u64,
    pub flags: u32,
}
impl Default for AltStack {
    fn default() -> Self {
        Self {
            sp: 0,
            size: 0,
            flags: SS_DISABLE,
        }
    }
}
/// Available space before architecture-specific frame size and alignment.
pub struct StackSpace {
    pub top: u64,
    pub floor: u64,
    pub entered: AltStack,
}
impl AltStack {
    pub fn frame(self, sp: u64, action: super::Action, red_zone: u64) -> Option<StackSpace> {
        let switch =
            action.flags & 0x0800_0000 != 0 && self.flags & SS_DISABLE == 0 && !self.on_stack(sp);
        let top = if switch {
            self.sp.checked_add(self.size)?
        } else {
            sp.checked_sub(red_zone)?
        };
        let floor = if switch || self.contains(sp) {
            self.sp
        } else {
            0
        };
        let entered = if self.flags & SS_AUTODISARM != 0 {
            Self::default()
        } else {
            self
        };
        Some(StackSpace {
            top,
            floor,
            entered,
        })
    }
    pub fn contains(self, sp: u64) -> bool {
        self.flags & SS_DISABLE == 0 && sp > self.sp && sp.wrapping_sub(self.sp) <= self.size
    }
    pub fn on_stack(self, sp: u64) -> bool {
        self.flags & SS_AUTODISARM == 0 && self.contains(sp)
    }
    pub fn reported_flags(self, sp: u64) -> u32 {
        self.flags | u32::from(self.on_stack(sp))
    }
    pub fn update<A: trames_execution::GuestAbi>(
        &mut self,
        sp: u64,
        next: Option<Self>,
    ) -> Result<Self, u32> {
        let old = *self;
        if let Some(mut next) = next {
            if old.on_stack(sp) {
                return Err(1);
            }
            if !matches!(next.flags & !SS_AUTODISARM, 0 | 1 | SS_DISABLE) {
                return Err(22);
            }
            // SS_ONSTACK is reported from the actual SP. It is accepted on
            // input without inventing a persistent on-stack status.
            next.flags &= !1;
            if next.flags & SS_DISABLE != 0 {
                next.sp = 0;
                next.size = 0;
            } else if next.size < A::SIGNAL_STACK_MIN {
                return Err(12);
            }
            *self = next;
        }
        Ok(old)
    }
    pub fn encode(self, sp: u64) -> [u8; 24] {
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(&self.sp.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.reported_flags(sp).to_le_bytes());
        bytes[16..24].copy_from_slice(&self.size.to_le_bytes());
        bytes
    }
    pub fn decode(bytes: [u8; 24]) -> Self {
        Self {
            sp: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            flags: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            size: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        }
    }
}
#[cfg(feature = "hosted")]
impl AltStack {
    pub(super) fn import(memory: &impl CpuMemory, address: u64) -> Result<Option<Self>, Errno> {
        if address == 0 {
            return Ok(None);
        }
        Self::read(memory, address).map(Some)
    }
    pub(super) fn read(memory: &impl CpuMemory, address: u64) -> Result<Self, Errno> {
        let bytes = memory.read_array::<24>(address).map_err(|_| Errno(14))?;
        Ok(Self::decode(bytes))
    }
    pub fn restore(memory: &impl CpuMemory, address: u64) -> Result<Self, Errno> {
        // Sigreturn's stack address is mandatory, unlike sigaltstack's input.
        let next = Self::read(memory, address)?;
        let mut stack = Self::default();
        stack.exchange(0, Some(next))?;
        Ok(stack)
    }
    pub(super) fn exchange(&mut self, sp: u64, next: Option<Self>) -> Result<Self, Errno> {
        // The direct call/restore ABI is ARM64. Profile dispatch passes A explicitly.
        self.exchange_for::<trames_execution::Aarch64Abi>(sp, next)
    }
    pub(super) fn exchange_for<A: trames_execution::GuestAbi>(
        &mut self,
        sp: u64,
        next: Option<Self>,
    ) -> Result<Self, Errno> {
        self.update::<A>(sp, next).map_err(Errno)
    }
    pub fn call(
        &mut self,
        sp: u64,
        new: u64,
        old: u64,
        memory: &mut impl CpuMemory,
    ) -> Result<u64, Errno> {
        let next = Self::import(memory, new)?;
        let previous = self.exchange(sp, next)?;
        if old != 0 {
            memory
                .write_array(old, previous.encode(sp))
                .map_err(|_| Errno(14))?;
        }
        Ok(0)
    }
}
