// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux AArch64 socket ABI. Preflight every destination before host side
//! effects. Never pass guest structs, flags, descriptors or pointers to the OS.
use super::Linux;
use core::net::SocketAddr;
#[cfg(test)]
use trames_memory::Memory;
use trames_memory::{Access, CpuMemory};
#[cfg(test)]
use trames_net::encode_address;
use trames_net::{
    address_bytes, parse_timeout, socket_timestamp, timeout_bytes, NetError, MSG_TRUNC,
};
use trames_shared::prelude::*;
use trames_vfs::Errno;
type Result<T> = core::result::Result<T, Errno>;
pub(crate) mod data;
pub(crate) mod local;
pub(crate) mod unix;
mod xtables;
pub(super) fn control_number(number: u32) -> bool {
    matches!(number, 200..=205 | 208..=210 | 242)
}
pub(super) fn control_changes_source(number: u32, a: [u64; 6]) -> bool {
    matches!(number, 200 | 201 | 203 | 210)
        || number == 208 && !xtables::handles(number, a)
        || number == 209 && (a[1] as u32, a[2] as u32) == (1, 4)
}
/// Identical socket control ABI for owner and executing-worker dispatch.
pub(super) fn control(
    factory: &trames_vfs::DescriptorFactory,
    socket: &trames_vfs::SocketOperation,
    number: u32,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Option<Result<u64>> {
    if !control_number(number) {
        return None;
    }
    if xtables::handles(number, a) {
        return Some(xtables::control(factory, socket, number, a, memory));
    }
    Some((|| match number {
        200 | 203 => {
            let peer = address(memory, a[1], a[2])?;
            if number == 200 {
                factory.bind_socket(socket, &peer).map_err(net)?;
            } else {
                factory.connect_socket(socket, &peer).map_err(net)?;
            }
            Ok(0)
        }
        201 => {
            socket.listen(a[1] as u32).map_err(net)?;
            Ok(0)
        }
        202 | 242 => {
            let output = AddressOutput::prepare(memory, a[1], a[2], socket.address_size())?;
            let (fd, _) = factory.accept_socket_output(
                socket,
                if number == 242 { a[3] as u32 } else { 0 },
                |peer| match output {
                    Some(output) => output.write(memory, Some(peer)),
                    None => Ok(()),
                },
            )?;
            Ok(fd as u64)
        }
        204 | 205 => query_address(memory, a, socket.address_size(), || {
            if number == 204 {
                socket.local_bytes()
            } else {
                socket.peer_bytes()
            }
            .map_err(net)
        }),
        208 => {
            if a[1] as u32 == 1 && a[2] as u32 == 27 {
                socket.set_option_bytes(1, 27, &[]).map_err(net)?;
                return Ok(0);
            }
            if a[1] as u32 == 1 && a[2] as u32 == 26 {
                if socket.is_stream()
                    && !factory
                        .local_credentials()
                        .has_ns_cap(socket.user_namespace(), trames_vfs::capabilities::NET_ADMIN)
                {
                    return Err(Errno(1));
                }
                if a[4] as u32 != 16 {
                    return Err(Errno(22));
                }
                let fprog = memory.read_array::<16>(a[3]).map_err(|_| Errno(14))?;
                let len = u16::from_le_bytes([fprog[0], fprog[1]]) as usize;
                if len == 0 || len > 4096 {
                    return Err(Errno(22));
                }
                let pointer = u64::from_le_bytes(fprog[8..16].try_into().unwrap());
                let mut bytes = vec![0; len * 8];
                memory.read(pointer, &mut bytes).map_err(|_| Errno(14))?;
                socket.attach_filter(&bytes).map_err(net)?;
                return Ok(0);
            }
            if a[1] == 1 && matches!(a[2], 20 | 21 | 66 | 67) {
                let timeout = timeout_option(memory, a)?;
                socket.set_io_timeout(matches!(a[2], 20 | 66), timeout);
                return Ok(0);
            }
            write_option(memory, a, |value| {
                if (a[1], a[2]) == (1, 25) {
                    let can_rebind = factory
                        .local_credentials()
                        .has_ns_cap(socket.user_namespace(), trames_vfs::capabilities::NET_RAW);
                    return socket.set_bound_device(value, can_rebind).map_err(net);
                }
                if a[1] as u32 == 1 && a[2] as u32 == 36 {
                    let credentials = factory.local_credentials();
                    if !credentials
                        .has_ns_cap(socket.user_namespace(), trames_vfs::capabilities::NET_ADMIN)
                        && !credentials
                            .has_ns_cap(socket.user_namespace(), trames_vfs::capabilities::NET_RAW)
                    {
                        return Err(Errno(1));
                    }
                }
                if a[1] as u32 == 1
                    && matches!(a[2] as u32, 32 | 33)
                    && !factory
                        .local_credentials()
                        .has_cap(trames_vfs::capabilities::NET_ADMIN)
                {
                    return Err(Errno(1));
                }
                socket
                    .set_option_bytes(a[1] as u32, a[2] as u32, value)
                    .map_err(net)
            })
        }
        209 => {
            let option = (a[1] as u32, a[2] as u32);
            if matches!(option, (0, 41 | 48) | (41, 48)) {
                // Linux takes the maximum source count from the filter
                // header. Return the actual count even for a partial list.
                let size = if option.1 == 41 { 16 } else { 144 };
                Linux::check(memory, a[4], 4, Access::Write)?;
                if (u32_at(memory, a[4])? as i32) < size as i32 {
                    return Err(Errno(22));
                }
                let mut query = [0; 144];
                memory
                    .read(a[3], &mut query[..size])
                    .map_err(|_| Errno(14))?;
                let result = socket
                    .multicast_filter(option.0, option.1, &query[..size])
                    .map_err(net)?;
                Linux::check(memory, a[3], result.len(), Access::Write)?;
                memory.write(a[3], &result).map_err(|_| Errno(14))?;
                memory
                    .write(a[4], &(result.len() as u32).to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
            if matches!(option, (0, 66 | 67) | (41, 68 | 69)) {
                let family = if option.0 == 0 { 2 } else { 10 };
                let domain = socket.get_option(1, 39).map_err(net)?;
                if domain != family
                    && !(domain == 10 && family == 2 && socket.get_option(1, 3).map_err(net)? != 3)
                {
                    return Err(Errno(92));
                }
                let len = u32_at(memory, a[4])?;
                if !factory
                    .local_credentials()
                    .has_ns_cap(socket.user_namespace(), trames_vfs::capabilities::NET_ADMIN)
                {
                    return Err(Errno(1));
                }
                if len != 30 {
                    return Err(Errno(22));
                }
                let query = memory.read_array::<30>(a[3]).map_err(|_| Errno(14))?;
                let end = query[..28].iter().position(|&c| c == 0).unwrap_or(28);
                let name = core::str::from_utf8(&query[..end]).map_err(|_| Errno(2))?;
                trames_net::xt_revision(
                    family as u8,
                    name,
                    u32::from(query[29]),
                    option.1 % 2 == 1,
                )
                .map_err(net)?;
                memory
                    .write(a[4], &len.to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
            if (a[1], a[2]) == (58, 1) {
                return read_option(memory, a, || socket.icmp6_filter().map_err(net));
            }
            if (a[1], a[2]) == (263, 6) {
                let capacity = u32_at(memory, a[4])?;
                if capacity > i32::MAX as u32 {
                    return Err(Errno(22));
                }
                Linux::check(memory, a[4], 4, Access::Write)?;
                // Preflight both Linux layouts before taking the reset-on-read counters.
                // A concurrent PACKET_VERSION change selects the layout under the socket lock.
                let max = (capacity as usize).min(12);
                let writable = if max == 0 || Linux::check(memory, a[3], max, Access::Write).is_ok()
                {
                    max
                } else if max > 8 && Linux::check(memory, a[3], 8, Access::Write).is_ok() {
                    8
                } else {
                    0
                };
                let (bytes, n) = socket.take_packet_statistics(max, writable).map_err(net)?;
                if n != 0 {
                    memory.write(a[3], &bytes[..n]).map_err(|_| Errno(14))?;
                }
                memory
                    .write(a[4], &(n as u32).to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
            if (a[1], a[2]) == (263, 11) {
                if (u32_at(memory, a[4])? as i32) < 4 {
                    return Err(Errno(22));
                }
                let version = u32_at(memory, a[3])?;
                return read_option(memory, a, || {
                    socket
                        .packet_header_size(version)
                        .map(u32::to_le_bytes)
                        .map_err(net)
                });
            }
            if (a[1], a[2]) == (270, 9) {
                let capacity = u32_at(memory, a[4])? as i32;
                if capacity < 0 {
                    return Err(Errno(22));
                }
                let word = socket.netlink_memberships().map_err(net)?;
                Linux::check(memory, a[4], 4, Access::Write)?;
                if let Some(groups) = word.filter(|_| capacity >= 4) {
                    memory
                        .write(a[3], &groups.to_le_bytes())
                        .map_err(|_| Errno(14))?;
                }
                let size = if word.is_some() { 4u32 } else { 0 };
                memory
                    .write(a[4], &size.to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
            if (a[1], a[2]) == (1, 25) {
                let capacity = u32_at(memory, a[4])? as i32;
                let name = socket.bound_device_name().map_err(net)?;
                if capacity < 0 || !name.is_empty() && capacity < 16 {
                    return Err(Errno(22));
                }
                Linux::check(memory, a[4], 4, Access::Write)?;
                if !name.is_empty() {
                    memory.write(a[3], &name).map_err(|_| Errno(14))?;
                }
                memory
                    .write(a[4], &(name.len() as u32).to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
            if (a[1], a[2]) == (1, 13) {
                return read_option(memory, a, || socket.linger().map_err(net));
            }
            if option == (1, 47) && u32_at(memory, a[4])? >= 8 {
                return read_option(memory, a, || {
                    socket.max_pacing_rate().map(u64::to_le_bytes).map_err(net)
                });
            }
            if (a[1], a[2]) == (6, 11) {
                return read_option(memory, a, || socket.tcp_info().map_err(net));
            }
            if (a[1], a[2]) == (6, 13) {
                return read_option(memory, a, || socket.congestion_name().map_err(net));
            }
            if a[1] == 1 && matches!(a[2], 20 | 21 | 66 | 67) {
                return read_option(memory, a, || {
                    Ok(timeout_bytes(socket.io_timeout(matches!(a[2], 20 | 66))))
                });
            }
            read_option(memory, a, || {
                socket
                    .get_option(a[1] as u32, a[2] as u32)
                    .map(i32::to_le_bytes)
                    .map_err(net)
            })
        }
        210 => {
            socket.shutdown(a[1] as u32).map_err(net)?;
            Ok(0)
        }
        _ => unreachable!("socket control number"),
    })())
}

fn timeout_option(memory: &impl CpuMemory, a: [u64; 6]) -> Result<Option<core::time::Duration>> {
    if (a[4] as u32) < 16 || (a[4] as u32) > i32::MAX as u32 {
        return Err(Errno(22));
    }
    let bytes = memory.read_array::<16>(a[3]).map_err(|_| Errno(14))?;
    parse_timeout(bytes).map_err(net)
}

fn net(error: NetError) -> Errno {
    Errno(error.0)
}

#[cfg(test)]
fn push_control(out: &mut Vec<u8>, level: u32, kind: u32, payload: &[u8]) {
    let size = 16 + payload.len();
    let at = out.len();
    out.resize(at + ((size + 7) & !7), 0);
    out[at..at + 8].copy_from_slice(&(size as u64).to_le_bytes());
    out[at + 8..at + 12].copy_from_slice(&level.to_le_bytes());
    out[at + 12..at + 16].copy_from_slice(&kind.to_le_bytes());
    out[at + 16..at + size].copy_from_slice(payload);
}
fn u32_at(memory: &impl CpuMemory, address: u64) -> Result<u32> {
    let mut bytes = [0; 4];
    memory.read(address, &mut bytes).map_err(|_| Errno(14))?;
    Ok(u32::from_le_bytes(bytes))
}
fn u64_at(memory: &impl CpuMemory, address: u64) -> Result<u64> {
    memory.read_u64(address).map_err(|_| Errno(14))
}
pub(super) fn address(memory: &impl CpuMemory, pointer: u64, length: u64) -> Result<Vec<u8>> {
    if !(2..=128).contains(&length) {
        return Err(Errno(22));
    }
    Linux::check(memory, pointer, length as usize, Access::Read)?;
    let mut bytes = vec![0; length as usize];
    memory.read(pointer, &mut bytes).map_err(|_| Errno(14))?;
    Ok(bytes)
}
#[derive(Clone, Copy)]
pub(crate) struct AddressOutput {
    pointer: u64,
    length_pointer: u64,
    capacity: usize,
}
impl AddressOutput {
    pub(crate) fn prepare(
        memory: &impl CpuMemory,
        pointer: u64,
        length_pointer: u64,
        size: usize,
    ) -> Result<Option<Self>> {
        if pointer == 0 {
            return Ok(None);
        }
        Linux::check(memory, length_pointer, 4, Access::Write)?;
        let capacity = u32_at(memory, length_pointer)?;
        if capacity > i32::MAX as u32 {
            return Err(Errno(22));
        }
        Linux::check(
            memory,
            pointer,
            (capacity as usize).min(size),
            Access::Write,
        )?;
        Ok(Some(Self {
            pointer,
            length_pointer,
            capacity: capacity as usize,
        }))
    }
    fn write(self, memory: &mut impl CpuMemory, address: Option<SocketAddr>) -> Result<()> {
        let mut storage = [0; 28];
        let bytes = match address {
            Some(addr) => address_bytes(addr, &mut storage),
            None => &[],
        };
        self.write_bytes(memory, bytes)
    }
    pub(crate) fn write_bytes(self, memory: &mut impl CpuMemory, bytes: &[u8]) -> Result<()> {
        memory
            .write(self.pointer, &bytes[..bytes.len().min(self.capacity)])
            .map_err(|_| Errno(14))?;
        memory
            .write(self.length_pointer, &(bytes.len() as u32).to_le_bytes())
            .map_err(|_| Errno(14))
    }
}
fn query_address(
    memory: &mut impl CpuMemory,
    a: [u64; 6],
    size: usize,
    read: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<u64> {
    let output = AddressOutput::prepare(memory, a[1], a[2], size)?.ok_or(Errno(14))?;
    let address = read()?;
    output.write_bytes(memory, &address)?;
    Ok(0)
}
// Linux SOL_IP accepts a byte or an int for these scalar header options.
// Each value these options return fits in one byte (including the receive flags).
fn ipv4_header_option(a: [u64; 6]) -> bool {
    a[1] as u32 == 0 && matches!(a[2] as u32, 1 | 2 | 8 | 10 | 12 | 13 | 33 | 34 | 49)
}
fn read_option<const N: usize>(
    memory: &mut impl CpuMemory,
    a: [u64; 6],
    read: impl FnOnce() -> Result<[u8; N]>,
) -> Result<u64> {
    Linux::check(memory, a[4], 4, Access::Write)?;
    let capacity = u32_at(memory, a[4])?;
    if capacity > i32::MAX as u32 {
        return Err(Errno(22));
    }
    let count = if N == 4 && (1..4).contains(&capacity) && ipv4_header_option(a) {
        1
    } else {
        (capacity as usize).min(N)
    };
    Linux::check(memory, a[3], count, Access::Write)?;
    let value = read()?;
    memory.write(a[3], &value[..count]).map_err(|_| Errno(14))?;
    memory
        .write(a[4], &(count as u32).to_le_bytes())
        .map_err(|_| Errno(14))?;
    Ok(0)
}
fn write_option(
    memory: &impl CpuMemory,
    a: [u64; 6],
    write: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<u64> {
    if (a[1], a[2]) == (1, 25) {
        let length = a[4] as u32 as i32;
        if length < 0 {
            return Err(Errno(22));
        }
        let mut name = [0; 16];
        let count = (length as usize).min(name.len() - 1);
        if count != 0 {
            memory
                .read(a[3], &mut name[..count])
                .map_err(|_| Errno(14))?;
        }
        write(&name[..count])?;
        return Ok(0);
    }
    if (a[1], a[2]) == (6, 13) {
        let len = a[4] as u32 as i32;
        if len <= 0 {
            return Err(Errno(22));
        }
        let mut name = [0; 16];
        let count = (len as usize).min(name.len());
        memory
            .read(a[3], &mut name[..count])
            .map_err(|_| Errno(14))?;
        write(&name[..count])?;
        return Ok(0);
    }
    if ipv4_header_option(a) {
        let size = a[4] as u32 as i32;
        let value = match size {
            ..0 => return Err(Errno(22)),
            0 => 0,
            1..=3 => u32::from(memory.read_array::<1>(a[3]).map_err(|_| Errno(14))?[0]),
            _ => u32_at(memory, a[3])?,
        };
        write(&value.to_le_bytes())?;
        return Ok(0);
    }
    if a[4] < 4 || a[4] > 65536 {
        return Err(Errno(22));
    }
    Linux::check(memory, a[3], a[4] as usize, Access::Read)?;
    // Ordinary scalar options do not need a temporary heap allocation.
    let mut small = [0; 64];
    let mut large;
    let bytes = if a[4] <= 64 {
        &mut small[..a[4] as usize]
    } else {
        large = vec![0; a[4] as usize];
        &mut large
    };
    memory.read(a[3], bytes).map_err(|_| Errno(14))?;
    write(bytes)?;
    Ok(0)
}
/// Restricted before any guest or host effects. Stateful native controls use
/// the original shared transport; namespace-dependent operations retain owner authority.
pub(crate) fn direct_control(
    control: &trames_net::DirectControl,
    number: u32,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Result<u64> {
    match number {
        204 | 205 => {
            let output = AddressOutput::prepare(memory, a[1], a[2], control.address_size())?
                .ok_or(Errno(14))?;
            let addr = control.address(number == 205).map_err(net)?;
            output.write(memory, Some(addr))?;
            Ok(0)
        }
        208 => write_option(memory, a, |value| {
            control
                .set_option_bytes(a[1] as u32, a[2] as u32, value)
                .map_err(net)
        }),
        209 if (a[1], a[2]) == (1, 13) => read_option(memory, a, || control.linger().map_err(net)),
        209 if (a[1], a[2]) == (6, 11) => {
            read_option(memory, a, || control.tcp_info().map_err(net))
        }
        209 => read_option(memory, a, || {
            control
                .get_option(a[1] as u32, a[2] as u32)
                .map(i32::to_le_bytes)
                .map_err(net)
        }),
        210 => control.shutdown(a[1] as u32).map(|()| 0).map_err(net),
        _ => unreachable!("restricted control admission"),
    }
}
#[derive(Clone)]
struct Vectors {
    parts: smallvec::SmallVec<[(u64, usize); 1]>,
    size: usize,
}
impl Vectors {
    fn prepare_stream(
        memory: &impl CpuMemory,
        pointer: u64,
        count: u64,
        access: Access,
    ) -> Result<Self> {
        Self::prepare_prefix(
            memory,
            pointer,
            count,
            access,
            true,
            trames_net::MAX_TRANSFER,
        )
    }
    fn prepare_unix_packet(
        memory: &impl CpuMemory,
        pointer: u64,
        count: u64,
        access: Access,
        limit: usize,
    ) -> Result<Self> {
        Self::prepare_prefix(
            memory,
            pointer,
            count,
            access,
            matches!(access, Access::Write),
            limit,
        )
    }
    fn prepare_prefix(
        memory: &impl CpuMemory,
        pointer: u64,
        count: u64,
        access: Access,
        short: bool,
        limit: usize,
    ) -> Result<Self> {
        if count > 1024 {
            return Err(Errno(90));
        }
        Linux::check(memory, pointer, count as usize * 16, Access::Read)?;
        let mut parts = smallvec::SmallVec::new();
        parts
            .try_reserve_exact(count as usize)
            .map_err(|_| Errno(12))?;
        let mut size = 0usize;
        let mut requested = 0u64;
        for i in 0..count {
            let vector = memory
                .read_array::<16>(pointer + i * 16)
                .map_err(|_| Errno(14))?;
            let base = u64::from_le_bytes(vector[..8].try_into().unwrap());
            let length = u64::from_le_bytes(vector[8..].try_into().unwrap());
            // Keep the Linux signed-iovec total valid even when only a short
            // transport prefix will be copied from a large receive capacity.
            requested = requested
                .checked_add(length)
                .filter(|&n| n <= i64::MAX as u64)
                .ok_or(Errno(22))?;
            // Stream sends and receives can complete one transport prefix.
            // Datagram sends must preserve the entire message or fail.
            let room = (limit - size) as u64;
            let length = if short {
                length.min(room)
            } else if length > room {
                return Err(Errno(90));
            } else {
                length
            };
            Linux::check(memory, base, length as usize, access)?;
            size += length as usize;
            parts.push((base, length as usize));
        }
        Ok(Self { parts, size })
    }
    fn read(&self, memory: &impl CpuMemory) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        Linux::gather_parts(memory, &self.parts, self.size, &mut bytes)?;
        Ok(bytes)
    }
    fn write(&self, memory: &mut impl CpuMemory, bytes: &[u8]) -> Result<()> {
        let mut offset = 0;
        for &(pointer, size) in &self.parts {
            let take = size.min(bytes.len() - offset);
            memory
                .write(pointer, &bytes[offset..offset + take])
                .map_err(|_| Errno(14))?;
            offset += take;
            if offset == bytes.len() {
                break;
            }
        }
        Ok(())
    }
}
impl Linux {
    pub(crate) fn network_ioctl(
        vfs: &mut trames_vfs::Vfs,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        let request = a[1] as u32;
        if vfs.local_socket(a[0] as u32)?.is_none() {
            let socket = vfs.socket_fd(a[0] as u32)?;
            if request == 0x8905 {
                let marked = socket.at_mark().map_err(net)?;
                memory
                    .write_array(a[2], i32::from(marked).to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
            if matches!(request, 0x8906 | 0x8907 | 0x80108906 | 0x80108907) {
                let ns = socket.last_packet_ns().map_err(net)?;
                memory
                    .write_array(a[2], socket_timestamp(ns, request & 1 != 0))
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
        }
        if request != 0x5421 {
            if request == 0x8912 {
                // SIOCGIFCONF: AArch64 ifconf and two IPv4 ifreq entries.
                let header = memory.read_array::<16>(a[2]).map_err(|_| Errno(14))?;
                let capacity = i32::from_le_bytes(header[..4].try_into().unwrap()).max(0) as usize;
                let pointer = u64::from_le_bytes(header[8..16].try_into().unwrap());
                let devices = vfs.network_devices();
                let interfaces: Vec<_> = devices
                    .iter()
                    .flat_map(|d| {
                        d.addresses.iter().filter_map(move |a| {
                            if let core::net::IpAddr::V4(ip) = a.ip {
                                Some((d.name.as_slice(), ip))
                            } else {
                                None
                            }
                        })
                    })
                    .collect();
                let size = if pointer == 0 {
                    interfaces.len() * 40
                } else {
                    (capacity / 40).min(interfaces.len()) * 40
                };
                if pointer != 0 {
                    let mut entries = vec![0; size];
                    for (i, (name, ip)) in interfaces.into_iter().take(size / 40).enumerate() {
                        let e = &mut entries[i * 40..(i + 1) * 40];
                        e[..name.len()].copy_from_slice(name);
                        e[16..32].copy_from_slice(address_bytes(
                            SocketAddr::new(ip.into(), 0),
                            &mut [0; 28],
                        ));
                    }
                    crate::time_read::copy_bytes(memory, pointer, &entries)?;
                }
                memory
                    .write_array(a[2], (size as u32).to_le_bytes())
                    .map_err(|_| Errno(14))?;
                return Ok(0);
            }
            if !matches!(
                request,
                0x8910
                    | 0x8913
                    | 0x8914
                    | 0x8915
                    | 0x8916
                    | 0x891b
                    | 0x891c
                    | 0x8922
                    | 0x8923
                    | 0x8921
                    | 0x8933
                    | 0x8946
                    | 0x8942
                    | 0x8943
                    | 0x8927
            ) {
                return Err(Errno(25));
            }
            let mut entry = [0; 40];
            memory.read(a[2], &mut entry).map_err(|_| Errno(14))?;
            if matches!(request, 0x8942 | 0x8943) {
                let name = entry[..15].split(|&c| c == 0 || c == b':').next().unwrap();
                if request == 0x8943 {
                    let length = i32::from_le_bytes(entry[16..20].try_into().unwrap());
                    vfs.set_network_tx_queue_len(name, length)?;
                } else {
                    let device = vfs
                        .network_devices()
                        .into_iter()
                        .find(|d| d.name == name)
                        .ok_or(Errno(19))?;
                    entry[16..20].copy_from_slice(&device.tx_queue_len.to_le_bytes());
                    crate::time_read::copy_bytes(memory, a[2], &entry)?;
                }
                return Ok(0);
            }
            let devices = vfs.network_devices();
            let device = if request == 0x8910 {
                let index = u32::from_le_bytes(entry[16..20].try_into().unwrap());
                devices.iter().find(|d| d.index == index)
            } else {
                let end = entry[..16].iter().position(|b| *b == 0).unwrap_or(16);
                devices.iter().find(|d| d.name == entry[..end])
            }
            .ok_or(Errno(19))?;
            let loopback = device.kind == trames_net::DeviceKind::Loopback;
            match request {
                0x8916 | 0x891c => {
                    if u16::from_le_bytes(entry[16..18].try_into().unwrap()) != 2 {
                        return Err(Errno(22));
                    }
                    let ip =
                        core::net::Ipv4Addr::from(<[u8; 4]>::try_from(&entry[20..24]).unwrap());
                    if request == 0x8916 {
                        vfs.set_network_device_ipv4(device.index, Some(ip), None)?;
                    } else {
                        let mask = u32::from(ip);
                        let prefix = mask.leading_ones();
                        if mask != u32::MAX.checked_shl(32 - prefix).unwrap_or(0) {
                            return Err(Errno(22));
                        }
                        vfs.set_network_device_ipv4(device.index, None, Some(prefix as u8))?;
                    }
                    return Ok(0);
                }
                0x8914 => {
                    let flags = u16::from_le_bytes(entry[16..18].try_into().unwrap());
                    // netd preserves IFF_NOARP when raising the guest IP-only
                    // uplink. Accept the link's existing intrinsic flag.
                    let noarp = match device.kind {
                        trames_net::DeviceKind::Direct => 0x80,
                        trames_net::DeviceKind::Tun => 0x90,
                        _ => 0,
                    };
                    if flags & !(1 | 2 | 8 | 0x40 | noarp | 0x1000) != 0 {
                        return Err(Errno(95));
                    }
                    vfs.set_network_device_up(device.index, flags & 1 != 0)?;
                    return Ok(0);
                }
                0x8946 => {
                    let pointer = u64::from_le_bytes(entry[16..24].try_into().unwrap());
                    let command = u32_at(memory, pointer)?;
                    if command != 0x41 {
                        return Err(Errno(95));
                    }
                    // ETHTOOL_GET_TS_INFO. Guest links expose no PHC or
                    // SO_TIMESTAMPING hardware/software configuration modes.
                    let mut info = [0; 44];
                    info[..4].copy_from_slice(&command.to_le_bytes());
                    info[8..12].copy_from_slice(&(-1i32).to_le_bytes());
                    crate::time_read::copy_bytes(memory, pointer, &info)?;
                    return Ok(0);
                }
                0x8927 => {
                    entry[16..32].fill(0);
                    entry[16..18].copy_from_slice(
                        &(if loopback {
                            772u16
                        } else if matches!(
                            device.kind,
                            trames_net::DeviceKind::Direct | trames_net::DeviceKind::Tun
                        ) {
                            65534
                        } else {
                            1
                        })
                        .to_le_bytes(),
                    );
                    entry[18..24].copy_from_slice(&device.mac);
                }
                0x8910 => {
                    entry[..16].fill(0);
                    entry[..device.name.len()].copy_from_slice(&device.name);
                }
                0x8913 => {
                    let flags: u16 = if loopback {
                        8 | if device.up { 0x41 } else { 0 }
                    } else if device.kind == trames_net::DeviceKind::Tun {
                        0x1090
                            | u16::from(device.up)
                            | if vfs.network_carrier(device) { 0x40 } else { 0 }
                    } else if device.kind == trames_net::DeviceKind::Direct {
                        0x80 | if device.up { 0x41 } else { 0 }
                    } else {
                        0x1002
                            | u16::from(device.up)
                            | if vfs.network_carrier(device) { 0x40 } else { 0 }
                    };
                    entry[16..18].copy_from_slice(&flags.to_le_bytes());
                }
                0x8915 | 0x891b => {
                    let address = device
                        .addresses
                        .iter()
                        .find(|a| a.ip.is_ipv4())
                        .ok_or(Errno(99))?;
                    let ip = if request == 0x891b {
                        core::net::IpAddr::V4(core::net::Ipv4Addr::from(
                            u32::MAX
                                .checked_shl(32 - u32::from(address.prefix))
                                .unwrap_or(0),
                        ))
                    } else {
                        address.ip
                    };
                    entry[16..32]
                        .copy_from_slice(address_bytes(SocketAddr::new(ip, 0), &mut [0; 28]));
                }
                0x8922 => {
                    let mtu = u32::from_le_bytes(entry[16..20].try_into().unwrap());
                    vfs.configure_network_device(device.index, None, None, Some(mtu))?;
                    return Ok(0);
                }
                0x8923 => {
                    let name = entry[16..32].split(|b| *b == 0).next().unwrap();
                    vfs.configure_network_device(device.index, Some(name), None, None)?;
                    return Ok(0);
                }
                0x8921 => entry[16..20].copy_from_slice(&device.mtu.to_le_bytes()),
                0x8933 => entry[16..20].copy_from_slice(&device.index.to_le_bytes()),
                _ => unreachable!(),
            }
            crate::time_read::copy_bytes(memory, a[2], &entry)?;
            return Ok(0);
        }
        let enabled = u32_at(memory, a[2])? != 0;
        vfs.set_nonblocking(a[0] as u32, enabled)?;
        Ok(0)
    }
    pub fn resume_connect(&self, fd: u32) -> Result<bool> {
        self.vfs.socket_fd(fd)?.resume_connect().map_err(net)
    }
    pub(super) fn network_syscall(
        &mut self,
        number: u64,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        Self::network_vfs(&mut self.vfs, number, a, memory)
    }
    pub(crate) fn network_vfs(
        vfs: &mut trames_vfs::Vfs,
        number: u64,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        if number == 198 {
            return Ok(vfs.socket(a[0] as u32, a[1] as u32, a[2] as u32)? as u64);
        }
        if number == 199 {
            return crate::descriptor_create::pair(&vfs.descriptor_factory(), 199, a, memory);
        }
        if let Some(socket) = vfs.local_socket(a[0] as u32)? {
            return Self::local_network_vfs(vfs, &socket, number, a, memory);
        }
        let socket = vfs.socket_operation(a[0] as u32)?;
        // Non-netlink sends may install DNS or change the selected transport.
        if control_changes_source(number as u32, a)
            || matches!(number, 206 | 211) && socket.address_size() != 12
        {
            socket.with_socket_changes(|| Self::network_socket(vfs, &socket, number, a, memory))
        } else {
            Self::network_socket(vfs, &socket, number, a, memory)
        }
    }
    fn network_socket(
        vfs: &mut trames_vfs::Vfs,
        socket: &trames_vfs::SocketOperation,
        number: u64,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        if control_number(number as u32) {
            return control(&vfs.descriptor_factory(), socket, number as u32, a, memory)
                .expect("socket control ABI");
        }
        data::Prepared::new(
            number as u32,
            a,
            memory,
            socket.address_size(),
            socket.datagram_limit(),
        )?
        .progress(
            socket,
            memory,
            false,
            |credentials| {
                vfs.descriptor_factory()
                    .project_socket_credentials(credentials)
            },
            |bytes, flags, peer| vfs.socket_send_bytes(socket, bytes, flags, peer),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;
    use trames_memory::{Permissions, PAGE_SIZE};
    use trames_shared::io::Write;
    use trames_vfs::NetworkMode;
    #[test]
    fn worker_so_error_fault_does_not_consume_the_original_pending_failure() {
        use core::{net::Ipv4Addr, time::Duration};
        use std::net::TcpListener;
        use trames_shared::time::Instant;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let mut v = trames_vfs::Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1 | trames_vfs::O_NONBLOCK, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert_eq!(socket.connect(address), Err(NetError(115)));
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(socket.connect_complete(), Ok(false)) {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let direct = crate::DirectSyscalls::default().with_network(v.direct_network());
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &4u32.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke_socket_control(209, [fd as u64, 1, 4, u64::MAX, 0x1000, 0], &mut memory),
            Some(Err(Errno(14)))
        );
        assert_eq!(
            direct.invoke_socket_control(209, [fd as u64, 1, 4, 0x1008, 0x1000, 0], &mut memory),
            Some(Ok(0))
        );
        assert_eq!(
            memory.read_array::<4>(0x1008).unwrap(),
            111i32.to_le_bytes()
        );
        assert_eq!(socket.get_option(1, 4), Ok(0));
        assert_eq!(socket.connect_complete(), Err(NetError(111)));
        assert!(v.direct_tcp_fd(fd).is_none());
    }
    #[test]
    fn guest_udp_offload_uses_linux_control_widths_and_preserves_peeks() {
        let mut linux = Linux::new(0x10000);
        let fabric = trames_net::Fabric::new().unwrap();
        linux
            .vfs
            .configure_virtual_network(&fabric, 2, NetworkMode::Full)
            .unwrap();
        let fd = linux.vfs.socket(2, 2 | trames_vfs::O_NONBLOCK, 0).unwrap();
        let socket = linux.vfs.socket_fd(fd).unwrap();
        let local = "127.0.0.1:35201".parse().unwrap();
        socket.bind(local).unwrap();
        socket.connect(local).unwrap();
        let fd = fd as u64;
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for (option, value) in [(103, 5u32), (104, 1)] {
            m.write(0x1100, &value.to_le_bytes()).unwrap();
            linux
                .network_syscall(208, [fd, 17, option, 0x1100, 4, 0], &mut m)
                .unwrap();
            m.write(0x1110, &4u32.to_le_bytes()).unwrap();
            linux
                .network_syscall(209, [fd, 17, option, 0x1120, 0x1110, 0], &mut m)
                .unwrap();
            assert_eq!(u32_at(&m, 0x1120), Ok(value));
        }
        for (offset, value) in [(16, 0x1200u64), (24, 1), (32, 0x1400), (40, 24)] {
            m.write(0x1000 + offset, &value.to_le_bytes()).unwrap();
        }
        m.write(0x1200, &0x1300u64.to_le_bytes()).unwrap();
        m.write(0x1208, &11u64.to_le_bytes()).unwrap();
        m.write(0x1300, b"abcdefghijk").unwrap();
        let mut control = Vec::new();
        push_control(&mut control, 17, 103, &4u16.to_le_bytes());
        m.write(0x1400, &control).unwrap();
        let args = [fd, 0x1000, 0, 0, 0, 0];
        m.write(0x1400, &20u64.to_le_bytes()).unwrap();
        assert_eq!(linux.network_syscall(211, args, &mut m), Err(Errno(22)));
        m.write(0x1400, &18u64.to_le_bytes()).unwrap();
        assert_eq!(linux.network_syscall(211, args, &mut m), Ok(11));
        for (flags, capacity) in [(2, 16u64), (0, 24)] {
            m.write(0x1028, &capacity.to_le_bytes()).unwrap();
            m.write(0x1300, &[0; 11]).unwrap();
            assert_eq!(
                linux.network_syscall(212, [fd, 0x1000, flags, 0, 0, 0], &mut m),
                Ok(11)
            );
            assert_eq!(&m.read_array::<11>(0x1300).unwrap(), b"abcdefghijk");
            assert_eq!(m.read_u64(0x1028).unwrap(), capacity);
            assert_eq!(
                u32_at(&m, 0x1030).unwrap() & 8,
                if flags == 2 { 8 } else { 0 }
            );
        }
        assert_eq!(m.read_u64(0x1400).unwrap(), 20);
        assert_eq!(u32_at(&m, 0x1408), Ok(17));
        assert_eq!(u32_at(&m, 0x140c), Ok(104));
        assert_eq!(u32_at(&m, 0x1410), Ok(4));
        assert_eq!(socket.get_option(17, 103), Ok(5));
        assert_eq!(linux.network_syscall(212, args, &mut m), Err(Errno(11)));
    }
    #[test]
    fn guest_tcp_congestion_selects_bbr_and_preserves_the_previous_choice_on_error() {
        let mut v = trames_vfs::Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        v.unshare_net().unwrap();
        let fd = v.socket(2, 1, 0).unwrap() as u64;
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for (name, result) in [(&b"bbr"[..], Ok(0)), (b"bbr3", Err(Errno(2)))] {
            m.write(0x1000, name).unwrap();
            assert_eq!(
                Linux::network_vfs(
                    &mut v,
                    208,
                    [fd, 6, 13, 0x1000, name.len() as u64, 0],
                    &mut m
                ),
                result
            );
            m.write(0x1010, &24u32.to_le_bytes()).unwrap();
            Linux::network_vfs(&mut v, 209, [fd, 6, 13, 0x1020, 0x1010, 0], &mut m).unwrap();
            assert_eq!(u32_at(&m, 0x1010), Ok(16));
            assert_eq!(
                &m.read_array::<16>(0x1020).unwrap(),
                b"bbr\0\0\0\0\0\0\0\0\0\0\0\0\0"
            );
        }
    }
    #[test]
    fn guest_pacing_rate_uses_the_callers_option_width() {
        let mut v = trames_vfs::Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        v.unshare_net().unwrap();
        let fd = v.socket(2, 1, 0).unwrap() as u64;
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for (width, value, expected) in [
            (8, 1u64 << 38, 1u64 << 38),
            (4, 42, 42),
            (4, u32::MAX as u64, u64::MAX),
        ] {
            m.write(0x1000, &value.to_le_bytes()).unwrap();
            Linux::network_vfs(&mut v, 208, [fd, 1, 47, 0x1000, width, 0], &mut m).unwrap();
            for n in [4u32, 8] {
                m.write(0x1010, &n.to_le_bytes()).unwrap();
                Linux::network_vfs(&mut v, 209, [fd, 1, 47, 0x1020, 0x1010, 0], &mut m).unwrap();
                assert_eq!(u32_at(&m, 0x1010), Ok(n));
                if n == 4 {
                    assert_eq!(u32_at(&m, 0x1020), Ok(expected.min(u32::MAX as u64) as u32));
                } else {
                    assert_eq!(m.read_array::<8>(0x1020).unwrap(), expected.to_le_bytes());
                }
            }
        }
    }
    #[test]
    fn netlink_force_buffer_keeps_the_authorized_option_number() {
        let mut v = trames_vfs::Vfs::default();
        let fd = v.socket(16, 3, 0).unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let value = 16i32 << 20;
        memory.write(0x1000, &value.to_le_bytes()).unwrap();
        for option in [7u64, 8] {
            for name in [option, option + 25] {
                let set = [fd as u64, 1, name, 0x1000, 4, 0];
                Linux::network_vfs(&mut v, 208, set, &mut memory).unwrap();
                memory.write(0x1010, &4u32.to_le_bytes()).unwrap();
                Linux::network_vfs(
                    &mut v,
                    209,
                    [fd as u64, 1, option, 0x1020, 0x1010, 0],
                    &mut memory,
                )
                .unwrap();
                let actual = u32_at(&memory, 0x1020).unwrap();
                if name == option {
                    assert!(actual < value as u32);
                } else {
                    assert_eq!(actual, 2 * value as u32);
                }
            }
        }
        v.credentials = trames_vfs::Credentials::user(1000, 1000);
        for name in [32, 33] {
            let set = [fd as u64, 1, name, 0x1000, 4, 0];
            assert_eq!(
                Linux::network_vfs(&mut v, 208, set, &mut memory),
                Err(Errno(1))
            );
            let get = [fd as u64, 1, name - 25, 0x1020, 0x1010, 0];
            Linux::network_vfs(&mut v, 209, get, &mut memory).unwrap();
            assert_eq!(u32_at(&memory, 0x1020).unwrap(), 2 * value as u32);
        }
    }
    #[test]
    fn ipv4_scalar_options_touch_only_the_abi_value() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1fff, &[0xc3]).unwrap();
        for option in [1, 2, 8, 10, 12, 13] {
            for width in [1, 2, 3] {
                let args = [0, 0, option, 0x1fff, width, 0];
                write_option(&memory, args, |value| {
                    assert_eq!(value, 0xc3u32.to_le_bytes());
                    Ok(())
                })
                .unwrap();
                memory.write(0x1000, &(width as u32).to_le_bytes()).unwrap();
                read_option(&mut memory, [0, 0, option, 0x1fff, 0x1000, 0], || {
                    Ok(0xc3u32.to_le_bytes())
                })
                .unwrap();
                assert_eq!(u32_at(&memory, 0x1000).unwrap(), 1);
            }
        }
        write_option(&memory, [0, 0, 1, u64::MAX, 0, 0], |value| {
            assert_eq!(value, [0; 4]);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            write_option(&memory, [0, 41, 67, 0x1fff, 3, 0], |_| Ok(())),
            Err(Errno(22))
        );
    }

    #[test]
    fn direct_and_owner_controls_share_copyout_and_option_error_order() {
        let cases: [(u32, [u64; 6]); 17] = [
            (208, [3, 6, 1, 0x1100, 4, 0]),
            (208, [3, 6, 1, 0x9000, 4, 0]),
            (208, [3, 6, 1, 0x1100, 3, 0]),
            (208, [3, 6, 1, 0x1100, 65537, 0]),
            (209, [3, 6, 1, 0x1110, 0x1000, 0]),
            (209, [3, 6, 1, 0x9000, 0x1000, 0]),
            (209, [3, 1, 3, 0x1110, 0x9000, 0]),
            (204, [3, 0x1300, 0x1200, 0, 0, 0]),
            (204, [3, 0, 0x1200, 0, 0, 0]),
            (205, [3, 0x1300, 0x1200, 0, 0, 0]),
            (208, [3, 1, 9, 0x1100, 4, 0]),
            (209, [3, 1, 9, 0x1110, 0x1000, 0]),
            (209, [3, 1, 4, 0x1110, 0x1000, 0]),
            (209, [3, 1, 4, 0x9000, 0x1000, 0]),
            (209, [3, 1, 30, 0x1110, 0x1000, 0]),
            (210, [3, 3, 0, 0, 0, 0]),
            (210, [3, 1, 0, 0, 0, 0]),
        ];
        for (number, args) in cases {
            let mut results = Vec::new();
            for worker in [false, true] {
                let mut linux = Linux::new(0x10000);
                linux.vfs.configure_network(NetworkMode::Loopback).unwrap();
                assert_eq!(linux.vfs.socket(2, 1, 0).unwrap(), 3);
                let mut memory = Memory::default();
                memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
                memory.write_array(0x1000, 4u32.to_le_bytes()).unwrap();
                memory.write_array(0x1100, 1i32.to_le_bytes()).unwrap();
                memory.write_array(0x1200, 16u32.to_le_bytes()).unwrap();
                let value = if worker {
                    let direct =
                        crate::DirectSyscalls::default().with_network(linux.vfs.direct_network());
                    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
                    let value = direct
                        .invoke_socket_control(number, args, &mut view)
                        .unwrap();
                    drop(view);
                    memory.publish_joined().unwrap();
                    assert_eq!(direct.socket_completed(), 1);
                    value
                } else {
                    Linux::network_vfs(&mut linux.vfs, number as u64, args, &mut memory)
                };
                results.push((
                    value,
                    memory.read_array::<4096>(0x1000).unwrap(),
                    linux.vfs.socket_fd(3).unwrap().get_option(6, 1),
                ));
            }
            assert_eq!(results[0], results[1], "control {number} {args:?}");
        }
    }
    #[test]
    fn explicit_dns_send_retires_native_control_publication() {
        let mut linux = Linux::new(0x10000);
        linux.vfs.configure_network(NetworkMode::Full).unwrap();
        let fd = linux.vfs.socket(2, 1, 0).unwrap();
        let direct = crate::DirectSyscalls::default().with_network(linux.vfs.direct_network());
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write(0x1000, &encode_address("127.0.0.53:53".parse().unwrap()))
            .unwrap();
        assert!(direct
            .invoke_socket_control(204, [fd as u64, 0, 0, 0, 0, 0], &mut memory)
            .is_some());
        assert_eq!(
            Linux::network_vfs(
                &mut linux.vfs,
                206,
                [fd as u64, 0, 0, 0, 0x1000, 16],
                &mut memory
            ),
            Ok(0)
        );
        assert_eq!(
            direct.invoke_socket_control(204, [fd as u64, 0, 0, 0, 0, 0], &mut memory),
            None
        );
    }
    #[test]
    fn unsupported_socket_options_defer_before_memory_or_native_effects() {
        let mut v = trames_vfs::Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let direct = crate::DirectSyscalls::default().with_network(v.direct_network());
        let mut memory = Memory::default();
        for (number, level, option) in [(208, 1, 20), (209, 1, 20), (208, 0, 8), (209, 0, 8)] {
            assert_eq!(
                direct.invoke_socket_control(
                    number,
                    [fd as u64, level, option, u64::MAX, u64::MAX, 0],
                    &mut memory
                ),
                None
            );
        }
        assert_eq!(direct.socket_completed(), 0);
    }

    #[test]
    fn udp_pktinfo_cmsg_roundtrip_and_invalid_receive_are_transactional() {
        let mut linux = Linux::new(0x10000);
        linux.vfs.configure_network(NetworkMode::Full).unwrap();
        let fd = linux.vfs.socket(2, 2 | trames_vfs::O_NONBLOCK, 0).unwrap();
        let socket = linux.vfs.socket_fd(fd).unwrap();
        socket.bind("0.0.0.0:0".parse().unwrap()).unwrap();
        socket.set_option(0, 8, 1).unwrap();
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        peer.send_to(b"abc", ("127.0.0.1", socket.local_addr().unwrap().port()))
            .unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &[0; 56]).unwrap();
        memory.write(0x1000, &0x1700u64.to_le_bytes()).unwrap();
        memory.write(0x1008, &16u32.to_le_bytes()).unwrap();
        for (offset, value) in [(16, 0x1200u64), (24, 1), (32, 0x9000), (40, 32)] {
            memory.write(0x1000 + offset, &value.to_le_bytes()).unwrap();
        }
        memory.write(0x1200, &0x1300u64.to_le_bytes()).unwrap();
        memory.write(0x1208, &10u64.to_le_bytes()).unwrap();
        assert_eq!(
            linux.network_syscall(212, [fd as u64, 0x1000, 0, 0, 0, 0], &mut memory),
            Err(Errno(14))
        );
        memory.write(0x1020, &0x1400u64.to_le_bytes()).unwrap();
        let deadline = trames_shared::time::Instant::now() + core::time::Duration::from_secs(2);
        while socket.poll(1).unwrap() & 1 == 0 {
            assert!(trames_shared::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(
            linux.network_syscall(212, [fd as u64, 0x1000, 0, 0, 0, 0], &mut memory),
            Ok(3)
        );
        assert_eq!(memory.read_u64(0x1400).unwrap(), 28);
        assert_eq!(u32_at(&memory, 0x140c), Ok(8));
        assert_eq!(u32_at(&memory, 0x1410), Ok(1));
        assert_eq!(
            u32_at(&memory, 0x1414),
            Ok(u32::from_le_bytes([127, 0, 0, 1]))
        );
        memory.write(0x1208, &3u64.to_le_bytes()).unwrap();
        assert_eq!(
            linux.network_syscall(211, [fd as u64, 0x1000, 0, 0, 0, 0], &mut memory),
            Ok(3)
        );
        let mut bytes = [0; 10];
        let n = loop {
            match peer.recv(&mut bytes) {
                Ok(n) => break n,
                Err(e) if e.kind() == trames_shared::io::ErrorKind::WouldBlock => {
                    assert!(trames_shared::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(n, 3);
        assert_eq!(&bytes[..3], b"abc");
        memory.write(0x1400, &15u64.to_le_bytes()).unwrap();
        assert_eq!(
            linux.network_syscall(211, [fd as u64, 0x1000, 0, 0, 0, 0], &mut memory),
            Err(Errno(22))
        );
        assert_eq!(
            peer.recv(&mut bytes).unwrap_err().kind(),
            trames_shared::io::ErrorKind::WouldBlock
        );
    }
    #[test]
    fn invalid_accept_destination_does_not_drop_queued_connection() {
        fn ready<T>(
            socket: &alloc::sync::Arc<trames_net::Socket>,
            mut operation: impl FnMut() -> Result<T>,
        ) -> T {
            let deadline = trames_shared::time::Instant::now() + core::time::Duration::from_secs(5);
            loop {
                match operation() {
                    Ok(value) => return value,
                    Err(Errno(11)) => {
                        assert!(
                            trames_shared::time::Instant::now() < deadline,
                            "socket readiness timed out"
                        );
                        trames_net::wait(
                            &[(socket.clone(), 1)],
                            core::time::Duration::from_millis(10),
                        )
                        .unwrap();
                    }
                    Err(error) => panic!("unexpected socket error: {error:?}"),
                }
            }
        }
        let mut linux = Linux::new(0x10000);
        linux.vfs.configure_network(NetworkMode::Loopback).unwrap();
        let fd = linux.vfs.socket(2, 1, 0).unwrap();
        let socket = linux.vfs.socket_fd(fd).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        socket.listen(1).unwrap();
        let mut client = TcpStream::connect(socket.local_addr().unwrap()).unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &16u32.to_le_bytes()).unwrap();
        assert_eq!(
            linux.network_syscall(202, [fd as u64, 0x9000, 0x1000, 0, 0, 0], &mut memory),
            Err(Errno(14))
        );
        assert_eq!(linux.vfs.live_sockets(), 1);
        // Successful connect/send does not synchronously publish readiness to
        // the nonblocking guest endpoint on every host (notably Darwin).
        let accepted = ready(&socket, || {
            linux.network_syscall(202, [fd as u64, 0x1100, 0x1000, 0, 0, 0], &mut memory)
        }) as u32;
        client.write_all(b"x").unwrap();
        let socket = linux.vfs.socket_fd(accepted).unwrap();
        assert_eq!(ready(&socket, || linux.vfs.read(accepted, 1)), b"x");
    }
    #[test]
    fn socket_output_preflight_and_descriptor_type_errors() {
        let mut linux = Linux::new(0x10000);
        linux.vfs.configure_network(NetworkMode::Loopback).unwrap();
        let fd = linux.vfs.socket(2, 1, 0).unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &4u32.to_le_bytes()).unwrap();
        assert_eq!(
            linux.network_syscall(209, [fd as u64, 1, 4, 0x9000, 0x1000, 0], &mut memory),
            Err(Errno(14))
        );
        assert_eq!(
            linux.network_syscall(209, [fd as u64, 1, 3, 0x1100, 0x1000, 0], &mut memory),
            Ok(0)
        );
        assert_eq!(u32_at(&memory, 0x1100), Ok(1));
        let reserved_fd = linux.vfs.socket(2, 1, 0).unwrap();
        let reserved = linux.vfs.socket_fd(reserved_fd).unwrap();
        reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = reserved.local_addr().unwrap();
        // Test a closed port. Darwin may silently retain SYNs for a bound,
        // non-listening socket, which is not a portable refusal fixture.
        linux.vfs.close(reserved_fd).unwrap();
        drop(reserved);
        let socket = linux.vfs.socket_fd(fd).unwrap();
        let error = socket.connect(address).unwrap_err().0;
        assert!(matches!(error, 115 | 111));
        if error == 115 {
            let deadline = trames_shared::time::Instant::now() + core::time::Duration::from_secs(2);
            while socket.connect_complete() == Ok(false) {
                assert!(trames_shared::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            assert_eq!(
                linux.network_syscall(209, [fd as u64, 1, 4, 0x9000, 0x1000, 0], &mut memory),
                Err(Errno(14))
            );
            assert_eq!(
                linux.network_syscall(209, [fd as u64, 1, 4, 0x1100, 0x1000, 0], &mut memory),
                Ok(0)
            );
            assert_eq!(u32_at(&memory, 0x1100), Ok(111));
            assert_eq!(
                linux.network_syscall(209, [fd as u64, 1, 4, 0x1100, 0x1000, 0], &mut memory),
                Ok(0)
            );
            assert_eq!(u32_at(&memory, 0x1100), Ok(0));
        }
        assert_eq!(
            linux.network_syscall(206, [1, 0, 0, 0, 0, 0], &mut memory),
            Err(Errno(88))
        );
        assert_eq!(
            linux.network_syscall(206, [999, 0, 0, 0, 0, 0], &mut memory),
            Err(Errno(9))
        );
    }
}

#[cfg(test)]
mod packet_filter_tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    #[test]
    fn classic_filter_import_never_dereferences_guest_pointers_in_the_backend() {
        let mut linux = Linux::new(0x10000);
        linux
            .vfs
            .configure_network(trames_vfs::NetworkMode::Full)
            .unwrap();
        let fd = linux.vfs.socket(17, 3, 0x0300).unwrap();
        let socket = linux.vfs.socket_operation(fd).unwrap();
        let factory = linux.vfs.descriptor_factory();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut fprog = [0; 16];
        fprog[0] = 1;
        fprog[8..16].copy_from_slice(&0x9000u64.to_le_bytes());
        memory.write(0x1000, &fprog).unwrap();
        assert_eq!(
            control(
                &factory,
                &socket,
                208,
                [fd as u64, 1, 26, 0x1000, 16, 0],
                &mut memory
            ),
            Some(Err(Errno(14)))
        );
        fprog[8..16].copy_from_slice(&0x1100u64.to_le_bytes());
        memory.write(0x1000, &fprog).unwrap();
        memory.write(0x1100, &[6, 0, 0, 0, 64, 0, 0, 0]).unwrap();
        assert_eq!(
            control(
                &factory,
                &socket,
                208,
                [fd as u64, 1, 26, 0x1000, 16, 0],
                &mut memory
            ),
            Some(Ok(0))
        );
        // Linux ignores the pointer/length for SO_DETACH_FILTER.
        assert_eq!(
            control(
                &factory,
                &socket,
                208,
                [fd as u64, 1, 27, u64::MAX, 0, 0],
                &mut memory
            ),
            Some(Ok(0))
        );
        assert_eq!(
            control(
                &factory,
                &socket,
                208,
                [fd as u64, 1, 27, 0, 0, 0],
                &mut memory
            ),
            Some(Err(Errno(2)))
        );
    }
}
