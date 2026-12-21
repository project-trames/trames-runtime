// SPDX-License-Identifier: GPL-3.0-or-later
//! One Linux ABI classification for original task/mm execution. Admission,
//! source custody, image replacement and bounded batching share these variants.
//! Guest registers are preserved; only ABI-defined integer selectors truncate.
use crate::profile::Cpu;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Memory(Memory),
    Clone,
    Clone3,
    Exec { at: bool },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Memory {
    Userfault,
    AioSetup,
    AioDestroy,
    Attach,
    Detach,
    Break,
    Unmap,
    Remap,
    Map,
    Protect,
    Lock { number: u32 },
    NameVma,
    BindPolicy,
    HomeNode,
    Residency,
    Advice { discard: bool },
    Register { operation: u32 },
}
impl Call {
    pub fn decode(number: u32, args: [u64; 6]) -> Option<Self> {
        Some(match number {
            282 => Self::Memory(Memory::Userfault),
            0 => Self::Memory(Memory::AioSetup),
            1 => Self::Memory(Memory::AioDestroy),
            167 if args[0] == trames_linux::PR_SET_VMA => Self::Memory(Memory::NameVma),
            196 => Self::Memory(Memory::Attach),
            197 => Self::Memory(Memory::Detach),
            214 => Self::Memory(Memory::Break),
            215 => Self::Memory(Memory::Unmap),
            216 => Self::Memory(Memory::Remap),
            222 => Self::Memory(Memory::Map),
            226 => Self::Memory(Memory::Protect),
            228..=231 | 284 => Self::Memory(Memory::Lock { number }),
            235 => Self::Memory(Memory::BindPolicy),
            450 => Self::Memory(Memory::HomeNode),
            232 => Self::Memory(Memory::Residency),
            233 => Self::Memory(Memory::Advice {
                discard: args[2] as u32 == 4,
            }),
            427 => Self::Memory(Memory::Register {
                operation: trames_kernel::files::uring::registered::operation(args[1]),
            }),
            220 => Self::Clone,
            435 => Self::Clone3,
            221 => Self::Exec { at: false },
            281 => Self::Exec { at: true },
            _ => return None,
        })
    }
    pub fn from_cpu<C: Cpu>(cpu: &C) -> Option<Self> {
        Self::decode(crate::profile::number(cpu), crate::profile::arguments(cpu))
    }
    pub fn memory(self) -> Option<Memory> {
        match self {
            Self::Memory(memory) => Some(memory),
            _ => None,
        }
    }
    pub fn task(self) -> bool {
        !matches!(self, Self::Memory(_))
    }
    pub fn exec(self) -> bool {
        matches!(self, Self::Exec { .. })
    }
    pub fn number(self) -> u32 {
        match self {
            Self::Memory(memory) => memory.number(),
            Self::Clone => 220,
            Self::Clone3 => 435,
            Self::Exec { at: false } => 221,
            Self::Exec { at: true } => 281,
        }
    }
    /// Only a software executor must relinquish operand rows before importing
    /// these arguments. Hardware tasks retain a reference to the original mm.
    pub fn preflight(self) -> bool {
        match self {
            Self::Memory(register @ Memory::Register { .. }) => register.pins_user_pages(),
            Self::Memory(Memory::AioSetup | Memory::AioDestroy) => true,
            _ => false,
        }
    }
}
impl Memory {
    /// ABI classification selects the Linux operation. Its actual ranges,
    /// provider capabilities and effects decide whether anything must stop.
    pub fn original_mm(self) -> bool {
        matches!(
            self,
            Self::Attach
                | Self::Detach
                | Self::Break
                | Self::Unmap
                | Self::Remap
                | Self::Map
                | Self::Protect
                | Self::Lock { .. }
                | Self::NameVma
                | Self::BindPolicy
                | Self::HomeNode
                | Self::Advice { .. }
                | Self::Userfault
        )
    }
    /// Registration operations that may pin user pages.
    pub fn pins_user_pages(self) -> bool {
        matches!(
            self,
            Self::Register {
                operation: 0 | 15 | 16 | 22
            }
        )
    }
    /// Original-mm edits with no task/image replacement or imported I/O work.
    /// Provider coupling is checked separately by the original domain index.
    pub fn shootdown(self) -> bool {
        matches!(
            self,
            Self::Break
                | Self::Unmap
                | Self::Remap
                | Self::Map
                | Self::Protect
                | Self::Advice { .. }
        )
    }
    pub fn number(self) -> u32 {
        match self {
            Self::Userfault => 282,
            Self::AioSetup => 0,
            Self::AioDestroy => 1,
            Self::Attach => 196,
            Self::Detach => 197,
            Self::Break => 214,
            Self::Unmap => 215,
            Self::Remap => 216,
            Self::Map => 222,
            Self::Protect => 226,
            Self::Lock { number } => number,
            Self::NameVma => 167,
            Self::BindPolicy => 235,
            Self::HomeNode => 450,
            Self::Residency => 232,
            Self::Advice { .. } => 233,
            Self::Register { .. } => 427,
        }
    }
    pub fn index(self) -> usize {
        match self {
            Self::Break => 0,
            Self::AioDestroy | Self::Detach | Self::Unmap => 1,
            Self::Remap => 2,
            Self::Userfault | Self::AioSetup | Self::Attach | Self::Map => 3,
            Self::Protect => 4,
            Self::Lock { .. } => 9,
            Self::Residency => 5,
            Self::Advice { discard: true } => 6,
            Self::NameVma | Self::BindPolicy | Self::HomeNode | Self::Advice { discard: false } => {
                7
            }
            Self::Register { .. } => 8,
        }
    }
    pub fn mapping(self) -> bool {
        matches!(self, Self::Map)
    }
}
