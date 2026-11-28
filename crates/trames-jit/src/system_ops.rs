// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold system-instruction classification. No host TLS or privileged register
//! access is forwarded from a guest instruction.
use trames_interpreter::NativeSystemRegister as R;

#[derive(Clone, Copy)]
pub(super) enum Register {
    Read(R),
    Write(R),
    Constant(u64),
    Counter { synchronized: bool },
    Random,
    ClearExclusive,
}
pub(super) fn register(word: u32) -> Option<Register> {
    if word & 0xfffff0ff == 0xd503305f {
        return Some(Register::ClearExclusive);
    }
    Some(match word & !31 {
        0xd53bd040 => Register::Read(R::Tls),
        0xd51bd040 => Register::Write(R::Tls),
        0xd53bd0a0 => Register::Read(R::Tls2),
        0xd51bd0a0 => Register::Write(R::Tls2),
        0xd53bd060 => Register::Constant(0),
        0xd53b0020 => Register::Constant(0xb4448004),
        0xd53b00e0 => Register::Constant(4),
        0xd53be000 => Register::Constant(trames_interpreter::counter::frequency()),
        0xd53be020 | 0xd53be040 => Register::Counter {
            synchronized: false,
        },
        0xd53be0a0 | 0xd53be0c0 => Register::Counter { synchronized: true },
        0xd53b4400 => Register::Read(R::Fpcr),
        0xd53b4420 => Register::Read(R::Fpsr),
        0xd51b4400 => Register::Write(R::Fpcr),
        0xd51b4420 => Register::Write(R::Fpsr),
        0xd53b2400 | 0xd53b2420 => Register::Random,
        _ => return None,
    })
}
pub(super) fn floating(op: Register) -> bool {
    matches!(
        op,
        Register::Read(R::Fpcr | R::Fpsr) | Register::Write(R::Fpcr | R::Fpsr)
    )
}
pub(super) fn barrier(word: u32) -> bool {
    matches!(word & 0xfffff0ff, 0xd503309f | 0xd50330bf | 0xd50330df) || word == 0xd50330ff
}
pub(super) fn hint(word: u32) -> bool {
    trames_interpreter::system::hint(word)
}

#[derive(Clone, Copy)]
pub(super) struct Boundary {
    pub word: u32,
}
impl Boundary {
    pub fn decode(word: u32) -> Option<Self> {
        matches!(word & 0xffe0001f, 0xd4200000 | 0xd4400000).then_some(Self { word })
    }
    pub fn native_call(self, cpu: &trames_interpreter::Cpu) -> bool {
        self.word == 0xd44a8a40 && cpu.native_call_target().is_some()
    }
    pub fn fault(self, pc: u64) -> trames_engine::CpuFault {
        trames_engine::CpuFault::Trap {
            pc,
            instruction: self.word,
            signal: if self.word & 0xffe0001f == 0xd4200000 {
                5
            } else {
                4
            },
            code: 1,
        }
    }
}
