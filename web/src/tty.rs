// SPDX-License-Identifier: GPL-3.0-or-later
//! Browser transport for the common terminal line discipline.
use crate::{memory::Space, Result, BLOCK};
use trames_kernel_files::terminal::{control, Terminal};
pub struct Tty {
    pub output: Vec<u8>,
    pub line: Terminal,
}
impl Tty {
    pub fn new(cols: u16, rows: u16) -> Self {
        let mut line = Terminal::default();
        line.resize(rows, cols);
        Self {
            output: vec![],
            line,
        }
    }
    pub fn ioctl(&mut self, m: &mut Space, request: u64, arg: u64) -> Result<u64> {
        let req = request as u32;
        if let Some(snapshot) = self.line.snapshot(req) {
            m.write(arg, snapshot.bytes())?;
            return Ok(0);
        }
        match req {
            0x5402..=0x5404 | 0x402c542b..=0x402c542d => {
                let mut bytes = [0; 44];
                m.read(arg, &mut bytes[..control::input_len(req)])?;
                self.line.set_termios(req, &bytes).map_err(|e| e.0 as i32)?;
            }
            0x540b => {
                self.line.flush_queues(false, arg).map_err(|e| e.0 as i32)?;
            }
            0x540f => m.write(arg, &self.line.foreground.to_le_bytes())?,
            0x5410 => self.line.foreground = m.u32(arg)?,
            0x541b => m.write(arg, &(self.line.readable_bytes(false) as u32).to_le_bytes())?,
            0x5429 => m.write(arg, &self.line.session.to_le_bytes())?,
            _ => return Err(25),
        }
        Ok(0)
    }
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        let n = self
            .line
            .peek_input(out)
            .map_err(|e| if e.0 == 11 { BLOCK } else { e.0 as i32 })?;
        self.line.consume_input(n);
        Ok(n)
    }
    pub fn write(&mut self, bytes: &[u8]) {
        self.output.extend(self.line.output(bytes));
    }
    pub fn input(&mut self, bytes: &[u8]) -> bool {
        let signals = self.line.input(bytes);
        self.line.flush_echo();
        self.output.extend(self.line.drain_output(65536));
        signals.contains(&2)
    }
}
