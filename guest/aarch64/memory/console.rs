// SPDX-License-Identifier: GPL-3.0-or-later
//! Finite boot streams. No external descriptor or terminal owner yet.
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
        let Some(mut space) = pin_page(space, at, Access::Write) else {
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
        unsafe { copy(at as usize, 0x122000 + space.input.start, n) }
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

// sendfile from a pinned read-only archive region. No user buffer.
pub fn send(data: &[u8]) -> Result<u64, u32> {
    let _space = smp::lock(owner());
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
            if va >= END
                || window::start(va, 1).is_some_and(|i| !space.admit(i, Access::Read))
                || !accessible(va, false)
            {
                if copied == 0 {
                    return Err(14);
                }
                break 'parts;
            }
            let n = (len - offset).min(4096 - (va as usize & 4095));
            // SAFETY: the pinned source and bounded console do not overlap.
            unsafe { copy(0x6004 + used + copied, va as usize, n) }
            copied += n;
            offset += n;
        }
        if used + copied == 4092 {
            break;
        }
    }
    // SAFETY: count is bounded by the output page.
    unsafe { console.write((used + copied) as u32) }
    Ok(copied as u64)
}

// ppoll of the boot streams. Input is already complete, so EOF is
// observable as a hangup. Without a matching event only a finite
// timeout has a wake source in this profile.
pub fn poll(args: [u64; 6]) -> Result<Option<u64>, u32> {
    let timeout = if args[2] != 0 {
        let mut bytes = [0; 16];
        read(args[2], &mut bytes)?;
        Some(trames_kernel::clock::timespec_duration(bytes)?)
    } else {
        None
    };
    if args[3] != 0 {
        return Err(38);
    }
    let count = args[1] as u32 as usize;
    if count > 1024 {
        return Err(22);
    }
    let eof = smp::lock(owner()).input.is_empty();
    let mut events = [0u16; 1024];
    let mut ready = 0;
    for (i, revents) in events[..count].iter_mut().enumerate() {
        let mut item = [0; 8];
        read(args[0].checked_add(i as u64 * 8).ok_or(14u32)?, &mut item)?;
        let fd = i32::from_le_bytes(item[..4].try_into().unwrap());
        let requested = u16::from_le_bytes(item[4..6].try_into().unwrap());
        *revents = crate::files::events(fd, requested, eof);
        ready += u64::from(*revents != 0);
    }
    if ready == 0 && timeout.is_none() {
        return Err(38);
    }
    for (i, value) in events[..count].iter().enumerate() {
        store(args[0] + i as u64 * 8 + 6, &value.to_le_bytes())?;
    }
    if let Some(delay) = timeout.filter(|d| ready == 0 && !d.is_zero()) {
        let at = crate::time::deadline(trames_kernel::futex::Timeout::Relative(delay))?;
        crate::schedule::alarm(at, None);
        return Ok(None);
    }
    Ok(Some(ready))
}
