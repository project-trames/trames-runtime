// SPDX-License-Identifier: GPL-3.0-or-later
//! Foreground Session console. Editing, echo, job control and the line
//! discipline live in the original kernel PTY. The launcher transports bytes.
use crate::ipc::Watch;
use std::io::{self, Read, Write};
use trames_linux::{HostWait, TerminalEvent};
use trames_platform::local_net::UnixStream;

/// Native operations must return WouldBlock when their stream stalls.
/// Register before the deciding check, including for asynchronous drain.
pub trait Frontend {
    fn interest(&mut self, wait: &mut HostWait, input: bool, output: bool) -> io::Result<()>;
    fn event(&mut self) -> Option<TerminalEvent>;
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize>;
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize>;
    fn finish(&mut self) -> io::Result<bool> {
        Ok(true)
    }
}

fn attempt(mut op: impl FnMut() -> io::Result<usize>) -> io::Result<Option<usize>> {
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result.map(Some),
        }
    }
}

/// Each direction retains at most one partial transfer. A full input ring
/// never prevents draining output. EOF ends input only, leaving signals,
/// resizes and output live until the monitor retires.
pub fn forward(
    mut socket: UnixStream,
    wait: &mut HostWait,
    frontend: &mut impl Frontend,
) -> io::Result<()> {
    socket.set_nonblocking(true)?;
    let mut tx = [0u8; 8192 + 5];
    let mut rx = [0u8; 16384];
    let mut pending = 0..0;
    let mut output = 0..0;
    let mut input = true;
    let mut retired = false;
    loop {
        wait.begin();
        frontend.interest(wait, input && pending.is_empty(), !output.is_empty())?;
        if retired {
            if frontend.finish()? {
                return Ok(());
            }
            wait.wait()?;
            continue;
        }
        socket.interest(wait, output.is_empty(), !pending.is_empty())?;
        let mut progress = false;
        if output.is_empty() {
            if let Some(count) = attempt(|| socket.read(&mut rx))? {
                if count == 0 {
                    retired = true;
                    input = false;
                    continue;
                }
                output = 0..count;
                progress = true;
            }
        }
        if !output.is_empty() {
            if let Some(n) = attempt(|| frontend.write(&rx[output.clone()]))? {
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                output.start += n;
                progress = true;
            }
        }
        if pending.is_empty() {
            let frame = match frontend.event() {
                Some(TerminalEvent::Resize { rows, columns }) => {
                    Some((1, (u32::from(rows) << 16) | u32::from(columns), 0))
                }
                Some(TerminalEvent::Signal(sig)) => Some((2, sig, 0)),
                None if input => match attempt(|| frontend.read(&mut tx[5..]))? {
                    Some(0) => {
                        input = false;
                        Some((3, 0, 0))
                    }
                    Some(n) => Some((0, n as u32, n)),
                    None => None,
                },
                None => None,
            };
            if let Some((kind, value, count)) = frame {
                tx[0] = kind;
                tx[1..5].copy_from_slice(&value.to_be_bytes());
                pending = 0..5 + count;
                progress = true;
            }
        }
        if !pending.is_empty() {
            match attempt(|| socket.write(&tx[pending.clone()])) {
                Ok(Some(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Some(n)) => {
                    pending.start += n;
                    progress = true;
                }
                Ok(None) => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    // The peer may finish before consuming all stdin. Retain
                    // any remaining output and still require CAPTURE.
                    input = false;
                    pending = 0..0;
                }
                Err(e) => return Err(e),
            }
        }
        if !progress {
            wait.wait()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct Console {
        stage: usize,
        bytes: Vec<u8>,
        flushed: bool,
        deadline: Instant,
    }
    impl Frontend for Console {
        fn interest(&mut self, wait: &mut HostWait, _: bool, _: bool) -> io::Result<()> {
            if Instant::now() >= self.deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            wait.until(self.deadline);
            Ok(())
        }
        fn event(&mut self) -> Option<TerminalEvent> {
            match self.stage {
                0 => {
                    self.stage += 1;
                    Some(TerminalEvent::Resize {
                        rows: 321,
                        columns: 456,
                    })
                }
                3 => {
                    self.stage += 1;
                    Some(TerminalEvent::Signal(2))
                }
                _ => None,
            }
        }
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.stage += 1;
            match self.stage {
                2 => {
                    bytes[..4].copy_from_slice(b"\x03\0\xff\n");
                    Ok(4)
                }
                3 => Ok(0),
                _ => panic!("read after EOF"),
            }
        }
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let n = bytes.len().min(257);
            self.bytes.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn finish(&mut self) -> io::Result<bool> {
            self.flushed = true;
            Ok(true)
        }
    }

    #[test]
    fn partial_terminal_writes_and_controls_survive_input_eof() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let monitor = std::thread::spawn(move || {
            let mut data = [0; 24];
            peer.read_exact(&mut data).unwrap();
            assert_eq!(
                &data,
                b"\x01\x01A\x01\xc8\0\0\0\0\x04\x03\0\xff\n\x03\0\0\0\0\x02\0\0\0\x02"
            );
            peer.write_all(&[0, 0xff, 3, 10].repeat(65536)).unwrap();
        });
        let mut console = Console {
            stage: 0,
            bytes: Vec::new(),
            flushed: false,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        forward(client, &mut HostWait::new().unwrap(), &mut console).unwrap();
        monitor.join().unwrap();
        assert!(console.flushed);
        assert_eq!(console.bytes, [0, 0xff, 3, 10].repeat(65536));
    }
}
