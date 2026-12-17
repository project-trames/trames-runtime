// SPDX-License-Identifier: GPL-3.0-or-later
//! Transfer one already connected endpoint to the monitor. The other end is
//! never published and neither endpoint is selected by the Guest.
use std::{
    io::{self, Read, Write},
    process::{Child, Command},
};
use trames_platform::local_net::UnixStream;

pub(super) struct Link {
    client: UnixStream,
    monitor: UnixStream,
    size: (u16, u16),
}

impl Link {
    pub fn new(command: &mut Command, size: (u16, u16)) -> io::Result<Self> {
        let (client, monitor) = UnixStream::pair()?;
        #[cfg(unix)]
        {
            use std::os::{fd::AsRawFd, unix::process::CommandExt};
            let fd = monitor.as_raw_fd();
            if fd < 3 {
                return Err(io::Error::other("reserved console descriptor"));
            }
            // SAFETY: only the child clears the close-on-exec bit. No
            // allocation or locks between fork and exec. Link owns this fd
            // until spawn returns and the monitor acknowledges the transfer.
            unsafe {
                command.process_group(0).pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NEW_PROCESS_GROUP. Console controls go to the CLI.
            command.creation_flags(0x200);
        }
        Ok(Self {
            client,
            monitor,
            size,
        })
    }

    pub fn grant(&self, pipe: &mut impl Write, _pid: u32) -> io::Result<()> {
        pipe.write_all(b"T")?;
        for value in [self.size.0, self.size.1] {
            pipe.write_all(&value.to_le_bytes())?;
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            pipe.write_all(&self.monitor.as_raw_fd().to_le_bytes())
        }
        #[cfg(windows)]
        self.monitor.duplicate_to(_pid, pipe)
    }

    pub fn accept(self, child: &mut Child) -> io::Result<UnixStream> {
        // Read exactly the acknowledgement. Leave CAPTURE and all diagnostics
        // for wait_with_output, even if the command has already exited.
        let mut ack = [0; 8];
        child.stdout.as_mut().unwrap().read_exact(&mut ack)?;
        if &ack != b"TRM-PTY1" {
            return Err(io::Error::other("invalid monitor terminal acknowledgement"));
        }
        Ok(self.client)
    }
}
