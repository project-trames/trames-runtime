// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux PTY controls independent of guest memory, task IDs and endpoints.
use super::{Errno, Terminal};

pub fn terminal_job_request(request: u32) -> bool {
    matches!(request, 0x5402..=0x5404 | 0x5409 | 0x540b | 0x5410 | 0x402c542b..=0x402c542d)
}
pub fn terminal_query_request(request: u32) -> bool {
    matches!(
        request,
        0x5401 | 0x802c542a | 0x540f | 0x5413 | 0x541b | 0x5429
    )
}

/// Owned until copied to the caller. PID queries and FIONREAD are distinct
/// scalar stores and never use a partial structure copy.
pub enum Snapshot {
    Attributes([u8; 36]),
    Extended([u8; 44]),
    Window([u8; 8]),
}
impl Snapshot {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Attributes(v) => v,
            Self::Extended(v) => v,
            Self::Window(v) => v,
        }
    }
}
pub fn input_len(request: u32) -> usize {
    match request {
        0x5402..=0x5404 => 36,
        0x402c542b..=0x402c542d => 44,
        0x5410 => 4,
        0x5414 => 8,
        _ => 0,
    }
}
impl Terminal {
    pub fn snapshot(&self, request: u32) -> Option<Snapshot> {
        Some(match request {
            0x5401 => Snapshot::Attributes(self.attributes),
            0x802c542a => Snapshot::Extended(self.termios2()),
            0x5413 => Snapshot::Window(self.window),
            _ => return None,
        })
    }
    pub fn set_termios(&mut self, request: u32, input: &[u8; 44]) -> Result<(), Errno> {
        let speeds = match request {
            0x5402..=0x5404 => None,
            0x402c542b..=0x402c542d => Some([
                u32::from_le_bytes(input[36..40].try_into().unwrap()),
                u32::from_le_bytes(input[40..].try_into().unwrap()),
            ]),
            _ => return Err(Errno(25)),
        };
        self.set_attributes(
            input[..36].try_into().unwrap(),
            speeds,
            matches!(request, 0x5404 | 0x402c542d),
        )
    }
    /// Return the packet status for a slave-side flush. The endpoint
    /// publishes it under the same terminal guard if packet mode is active.
    pub fn flush_queues(&mut self, master: bool, selector: u64) -> Result<u8, Errno> {
        if selector > 2 {
            return Err(Errno(22));
        }
        if selector == u64::from(master) || selector == 2 {
            self.flush_input();
        }
        if selector == u64::from(!master) || selector == 2 {
            self.flush_output();
        }
        Ok(if master { 0 } else { (selector + 1) as u8 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flush_uses_original_endpoint_and_invalid_selector_has_no_effect() {
        for master in [false, true] {
            for selector in [0, 1, 2, 3, u64::MAX] {
                let mut tty = Terminal::default();
                tty.input(b"\x04x\n");
                tty.queue_output(b"Y").unwrap();
                let result = tty.flush_queues(master, selector);
                if selector > 2 {
                    assert_eq!(result, Err(Errno(22)));
                } else {
                    assert_eq!(result, Ok(if master { 0 } else { selector as u8 + 1 }));
                }
                let input = selector == 2 || selector == u64::from(master);
                let output = selector == 2 || selector == u64::from(!master);
                assert_eq!(tty.readable(), !input);
                assert_eq!(tty.readable_bytes(false), if input { 0 } else { 2 });
                assert_eq!(tty.readable_bytes(true), if output { 0 } else { 4 });
            }
        }
    }
    #[test]
    fn query_snapshots_and_import_lengths_match_both_termios_layouts() {
        let mut tty = Terminal::default();
        for (get, set, len) in [(0x5401, 0x5402, 36), (0x802c542a, 0x402c542b, 44)] {
            let saved = tty.snapshot(get).unwrap();
            assert_eq!(saved.bytes().len(), len);
            let mut input = tty.termios2();
            input[0] ^= 1;
            tty.input(b"test\n");
            for i in 0..=2 {
                assert_eq!(input_len(set + i), len);
                tty.set_termios(set + i, &input).unwrap();
                assert_eq!(tty.readable(), i != 2);
                assert_ne!(tty.attributes[0], saved.bytes()[0]);
            }
        }
        assert_eq!(
            tty.snapshot(0x5413).unwrap().bytes().len(),
            input_len(0x5414)
        );
        assert!(tty.snapshot(0x541b).is_none());
    }
}
