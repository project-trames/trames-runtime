// SPDX-License-Identifier: GPL-3.0-or-later
//! One owned snapshot, allocation-free framing/replay after scratch warm-up.
use super::*;
pub(in crate::backend) const OPERATION: u64 = 277;
pub(in crate::backend) const CAPABILITY: u64 = 1 << 18;
pub(in crate::backend) const WORDS: usize = 8192;
const HEADER_MASK: u64 = 0xffff | (0x1f << 16) | (0xffff << 32);
fn shape(word: u64) -> Option<(u64, usize, usize)> {
    let word = u64::from_le(word);
    let op = word & 0xffff;
    let argc = ((word >> 16) & 0x1f) as usize;
    let length = ((word >> 32) & 0xffff) as usize;
    (word & !HEADER_MASK == 0 && (2..=16).contains(&argc) && length > argc)
        .then_some((op, argc, length))
}
pub(in crate::backend) fn preflight(tape: &[u64], device: u64, command: u64) -> Result<bool> {
    let mut secondary = false;
    let mut at = 0;
    while at < tape.len() {
        let (op, _, length) = shape(tape[at]).ok_or(Failure::Vk(vk::Result::ERROR_UNKNOWN))?;
        let end = at
            .checked_add(length)
            .filter(|end| *end <= tape.len())
            .ok_or(Failure::Vk(vk::Result::ERROR_UNKNOWN))?;
        if !(core_commands::records_only(op) || op == 219 || op == 39)
            || op == 39 && end != tape.len()
            || u64::from_le(tape[at + 1]) != device
            || u64::from_le(tape[at + 2]) != command
        {
            return invalid();
        }
        secondary |= op == 219;
        at = end;
    }
    Ok(!secondary)
}
pub(in crate::backend) fn bytes(words: &[u64]) -> &[u8] {
    // Initialized owned words have no invalid byte representations. This shared
    // view lasts through synchronous recording; the snapshot cannot grow/mutate.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), std::mem::size_of_val(words)) }
}
impl Backend {
    pub(in crate::backend) fn command_tape(
        &mut self,
        m: &impl CpuMemory,
        a: [u64; 16],
        device: &Arc<Device>,
    ) -> Result<()> {
        let length = bounded(a[3], WORDS)?;
        if length == 0 {
            return invalid();
        }
        let command = self.object(a[1], Kind::CommandBuffer)?;
        let mut tape = std::mem::take(&mut self.command_tape);
        let result = (|| {
            if tape.len() < length {
                tape.resize(length, 0);
            }
            // A single guest read completes before the first native effect.
            let snapshot = unsafe {
                std::slice::from_raw_parts_mut(tape.as_mut_ptr().cast::<u8>(), length * 8)
            };
            m.read(a[2], snapshot)?;
            let tape = &tape[..length];
            preflight(tape, a[0], a[1])?;
            let mut at = 0;
            while at < length {
                // Preflight already proved this immutable snapshot's headers.
                // Decode fields only; do not repeat its admission checks.
                let header = u64::from_le(tape[at]);
                let op = header & 0xffff;
                let argc = ((header >> 16) & 0x1f) as usize;
                let words = ((header >> 32) & 0xffff) as usize;
                let frame = &tape[at..at + words];
                let mut args = [0; 16];
                for (out, word) in args.iter_mut().zip(&frame[1..1 + argc]) {
                    *out = u64::from_le(*word);
                }
                // Secondary observation retains its completion boundary;
                // ending this command does not reap unrelated submissions.
                if op == 219 {
                    self.collect();
                }
                let mut packet = Packet(bytes(frame));
                match self.device_call_recording(&mut packet, op, args, device, Some(&command)) {
                    Err(Failure::Memory(_)) => return invalid(),
                    result => result?,
                }
                at += words;
            }
            Ok(())
        })();
        self.command_tape = tape;
        result
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn header(op: u64, args: usize, words: usize) -> u64 {
        (op | ((args as u64) << 16) | ((words as u64) << 32)).to_le()
    }
    #[test]
    fn frames_preflight_lengths_owners_reserved_bits_and_terminal_end() {
        let good = [
            header(46, 2, 3),
            7u64.to_le(),
            8u64.to_le(),
            header(39, 2, 3),
            7u64.to_le(),
            8u64.to_le(),
        ];
        assert!(preflight(&good, 7, 8).is_ok());
        for (index, value) in [
            (0, header(46, 1, 3)),
            (0, header(46, 17, 18)),
            (0, header(46, 2, 2)),
            (0, header(46, 2, 7)),
            (0, header(33, 2, 3)),
            (0, header(39, 2, 3)),
            (0, header(277, 2, 3)),
            (0, good[0] | (1u64 << 31).to_le()),
            (1, 9u64.to_le()),
            (2, 9u64.to_le()),
            (3, header(39, 2, 4)),
        ] {
            let mut bad = good;
            bad[index] = value;
            assert!(preflight(&bad, 7, 8).is_err(), "{index}: {value:x}");
        }
        assert!(preflight(&good[..5], 7, 8).is_err());
    }
}
