// SPDX-License-Identifier: GPL-3.0-or-later
//! The original IP message ABI, prepared once for an accepted operation.
use super::*;

enum Buffer {
    Scalar(u64, usize),
    Vectored(Vectors),
    RawVectors(Vec<(u64, usize)>, usize),
}
impl Buffer {
    fn size(&self) -> usize {
        match self {
            Self::Scalar(_, size) => *size,
            Self::Vectored(vectors) => vectors.size,
            Self::RawVectors(_, size) => *size,
        }
    }
    fn write_at(&self, memory: &mut impl CpuMemory, offset: usize, mut bytes: &[u8]) -> Result<()> {
        if offset == 0 {
            return self.write(memory, bytes);
        }
        let parts = match self {
            Self::Scalar(pointer, _) => {
                return memory
                    .write(*pointer + offset as u64, bytes)
                    .map_err(|_| Errno(14))
            }
            Self::Vectored(vectors) => &vectors.parts,
            Self::RawVectors(parts, _) => parts,
        };
        let mut skip = offset;
        for &(pointer, length) in parts {
            if bytes.is_empty() {
                break;
            }
            if skip >= length {
                skip -= length;
                continue;
            }
            let n = (length - skip).min(bytes.len());
            memory
                .write(pointer + skip as u64, &bytes[..n])
                .map_err(|_| Errno(14))?;
            bytes = &bytes[n..];
            skip = 0;
        }
        Ok(())
    }
    fn write(&self, memory: &mut impl CpuMemory, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Scalar(pointer, _) => memory.write(*pointer, bytes).map_err(|_| Errno(14)),
            Self::Vectored(vectors) => vectors.write(memory, bytes),
            Self::RawVectors(parts, _) => Linux::scatter(memory, parts, bytes),
        }
    }
}
struct MessageOutput {
    header: u64,
    control: u64,
    capacity: usize,
}
enum Transfer {
    Send {
        bytes: Vec<u8>,
        peer: Option<Vec<u8>>,
        info: Option<trames_net::DatagramControl>,
    },
    Receive {
        buffer: Buffer,
        address: Option<AddressOutput>,
        message: Option<MessageOutput>,
    },
}
pub(crate) struct Prepared {
    progress: trames_net::MessageProgress,
    address_size: usize,
    transfer: Transfer,
    pending: Option<Box<ReceiveCopy>>,
}
#[derive(Default)]
struct ReceiveCopy {
    packet: Option<trames_net::Received>,
    copies: crate::copy_replay::Replay,
}
impl Prepared {
    /// Only a parked receive needs to revalidate its captured destinations.
    /// No guest header or send input is imported again after acceptance.
    pub fn recheck(&mut self, memory: &impl CpuMemory) -> Result<()> {
        if self.progress.partial().is_some() {
            return Ok(());
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.packet.is_some())
        {
            return Ok(());
        }
        let Transfer::Receive {
            buffer,
            address,
            message,
        } = &self.transfer
        else {
            return Ok(());
        };
        let mut check = |address, len| {
            Linux::check_with_fault(memory, address, len, Access::Write, |fault| {
                if let Some(pending) = self.pending.as_mut() {
                    pending.copies.fault = Some(fault);
                }
            })
        };
        match buffer {
            Buffer::Scalar(pointer, size) => check(*pointer, *size)?,
            Buffer::Vectored(vectors) => {
                for &(pointer, size) in &vectors.parts {
                    check(pointer, size)?;
                }
            }
            Buffer::RawVectors(parts, _) => {
                for &(pointer, size) in parts {
                    if size != 0 {
                        check(pointer, size)?;
                    }
                }
            }
        }
        if let Some(output) = message {
            check(output.header, 56)?;
            check(output.control, output.capacity)?;
        }
        if let Some(output) = address {
            check(output.length_pointer, 4)?;
            check(output.pointer, output.capacity.min(self.address_size))?;
        }
        Ok(())
    }
    /// Raw byte calls retain their original scalar/vector ABI, including its
    /// caps, empty records, error order and one-packet gather/scatter behavior.
    pub fn raw(number: u32, a: [u64; 6], memory: &impl CpuMemory, flags: u32) -> Result<Self> {
        let read = matches!(number, 63 | 65);
        let transfer = if read {
            let buffer = if number == 63 {
                Buffer::Scalar(a[1], Linux::read_parameters(a, memory)?)
            } else {
                let (parts, size) = Linux::readv_parts(memory, a)?;
                Buffer::RawVectors(parts, size)
            };
            Transfer::Receive {
                buffer,
                address: None,
                message: None,
            }
        } else {
            let mut bytes = Vec::new();
            if number == 64 {
                Linux::write_transport(a, memory, &mut bytes, |_| Ok(0))?;
            } else {
                Linux::writev_transport_mode(a, memory, &mut bytes, false, |_| Ok(0))?;
            }
            Transfer::Send {
                bytes,
                peer: None,
                info: None,
            }
        };
        // The original VFS checks access after the raw ABI imports its buffers.
        // O_PATH read behavior and the original write access order are retained.
        if if read {
            !trames_vfs::fd_can_read(flags)
        } else {
            !trames_vfs::fd_can_write(flags)
        } {
            return Err(Errno(9));
        }
        Ok(Self {
            pending: memory.async_faults_possible().then(Default::default),
            progress: trames_net::MessageProgress::new(0),
            address_size: 0,
            transfer,
        })
    }
    pub fn new(
        number: u32,
        a: [u64; 6],
        memory: &impl CpuMemory,
        address_size: usize,
        datagram_limit: Option<usize>,
    ) -> Result<Self> {
        let transfer = match number {
            206 => {
                if datagram_limit.is_some_and(|limit| a[2] > limit as u64) {
                    return Err(Errno(90));
                }
                let count = a[2].min(trames_net::MAX_TRANSFER as u64) as usize;
                Linux::check(memory, a[1], count, Access::Read)?;
                let peer = if a[4] == 0 {
                    None
                } else {
                    Some(address(memory, a[4], a[5])?)
                };
                let mut bytes = vec![0; count];
                memory.read(a[1], &mut bytes).map_err(|_| Errno(14))?;
                Transfer::Send {
                    bytes,
                    peer,
                    info: None,
                }
            }
            207 => {
                let count = a[2].min(trames_net::MAX_TRANSFER as u64) as usize;
                Linux::check(memory, a[1], count, Access::Write)?;
                Transfer::Receive {
                    buffer: Buffer::Scalar(a[1], count),
                    address: AddressOutput::prepare(memory, a[4], a[5], address_size)?,
                    message: None,
                }
            }
            211 | 212 => {
                let receive = number == 212;
                let access = if receive { Access::Write } else { Access::Read };
                Linux::check(memory, a[1], 56, access)?;
                Linux::check(memory, a[1], 56, Access::Read)?;
                let name = u64_at(memory, a[1])?;
                let name_size = u32_at(memory, a[1] + 8)?;
                let control = u64_at(memory, a[1] + 32)?;
                let control_size = u64_at(memory, a[1] + 40)?;
                if control_size != 0 {
                    if control_size > trames_net::MAX_TRANSFER as u64 {
                        return Err(Errno(22));
                    }
                    Linux::check(memory, control, control_size as usize, access)?;
                }
                let info = if receive {
                    None
                } else {
                    trames_net::packet_control(control_size, |offset, bytes| {
                        memory
                            .read(control + offset, bytes)
                            .map_err(|_| NetError(14))
                    })
                    .map_err(net)?
                };
                let vectors = Vectors::prepare_prefix(
                    memory,
                    u64_at(memory, a[1] + 16)?,
                    u64_at(memory, a[1] + 24)?,
                    access,
                    receive || datagram_limit.is_none(),
                    if receive {
                        trames_net::MAX_TRANSFER
                    } else {
                        datagram_limit.unwrap_or(trames_net::MAX_TRANSFER)
                    },
                )?;
                if receive {
                    Transfer::Receive {
                        buffer: Buffer::Vectored(vectors),
                        address: AddressOutput::prepare(memory, name, a[1] + 8, address_size)?,
                        message: Some(MessageOutput {
                            header: a[1],
                            control,
                            capacity: control_size as usize,
                        }),
                    }
                } else {
                    let peer = if name == 0 {
                        None
                    } else {
                        Some(address(memory, name, name_size as u64)?)
                    };
                    Transfer::Send {
                        bytes: vectors.read(memory)?,
                        peer,
                        info,
                    }
                }
            }
            _ => return Err(Errno(38)),
        };
        Ok(Self {
            pending: memory.async_faults_possible().then(Default::default),
            address_size,
            progress: trames_net::MessageProgress::new(
                a[if matches!(number, 206 | 207) { 3 } else { 2 }] as u32,
            ),
            transfer,
        })
    }
    pub fn partial(&self) -> Option<u64> {
        self.progress.partial()
    }
    pub fn progress(
        &mut self,
        socket: &trames_vfs::SocketOperation,
        memory: &mut impl CpuMemory,
        retained: bool,
        project_credentials: impl Fn([u32; 3]) -> [u32; 3],
        send: impl FnMut(&[u8], u32, Option<&[u8]>) -> Result<usize>,
    ) -> Result<u64> {
        if let Some(mut pending) = self.pending.take() {
            let mut output = crate::copy_replay::Writer::new(memory, &mut pending.copies);
            let result = self.progress_body(
                socket,
                &mut output,
                retained,
                project_credentials,
                send,
                &mut pending.packet,
            );
            if pending.copies.fault.is_none() {
                pending.packet = None;
                pending.copies = Default::default();
            }
            self.pending = Some(pending);
            return result;
        }
        self.progress_body(
            socket,
            memory,
            retained,
            project_credentials,
            send,
            &mut None,
        )
    }
    pub(crate) fn take_fault(&mut self) -> Option<trames_memory::PageFault> {
        self.pending.as_mut()?.copies.fault.take()
    }
    #[allow(clippy::too_many_arguments)]
    fn progress_body(
        &mut self,
        socket: &trames_vfs::SocketOperation,
        memory: &mut impl CpuMemory,
        retained: bool,
        project_credentials: impl Fn([u32; 3]) -> [u32; 3],
        mut send: impl FnMut(&[u8], u32, Option<&[u8]>) -> Result<usize>,
        packet: &mut Option<trames_net::Received>,
    ) -> Result<u64> {
        match &self.transfer {
            Transfer::Send { bytes, peer, info } => loop {
                let remaining = &bytes[self.progress.offset()..];
                let result = if let Some(info) = info {
                    let peer = peer
                        .as_deref()
                        .map(trames_net::decode_address)
                        .transpose()
                        .map_err(net)?;
                    socket
                        .send_datagram(remaining, self.progress.flags(), peer, *info)
                        .map_err(net)
                } else {
                    send(remaining, self.progress.flags(), peer.as_deref())
                };
                let sent = match result {
                    Ok(n) => n,
                    Err(e) => return self.progress.failed(NetError(e.0)).map_err(net),
                };
                if let Some(total) = self.progress.sent(sent, bytes.len(), retained, || {
                    socket.flags() & trames_vfs::O_NONBLOCK == 0 && socket.is_guest_tcp()
                }) {
                    return Ok(total);
                }
            },
            Transfer::Receive {
                buffer,
                address,
                message,
            } => {
                let request = self
                    .progress
                    .receive(socket.flags() & trames_vfs::O_NONBLOCK != 0);
                let offset = request.offset;
                if packet.is_none() {
                    *packet = Some(match socket.recv(buffer.size() - offset, request.flags) {
                        Ok(packet) => packet,
                        Err(e) => return self.progress.failed(e).map_err(net),
                    });
                }
                let received = packet.as_ref().unwrap();
                let record = trames_net::ReceiveRecord {
                    length: received.length,
                    copied: received.data.len(),
                    stream_minimum: received.stream_minimum,
                    error: received.ip.error.is_some(),
                    truncated: received.truncated,
                };
                buffer.write_at(memory, offset, &received.data)?;
                if let Some(output) = address {
                    output.write_bytes(
                        memory,
                        socket.received_address_bytes(received, &mut [0; 28]),
                    )?;
                }
                if let Some(output) = message {
                    if address.is_none() {
                        memory
                            .write(output.header + 8, &0u32.to_le_bytes())
                            .map_err(|_| Errno(14))?;
                    }
                    let ip = &received.ip;
                    let mut scratch = [0; trames_net::MAX_IP_CONTROL];
                    let capacity = output.capacity.min(scratch.len());
                    let (count, truncated) = trames_net::ReceiveControl {
                        ip,
                        credentials: received.credentials.map(&project_credentials),
                        hop: socket.ancillary_hop(),
                        packet_info: received.packet_info,
                    }
                    .encode(&mut scratch[..capacity]);
                    if count != 0 {
                        memory
                            .write(output.control, &scratch[..count])
                            .map_err(|_| Errno(14))?;
                    }
                    memory
                        .write(output.header + 40, &(count as u64).to_le_bytes())
                        .map_err(|_| Errno(14))?;
                    let flags = record.output_flags(&request, truncated);
                    memory
                        .write(output.header + 48, &flags.to_le_bytes())
                        .map_err(|_| Errno(14))?;
                }
                self.progress
                    .received(request, record, buffer.size(), retained)
                    .map_err(net)
            }
        }
    }
}
