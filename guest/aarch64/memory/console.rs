// SPDX-License-Identifier: GPL-3.0-or-later
//! Finite boot streams. Interactive launches use files::tty instead.
use super::*;

// A bounded, preloaded byte stream. The cursor and destination page
// use the same guard, so failed copies never consume unread bytes.
pub fn input(args: [u64; 6]) -> Result<u64, u32> {
    if args[0] as u32 != 0 {
        return Err(9);
    }
    let mut done = 0;
    while done < args[2] {
        let space = smp::lock(owner());
        if space.input.is_empty() {
            break;
        }
        let at = args[1].wrapping_add(done);
        let pinned = if dynamic(at) {
            // No task switch or competing consumer in the dynamic profile.
            drop(space);
            address::admit(at, Access::Write).then(|| smp::lock(owner()))
        } else {
            pin_page(space, at, Access::Write)
        };
        let Some(mut space) = pinned else {
            return if done == 0 { Err(14) } else { Ok(done) };
        };
        let n = space
            .input
            .len()
            .min(4096 - (at as usize & 4095))
            .min((args[2] - done) as usize);
        if n == 0 {
            break;
        }
        // SAFETY: the source is the immutable 64 KiB supervisor input
        // region. The guard pins this writable user page until copied.
        unsafe {
            raw::copy(
                (0x122000 + space.input.start) as *const u8,
                at as *mut u8,
                n,
            )
        }
        space.input.start += n;
        done += n as u64;
    }
    Ok(done)
}

// The console is a bounded output record shared with the runner. Import
// iovecs before pinning the console. Walk every payload with the same
// page checks and publish a single contiguous output prefix.
pub fn write(args: [u64; 6]) -> Result<u64, u32> {
    output(args[0], [(args[1], args[2])])
}

#[inline(never)]
pub fn writev(args: [u64; 6]) -> Result<u64, u32> {
    if !matches!(args[0] as u32, 1 | 2) {
        return Err(9);
    }
    match args[2] {
        0..=8 => gather::<128>(args),
        9..=1024 => gather::<16384>(args),
        _ => Err(22),
    }
}

// Keep the 16 KiB maximum off the common short-vector path.
#[inline(never)]
fn gather<const N: usize>(args: [u64; 6]) -> Result<u64, u32> {
    let mut vectors = [0u8; N];
    let bytes = &mut vectors[..args[2] as usize * 16];
    read(args[1], bytes)?;
    let parts = bytes.chunks_exact(16).map(|v| {
        (
            u64::from_le_bytes(v[..8].try_into().unwrap()),
            u64::from_le_bytes(v[8..].try_into().unwrap()),
        )
    });
    if parts.clone().any(|(_, len)| len > i64::MAX as u64) {
        return Err(22);
    }
    output(args[0], parts)
}

// Service launches have a consumer. Hand off a complete page before
// another writer can see a full, yet permanently writable descriptor.
// The single dynamic vCPU cannot switch tasks between the unlock and bell.
fn drain(used: usize) {
    if used == 4092 && crate::exec::enabled() && crate::files::forwarding() {
        crate::files::bell(crate::ENDPOINT + 64);
    }
}

// sendfile from a pinned read-only archive region. No user buffer.
pub fn send(data: &[u8]) -> Result<u64, u32> {
    let space = smp::lock(owner());
    let console = 0x6000 as *mut u32;
    // SAFETY: SPACE owns the output page. The slice belongs to the
    // separate read-only archive and is bounded by its file extent.
    unsafe {
        let used = console.read() as usize;
        let n = data.len().min(4092 - used);
        if n == 0 && !data.is_empty() {
            return Err(28);
        }
        core::ptr::copy_nonoverlapping(data.as_ptr(), (0x6004 + used) as *mut u8, n);
        console.write((used + n) as u32);
        drop(space);
        drain(used + n);
        Ok(n as u64)
    }
}

fn output(fd: u64, parts: impl IntoIterator<Item = (u64, u64)>) -> Result<u64, u32> {
    if !matches!(fd as u32, 1 | 2) {
        return Err(9);
    }
    let mut space = smp::lock(owner());
    let console = 0x6000 as *mut u32;
    // SAFETY: SPACE serializes this EL1-only bounded output record.
    let used = unsafe { console.read() } as usize;
    let mut copied = 0;
    'parts: for (base, len) in parts {
        let len = (len as usize).min(4092 - used - copied);
        let mut offset = 0;
        while offset < len {
            let va = base.wrapping_add(offset as u64);
            let readable = if dynamic(va) {
                // As in input, this vCPU is the sole dynamic console writer.
                drop(space);
                let ready = address::admit(va, Access::Read);
                space = smp::lock(owner());
                ready
            } else {
                va < END
                    && window::start(va, 1).is_none_or(|i| space.admit(i, Access::Read))
                    && accessible(va, false)
            };
            if !readable {
                if copied == 0 {
                    return Err(14);
                }
                break 'parts;
            }
            let n = (len - offset).min(4096 - (va as usize & 4095));
            // SAFETY: the pinned source and bounded console do not overlap.
            unsafe { raw::copy(va as *const u8, (0x6004 + used + copied) as *mut u8, n) }
            copied += n;
            offset += n;
        }
        if used + copied == 4092 {
            break;
        }
    }
    // SAFETY: count is bounded by the output page.
    unsafe { console.write((used + copied) as u32) }
    drop(space);
    drain(used + copied);
    Ok(copied as u64)
}

// Dynamic launches resolve missing backing outside the console guard,
// then recheck the actual prefix under that guard in input/output.
pub(crate) fn stream_capacity(read: bool) -> usize {
    let space = smp::lock(owner());
    if read {
        return space.input.len();
    }
    // SAFETY: the same guard protects the console count in output/send.
    4092 - unsafe { (0x6000 as *const u32).read() } as usize
}
pub(crate) fn pinned_stream(
    channel: u32,
    pin: &PinnedPages,
    at: usize,
    len: usize,
) -> Result<u64, u32> {
    if channel == 0 {
        let mut space = smp::lock(owner());
        let n = space.input.len().min(len);
        // SAFETY: the console guard retains this immutable supervisor range
        // and user frames cannot alias the supervisor input region.
        let bytes =
            unsafe { core::slice::from_raw_parts((0x122000 + space.input.start) as *const u8, n) };
        pin.write(at, bytes)?;
        space.input.start += n;
        return Ok(n as u64);
    }
    let mut bytes = [0; 4092];
    let n = len.min(bytes.len());
    pin.read_into(at, &mut bytes[..n])?;
    match send(&bytes[..n]) {
        Err(28) => Ok(0),
        other => other,
    }
}
pub(crate) fn stream(channel: u32, parts: &[(u64, usize)]) -> Result<u64, u32> {
    if channel != 0 {
        return output(
            channel.into(),
            parts.iter().map(|&(at, len)| (at, len as u64)),
        );
    }
    let mut done = 0;
    for &(at, len) in parts {
        match input([0, at, len as u64, 0, 0, 0]) {
            Ok(n) => {
                done += n;
                if n < len as u64 {
                    break;
                }
            }
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(done)
}

pub fn eof() -> bool {
    smp::lock(owner()).input.is_empty()
}
