// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared signal policy for both guest ABIs. The embedding supplies original
//! task and process queues, object locking and faultable user copies.
use super::Info;

pub const UNBLOCKABLE: u64 = (1 << 8) | (1 << 18);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Action {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl Action {
    pub fn encode(self) -> [u8; 32] {
        let mut bytes = [0; 32];
        for (part, value) in
            bytes
                .chunks_exact_mut(8)
                .zip([self.handler, self.flags, self.restorer, self.mask])
        {
            part.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
}

impl Action {
    pub fn decode(bytes: [u8; 32]) -> Self {
        let word = |i| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        Self {
            handler: word(0),
            flags: word(8) as u32 as u64 & 0xdc00_0007,
            restorer: word(16),
            mask: word(24) & !UNBLOCKABLE,
        }
    }
    pub fn validate(signal: u32, install: bool) -> Result<usize, u32> {
        if !(1..=64).contains(&signal) || install && matches!(signal, 9 | 19) {
            return Err(22);
        }
        Ok(signal as usize)
    }
    pub fn handler_mask(self, signal: u32, current: u64) -> u64 {
        let block = if self.flags & 0x4000_0000 == 0 {
            1u64 << (signal - 1)
        } else {
            0
        };
        (current | self.mask | block) & !UNBLOCKABLE
    }
    /// Init protection is evaluated after accounting for a forced ancestor
    /// KILL/STOP. Masked records remain available to a synchronous reader.
    pub fn admits(self, masked: bool, traced: bool, protected_init: bool) -> bool {
        masked || self.handler > 1 || !protected_init && (self.handler != 1 || traced)
    }
    pub fn auto_reap(self) -> bool {
        self.handler == 1 || self.flags & 2 != 0
    }
    pub fn child_notice(self, code: i32) -> bool {
        self.handler != 1 && !(matches!(code, 5 | 6) && self.flags & 1 != 0)
    }
    pub fn resets(self) -> bool {
        self.flags & 0x8000_0000 != 0
    }
}

#[derive(Clone, Copy)]
pub struct ActionTable([Action; 65]);
impl Default for ActionTable {
    fn default() -> Self {
        Self([Action::default(); 65])
    }
}
impl ActionTable {
    pub fn get(&self, signal: usize) -> Action {
        self.0[signal]
    }
    pub fn set(&mut self, signal: usize, action: Action) {
        self.0[signal] = action;
    }
    pub fn set_handler(&mut self, signal: usize, handler: u64) {
        self.0[signal].handler = handler;
    }
    /// Caller holds sighand across selection and removal. A racing reader
    /// winning the last record must not consume SA_RESETHAND.
    pub fn claim<T>(
        &mut self,
        signal: u32,
        take: impl FnOnce() -> Option<T>,
    ) -> Option<(Action, T)> {
        let index = Action::validate(signal, false).ok()?;
        let action = self.0[index];
        if action.handler <= 1 {
            return None;
        }
        let info = take()?;
        if action.resets() {
            self.0[index].handler = 0;
        }
        Some((action, info))
    }
    pub fn accept(&mut self, signal: u32, action: Action) {
        if action.resets() && (1..=64).contains(&signal) && self.0[signal as usize] == action {
            self.0[signal as usize].handler = 0;
        }
    }
    pub fn force_frame(&mut self, signal: Option<u32>, mask: u64) -> Option<u64> {
        let action = &mut self.0[11];
        let bit = 1u64 << 10;
        let blocked = mask & bit != 0;
        if signal == Some(11) || blocked || action.handler == 1 {
            action.handler = 0;
        }
        blocked.then_some(mask & !bit)
    }
    pub fn exchange(
        &mut self,
        signal: usize,
        new: Option<Action>,
        changed: impl FnOnce(Action),
    ) -> Action {
        let old = self.0[signal];
        if let Some(action) = new {
            self.0[signal] = action;
            changed(action);
        }
        old
    }
    pub fn masks(&self) -> (u64, u64) {
        self.0
            .iter()
            .enumerate()
            .skip(1)
            .fold((0, 0), |(ignored, caught), (signal, action)| {
                let bit = 1u64 << (signal - 1);
                (
                    ignored | if action.handler == 1 { bit } else { 0 },
                    caught | if action.handler > 1 { bit } else { 0 },
                )
            })
    }
    pub fn exec(mut self) -> Self {
        for action in &mut self.0 {
            // Only SIG_IGN survives an image change. A saved restorer
            // address, handler flags and mask all belong to the old image.
            *action = Action {
                handler: u64::from(action.handler == 1),
                ..Default::default()
            };
        }
        self
    }
}
/// Parsed input contains no borrowed memory. Its actual owner chooses the
/// current mask at the single state mutation, retaining the entry predecessor.
pub struct MaskInput {
    how: u32,
    bits: Option<u64>,
}
impl MaskInput {
    pub fn parse(how: u32, bits: Option<u64>) -> Result<Self, u32> {
        if bits.is_some() && how > 2 {
            return Err(22);
        }
        Ok(Self { how, bits })
    }
    pub fn apply(&self, current: u64) -> Option<u64> {
        self.bits.map(|bits| {
            (match self.how {
                0 => current | bits,
                1 => current & !bits,
                2 => bits,
                _ => unreachable!(),
            }) & !UNBLOCKABLE
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub signal: u32,
    pub code: i32,
    pub address: u64,
}
impl Fault {
    pub fn precise<A: trames_execution::GuestAbi>(self, action: Action, mask: u64) -> Option<Info> {
        if !(1..32).contains(&self.signal)
            || action.handler <= 1
            || mask & (1 << (self.signal - 1)) != 0
        {
            return None;
        }
        Some(Info {
            code: self.code,
            fault: Some(self.address & A::FAULT_ADDRESS_MASK),
            ..Default::default()
        })
    }
}
pub fn ignored(sig: u32, action: Action) -> bool {
    action.handler == 1 || action.handler == 0 && matches!(sig, 17 | 23 | 28)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Terminate,
    Stop,
    Ignore,
    Handler,
}
pub fn disposition(sig: u32, action: Action) -> Disposition {
    if sig == 9 || action.handler == 0 && !matches!(sig, 17 | 18 | 23 | 28 | 19..=22) {
        Disposition::Terminate
    } else if sig == 19 || action.handler == 0 && matches!(sig, 20..=22) {
        Disposition::Stop
    } else if action.handler <= 1 {
        Disposition::Ignore
    } else {
        Disposition::Handler
    }
}
