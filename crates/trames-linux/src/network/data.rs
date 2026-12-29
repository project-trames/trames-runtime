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
            Self::Vectored(vectors) => vectors.parts.as_slice(),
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
enum StreamSource {
    Scalar(u64),
    Vector(Vec<(u64, usize)>),
}
fn gather_stream_chunk(
    source: &StreamSource,
    length: usize,
    memory: &impl CpuMemory,
    mut offset: usize,
    size: usize,
    scratch: &mut Vec<u8>,
) -> Result<usize> {
    Linux::io_scratch(scratch, size)?;
    let mut copied = 0;
    let mut index = match source {
        StreamSource::Scalar(_) => 0,
        StreamSource::Vector(parts) => parts.partition_point(|&(_, end)| end <= offset),
    };
    while copied < size {
        let (base, start, end) = match source {
            StreamSource::Scalar(addr) => (*addr, 0, length),
            StreamSource::Vector(parts) => (
                parts[index].0,
                if index == 0 { 0 } else { parts[index - 1].1 },
                parts[index].1,
            ),
        };
        index += 1;
        let count = (end - offset).min(size - copied);
        if count == 0 {
            continue;
        }
        let read = (|| {
            let addr = base.checked_add((offset - start) as u64).ok_or(Errno(14))?;
            let n = Linux::file_buffer_prefix(memory, addr, count, Access::Read)?;
            memory
                .read(addr, &mut scratch[copied..copied + n])
                .map_err(|_| Errno(14))?;
            Ok(n)
        })();
        match read {
            Ok(n) => {
                copied += n;
                offset += n;
                if n < count {
                    break;
                }
            }
            Err(_) if copied > 0 => break,
            Err(error) => return Err(error),
        }
    }
    if copied == 0 && size != 0 {
        Err(Errno(14))
    } else {
        Ok(copied)
    }
}
enum Transfer {
    Send {
        bytes: Vec<u8>,
        peer: Option<Vec<u8>>,
        info: Option<trames_net::DatagramControl>,
    },
    StreamSend {
        source: StreamSource,
        length: usize,
        scratch: Vec<u8>,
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
    pub fn raw(
        number: u32,
        a: [u64; 6],
        memory: &impl CpuMemory,
        flags: u32,
        blocking_stream: bool,
    ) -> Result<Self> {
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
        } else if blocking_stream && number == 64 && a[2] > crate::MAX_WRITE as u64 {
            let length = a[2].min(trames_vfs::Vfs::MAX_RW_COUNT) as usize;
            Linux::check(memory, a[1], crate::MAX_WRITE, Access::Read)?;
            Transfer::StreamSend {
                source: StreamSource::Scalar(a[1]),
                length,
                scratch: Vec::new(),
            }
        } else if blocking_stream && number == 66 {
            if a[2] > 1024 {
                return Err(Errno(22));
            }
            Linux::check(memory, a[1], a[2] as usize * 16, Access::Read)?;
            let limit = trames_vfs::Vfs::MAX_RW_COUNT;
            let mut parts = Linux::io_parts(a[2] as usize)?;
            let mut total = 0u64;
            for i in 0..a[2] {
                let (addr, len) = Linux::iovec_at(memory, a[1] + 16 * i)?;
                total = total
                    .checked_add(len)
                    .filter(|&n| n <= i64::MAX as u64)
                    .ok_or(Errno(22))?;
                parts.push((addr, total.min(limit) as usize));
            }
            let length = total.min(limit) as usize;
            if length > crate::MAX_WRITE {
                Transfer::StreamSend {
                    source: StreamSource::Vector(parts),
                    length,
                    scratch: Vec::new(),
                }
            } else {
                let mut bytes = Vec::new();
                Linux::writev_transport_mode(a, memory, &mut bytes, false, |_| Ok(0))?;
                Transfer::Send {
                    bytes,
                    peer: None,
                    info: None,
                }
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
                if receive {
                    Linux::check(memory, a[1], 56, Access::Write)?;
                }
                Linux::check(memory, a[1], 56, Access::Read)?;
                // Import one LP64 header per message. This keeps each
                // recvmmsg entry at one guest-memory borrow, like AF_UNIX.
                let header = memory.read_array::<56>(a[1]).map_err(|_| Errno(14))?;
                let word = |at| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
                let name = word(0);
                let name_size = u32::from_le_bytes(header[8..12].try_into().unwrap());
                let control = word(32);
                let control_size = word(40);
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
                    word(16),
                    word(24),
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
    /// Datagram preparation validates the entire iovec and never shortens
    /// the request. Use its captured size for sendmmsg short-write checks.
    pub(crate) fn datagram_length(&self) -> u64 {
        match &self.transfer {
            Transfer::Send { bytes, .. } => bytes.len() as u64,
            _ => unreachable!("only prepared datagram sends have a batch length"),
        }
    }
    pub fn progress(
        &mut self,
        socket: &trames_vfs::SocketOperation,
        memory: &mut impl CpuMemory,
        retained: bool,
        udp: Option<&mut trames_net::UdpSendBatch<'_>>,
        project_credentials: impl Fn([u32; 3]) -> [u32; 3],
        send: impl FnMut(&[u8], u32, Option<&[u8]>) -> Result<usize>,
    ) -> Result<u64> {
        if let Some(mut pending) = self.pending.take() {
            let mut output = crate::copy_replay::Writer::new(memory, &mut pending.copies);
            let result = self.progress_body(
                socket,
                &mut output,
                retained,
                udp,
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
            udp,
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
        mut udp: Option<&mut trames_net::UdpSendBatch<'_>>,
        project_credentials: impl Fn([u32; 3]) -> [u32; 3],
        mut send: impl FnMut(&[u8], u32, Option<&[u8]>) -> Result<usize>,
        packet: &mut Option<trames_net::Received>,
    ) -> Result<u64> {
        match &mut self.transfer {
            Transfer::Send { bytes, peer, info } => loop {
                let remaining = &bytes[self.progress.offset()..];
                let result = if let Some(batch) = udp.as_deref_mut() {
                    let peer = peer
                        .as_deref()
                        .map(trames_net::decode_address)
                        .transpose()
                        .map_err(net)?;
                    batch
                        .send(
                            remaining,
                            self.progress.flags(),
                            peer,
                            info.unwrap_or_default(),
                        )
                        .map_err(net)
                } else if let Some(info) = info {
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
            Transfer::StreamSend {
                source,
                length,
                scratch,
            } => loop {
                let offset = self.progress.offset();
                let chunk_len = (*length - offset).min(crate::MAX_WRITE);
                let gathered = match gather_stream_chunk(
                    source, *length, memory, offset, chunk_len, scratch,
                ) {
                    Ok(n) => n,
                    Err(e) => return self.progress.failed(NetError(e.0)).map_err(net),
                };
                let sent = match send(&scratch[..gathered], self.progress.flags(), None) {
                    Ok(n) => n,
                    Err(e) => return self.progress.failed(NetError(e.0)).map_err(net),
                };
                if let Some(total) = self.progress.sent(sent, *length, retained, || {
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
