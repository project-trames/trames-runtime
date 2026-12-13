// SPDX-License-Identifier: GPL-3.0-or-later
//! Native ARM64 record discovery precedes FP, TPIDR2, ZA and ZT restoration.
//! Each completed stage survives a later fault, on this same task.
//! Reference: Linux v6.12 arch/arm64/kernel/signal.c, restore_sigframe().
use super::aarch64::{EXTRA_MAGIC, SVE_MAGIC, TPIDR2_MAGIC, ZA_MAGIC, ZT_MAGIC};
use crate::user_access::{Failure, Inputs, Source, PAGE_SIZE};
use alloc::{boxed::Box, vec, vec::Vec};
use trames_execution::{Aarch64Abi, Aarch64State, GuestAbi, SmeConfig, SmeState};

const FPSIMD_MAGIC: u32 = 0x46508001;
#[derive(Clone, Copy)]
struct Record {
    address: u64,
    size: u32,
}
#[derive(Default)]
struct Records {
    fp: Option<Record>,
    sve: Option<Record>,
    tls: Option<Record>,
    za: Option<Record>,
    zt: Option<Record>,
}
#[derive(Clone, Copy)]
enum Phase {
    Parse,
    SveHeader,
    SvePayload,
    Fpsimd,
    Tpidr2,
    ZaHeader,
    ZaPayload,
    ZtHeader,
    ZtPayload,
    Done,
}
pub struct VectorRestore<F> {
    scan: Scan,
    address: u64,
    config: Option<SmeConfig>,
    sme2: bool,
    phase: Phase,
    records: Records,
    copies: Inputs<Failure<F>>,
    registers: Option<Box<SmeState>>,
    sve_payload: Vec<u8>,
    copied: usize,
    streaming: bool,
}
fn copied<T, F>(result: Result<T, Failure<F>>) -> Result<T, Failure<F>> {
    result.map_err(|e| match e {
        Failure::Error(_) => Failure::Error(14),
        other => other,
    })
}
fn invalid<T, F>() -> Result<T, Failure<F>> {
    Err(Failure::Error(22))
}
// __get_user_error still accesses the second scalar after a permanent error
// in the first. A genuine page wait suspends before that second access.
fn pair<const A: usize, const B: usize, F: Clone>(
    copies: &Inputs<Failure<F>>,
    memory: &mut Source<impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>>,
    first: u64,
    second: u64,
) -> Result<([u8; A], [u8; B]), Failure<F>> {
    let a = copies.read_array::<A>(memory, first);
    if let Err(Failure::Page(fault)) = &a {
        return Err(Failure::Page(fault.clone()));
    }
    let b = copies.read_array::<B>(memory, second);
    if let Err(Failure::Page(fault)) = &b {
        return Err(Failure::Page(fault.clone()));
    }
    Ok((copied(a)?, copied(b)?))
}
/// Only the current record can be incomplete. A regular header consists
/// of two aligned u32 fields. Remember the first result if the second
/// suspends, even if the first had a permanent get_user error.
struct Scan {
    offset: u64,
    limit: u64,
    extra: bool,
    first: Option<Result<u32, u32>>,
    extension: Option<Record>,
}
impl Default for Scan {
    fn default() -> Self {
        Self {
            offset: 592,
            limit: super::aarch64::FRAME_SIZE as u64,
            extra: false,
            first: None,
            extension: None,
        }
    }
}
impl Scan {
    fn header<F>(
        &mut self,
        memory: &mut Source<impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>>,
        address: u64,
    ) -> Result<(u32, u32), Failure<F>> {
        let mut scalar = |at| {
            let mut bytes = [0; 4];
            (memory.read)(at, &mut bytes)?;
            Ok(u32::from_le_bytes(bytes))
        };
        let first = match self.first.take() {
            Some(result) => result,
            None => match scalar(address) {
                Err(Failure::Page(f)) => return Err(Failure::Page(f)),
                Err(Failure::Error(_)) => Err(14),
                Ok(v) => Ok(v),
            },
        };
        let size = match scalar(address + 4) {
            Err(Failure::Page(f)) => {
                self.first = Some(first);
                return Err(Failure::Page(f));
            }
            Err(Failure::Error(_)) => return Err(Failure::Error(14)),
            Ok(v) => v,
        };
        Ok((first.map_err(Failure::Error)?, size))
    }
}
fn discover<F: Clone>(
    scan: &mut Scan,
    records: &mut Records,
    copies: &Inputs<Failure<F>>,
    memory: &mut Source<impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>>,
    frame: u64,
    sme: bool,
    sme2: bool,
) -> Result<(), Failure<F>> {
    loop {
        if scan.offset & 15 != 0 || scan.limit.saturating_sub(scan.offset) < 8 {
            return invalid();
        }
        let address = frame + scan.offset;
        let (magic, size) = if let Some(record) = scan.extension {
            (EXTRA_MAGIC, record.size)
        } else {
            scan.header(memory, address)?
        };
        if size as u64 > scan.limit - scan.offset {
            return invalid();
        }
        let record = Record { address, size };
        let slot = match magic {
            0 => return if size == 0 { Ok(()) } else { invalid() },
            FPSIMD_MAGIC => Some(&mut records.fp),
            SVE_MAGIC if sme => Some(&mut records.sve),
            TPIDR2_MAGIC if sme => Some(&mut records.tls),
            ZA_MAGIC if sme => Some(&mut records.za),
            ZT_MAGIC if sme2 => Some(&mut records.zt),
            0x45535201 => None,
            EXTRA_MAGIC => {
                if scan.extra || size < 32 {
                    return invalid();
                }
                scan.extension = Some(record);
                let (data, bytes) = pair::<8, 4, _>(copies, memory, address + 8, address + 16)?;
                if scan.limit - scan.offset - (size as u64) < 16 {
                    return invalid();
                }
                let end = address + size as u64;
                let (end_magic, end_size) = pair::<4, 4, _>(copies, memory, end, end + 4)?;
                if end_magic != [0; 4] || end_size != [0; 4] {
                    return invalid();
                }
                let data = u64::from_le_bytes(data);
                let bytes = u32::from_le_bytes(bytes) as u64;
                if data != end + 16
                    || data & 15 != 0
                    || bytes & 15 != 0
                    || bytes > frame + 256 * 1024 - data
                    || (data & 0x00ff_ffff_ffff_ffff)
                        .checked_add(bytes)
                        .is_none_or(|end| end > Aarch64Abi::ADDRESS_LIMIT)
                {
                    return invalid();
                }
                scan.offset = data - frame;
                scan.limit = scan.offset + bytes;
                scan.extra = true;
                scan.extension = None;
                continue;
            }
            _ => return invalid(),
        };
        if size < 8 {
            return invalid();
        }
        if let Some(slot) = slot {
            if slot.is_some() {
                return invalid();
            }
            *slot = Some(record);
        }
        scan.offset += size as u64;
    }
}

fn payload<F>(
    memory: &mut Source<impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>>,
    address: u64,
    bytes: &mut [u8],
    cursor: &mut usize,
) -> Result<(), Failure<F>> {
    while *cursor < bytes.len() {
        let at = address + *cursor as u64;
        let count = (bytes.len() - *cursor).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
        copied((memory.read)(at, &mut bytes[*cursor..*cursor + count]))?;
        *cursor += count;
    }
    Ok(())
}
impl<F: Clone> VectorRestore<F> {
    pub fn new(
        address: u64,
        config: Option<SmeConfig>,
        sme2: bool,
        registers: Option<&SmeState>,
    ) -> Self {
        Self {
            scan: Scan::default(),
            address,
            config,
            sme2,
            phase: Phase::Parse,
            records: Default::default(),
            copies: Default::default(),
            registers: registers.cloned().map(Box::new),
            sve_payload: Vec::new(),
            copied: 0,
            streaming: false,
        }
    }
    pub fn result(&self) -> Option<Option<Box<SmeState>>> {
        self.config.map(|_| self.registers.clone())
    }
    pub fn take_result(&mut self) -> Option<Option<Box<SmeState>>> {
        self.config.map(|_| self.registers.take())
    }
    fn advance(&mut self, phase: Phase) {
        self.phase = phase;
        self.copies = Default::default();
        self.copied = 0;
    }
    fn ensure_registers(&mut self) -> &mut SmeState {
        self.registers.get_or_insert_with(|| {
            Box::new(SmeState {
                vl: self.config.unwrap().vl as u64,
                ..Default::default()
            })
        })
    }
    pub fn resume(
        &mut self,
        state: &mut Aarch64State,
        read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<(), Failure<F>> {
        self.resume_with(state, true, read)
    }
    fn resume_with(
        &mut self,
        state: &mut Aarch64State,
        retain: bool,
        read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<(), Failure<F>> {
        let memory = &mut Source { retain, read };
        loop {
            match self.phase {
                Phase::Parse => {
                    if self.address & 15 != 0
                        || (self.address & 0x00ff_ffff_ffff_ffff)
                            + super::aarch64::FRAME_SIZE as u64
                            > Aarch64Abi::ADDRESS_LIMIT
                    {
                        return Err(Failure::Error(14));
                    }
                    if self.config.is_some_and(|c| !matches!(c.vl, 16 | 32 | 64))
                        || self.registers.as_ref().is_some_and(|r| !r.valid())
                    {
                        return invalid();
                    }
                    discover(
                        &mut self.scan,
                        &mut self.records,
                        &self.copies,
                        memory,
                        self.address,
                        self.config.is_some(),
                        self.sme2,
                    )?;
                    if self.records.fp.is_none() {
                        return invalid();
                    }
                    self.advance(Phase::SveHeader);
                }
                Phase::SveHeader => {
                    let Some(record) = self.records.sve else {
                        self.advance(Phase::Fpsimd);
                        continue;
                    };
                    if record.size < 16 {
                        return invalid();
                    }
                    let (vl, flags) = pair::<2, 2, _>(
                        &self.copies,
                        memory,
                        record.address + 8,
                        record.address + 10,
                    )?;
                    self.streaming = u16::from_le_bytes(flags) & 1 != 0;
                    // This engine profile advertises SME streaming SVE, not SVE.
                    let expected = if self.streaming {
                        self.config.unwrap().vl
                    } else {
                        0
                    };
                    if u16::from_le_bytes(vl) != expected {
                        return invalid();
                    }
                    if record.size == 16 {
                        if let Some(registers) = &mut self.registers {
                            registers.svcr &= !1;
                        }
                        self.advance(Phase::Fpsimd);
                    } else {
                        let bytes = expected as usize * 32 + expected as usize / 8 * 17;
                        if (record.size as usize) < 16 + bytes {
                            return invalid();
                        }
                        let registers = self.ensure_registers();
                        registers.z.fill(0);
                        registers.p.fill(0);
                        self.sve_payload = vec![0; bytes];
                        self.advance(Phase::SvePayload);
                    }
                }
                Phase::SvePayload => {
                    let record = self.records.sve.unwrap();
                    let result = payload(
                        memory,
                        record.address + 16,
                        &mut self.sve_payload,
                        &mut self.copied,
                    );
                    let registers = self.registers.as_mut().unwrap();
                    let z = if self.streaming {
                        self.config.unwrap().vl as usize * 32
                    } else {
                        0
                    };
                    let p = z / 16;
                    registers.z[..z].copy_from_slice(&self.sve_payload[..z]);
                    registers.p[..p].copy_from_slice(&self.sve_payload[z..z + p]);
                    result?;
                    if self.streaming {
                        registers.svcr |= 1;
                    }
                    self.advance(Phase::Fpsimd);
                }
                Phase::Fpsimd => {
                    let record = self.records.fp.unwrap();
                    if self.records.sve.is_none() && record.size != 528 {
                        return invalid();
                    }
                    let vectors = self.copies.read_array::<512>(memory, record.address + 16);
                    if let Err(Failure::Page(fault)) = &vectors {
                        return Err(Failure::Page(fault.clone()));
                    }
                    let (fpsr, fpcr) = pair::<4, 4, _>(
                        &self.copies,
                        memory,
                        record.address + 8,
                        record.address + 12,
                    )?;
                    let vectors = copied(vectors)?;
                    for index in 0..32 {
                        state.vectors[index] = u128::from_le_bytes(
                            vectors[index * 16..index * 16 + 16].try_into().unwrap(),
                        );
                    }
                    state.fpsr = u32::from_le_bytes(fpsr);
                    state.fpcr = u32::from_le_bytes(fpcr);
                    if let Some(registers) = self
                        .registers
                        .as_mut()
                        .filter(|registers| registers.svcr & 1 != 0)
                    {
                        for (index, vector) in state.vectors.iter().enumerate() {
                            let offset = index * registers.vl as usize;
                            registers.z[offset..offset + 16].copy_from_slice(&vector.to_le_bytes());
                        }
                    }
                    self.advance(Phase::Tpidr2);
                }
                Phase::Tpidr2 => {
                    if let Some(record) = self.records.tls {
                        if record.size != 16 {
                            return invalid();
                        }
                        state.tpidr2_el0 = u64::from_le_bytes(copied(
                            self.copies.read_array::<8>(memory, record.address + 8),
                        )?);
                    }
                    self.advance(Phase::ZaHeader);
                }
                Phase::ZaHeader => {
                    let Some(record) = self.records.za else {
                        self.advance(Phase::ZtHeader);
                        continue;
                    };
                    if record.size < 16 {
                        return invalid();
                    }
                    let vl = u16::from_le_bytes(copied(
                        self.copies.read_array::<2>(memory, record.address + 8),
                    )?);
                    if vl != self.config.unwrap().vl {
                        return invalid();
                    }
                    if record.size == 16 {
                        if let Some(registers) = &mut self.registers {
                            registers.svcr &= !2;
                        }
                        self.advance(Phase::ZtHeader);
                    } else {
                        if (record.size as usize) < 16 + vl as usize * vl as usize {
                            return invalid();
                        }
                        let registers = self.ensure_registers();
                        registers.za.fill(0);
                        registers.zt.fill(0);
                        self.advance(Phase::ZaPayload);
                    }
                }
                Phase::ZaPayload => {
                    let record = self.records.za.unwrap();
                    let vl = self.config.unwrap().vl as usize;
                    let registers = self.registers.as_mut().unwrap();
                    payload(
                        memory,
                        record.address + 16,
                        &mut registers.za[..vl * vl],
                        &mut self.copied,
                    )?;
                    registers.svcr |= 2;
                    self.advance(Phase::ZtHeader);
                }
                Phase::ZtHeader => {
                    let Some(record) = self.records.zt else {
                        self.advance(Phase::Done);
                        continue;
                    };
                    if self
                        .registers
                        .as_ref()
                        .is_none_or(|registers| registers.svcr & 2 == 0)
                        || record.size != 80
                    {
                        return invalid();
                    }
                    if u16::from_le_bytes(copied(
                        self.copies.read_array::<2>(memory, record.address + 8),
                    )?) != 1
                    {
                        return invalid();
                    }
                    self.advance(Phase::ZtPayload);
                }
                Phase::ZtPayload => {
                    let record = self.records.zt.unwrap();
                    payload(
                        memory,
                        record.address + 16,
                        &mut self.registers.as_mut().unwrap().zt,
                        &mut self.copied,
                    )?;
                    self.advance(Phase::Done);
                }
                Phase::Done => return Ok(()),
            }
        }
    }
}

#[cfg(all(feature = "hosted", not(feature = "guest-amd64")))]
pub(super) type Floating = VectorRestore<trames_memory::PageFault>;
#[cfg(all(feature = "hosted", not(feature = "guest-amd64")))]
impl Floating {
    pub fn progress(
        &mut self,
        state: &mut Aarch64State,
        memory: &impl trames_memory::CpuMemory,
    ) -> Result<(), crate::user_copy::CopyError> {
        use crate::user_copy::CopyError;
        self.resume_with(state, memory.async_faults_possible(), |address, bytes| {
            memory.read(address, bytes).map_err(|error| match error {
                trames_memory::MemoryError::Pending(fault) => Failure::Page(fault),
                _ => Failure::Error(14),
            })
        })
        .map_err(|error| match error {
            Failure::Page(fault) => CopyError::Page(fault),
            Failure::Error(errno) => CopyError::Error(crate::files::Errno(errno)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn second_header_field_wait_does_not_forget_an_earlier_permanent_error() {
        let mut task = VectorRestore::new(0, None, false, None);
        let mut state = Aarch64State::default();
        let mut calls = 0;
        let mut read = |at: u64, bytes: &mut [u8]| {
            calls += 1;
            match calls {
                1 => {
                    assert_eq!(at, 592);
                    Err(Failure::Error(5))
                }
                2 => {
                    assert_eq!(at, 596);
                    Err(Failure::Page(7))
                }
                3 => {
                    assert_eq!(at, 596);
                    bytes.fill(0);
                    Ok(())
                }
                _ => panic!("repeated header access"),
            }
        };
        assert_eq!(task.resume(&mut state, &mut read), Err(Failure::Page(7)));
        assert_eq!(task.resume(&mut state, read), Err(Failure::Error(14)));
        assert_eq!(calls, 3);
    }

    #[test]
    fn extended_record_walk_keeps_only_the_current_header_across_waits() {
        const DATA: usize = 1168;
        const N: usize = 8192;
        let mut mem = vec![0u8; DATA + (N + 1) * 16];
        let mut word = |at: usize, v: u32| mem[at..at + 4].copy_from_slice(&v.to_le_bytes());
        word(592, FPSIMD_MAGIC);
        word(596, 528);
        word(1120, EXTRA_MAGIC);
        word(1124, 32);
        word(1128, DATA as u32);
        word(1136, ((N + 1) * 16) as u32);
        for i in 0..N {
            word(DATA + 16 * i, 0x45535201);
            word(DATA + 16 * i + 4, 16);
        }
        let mut restore = VectorRestore::new(0, None, false, None);
        let mut state = Aarch64State::default();
        let mut next = DATA;
        let mut waits = 0;
        let mut read = |at: u64, bytes: &mut [u8]| {
            let at = at as usize;
            if at >= DATA {
                assert_eq!(at, next);
                assert_eq!(bytes.len(), 4);
                if at == DATA + waits * 1024 + 4 && waits < N / 64 {
                    waits += 1;
                    return Err(Failure::Page(at));
                }
                next += if at & 15 == 0 { 4 } else { 12 };
            }
            bytes.copy_from_slice(&mem[at..at + bytes.len()]);
            Ok(())
        };
        for i in 0..N / 64 {
            let at = DATA + i * 1024 + 4;
            assert_eq!(
                restore.resume(&mut state, &mut read),
                Err(Failure::Page(at))
            );
            assert_eq!(restore.scan.offset, (at - 4) as u64);
        }
        assert_eq!(restore.resume(&mut state, read), Ok(()));
        assert_eq!((next, waits), (mem.len(), N / 64));
    }
}
