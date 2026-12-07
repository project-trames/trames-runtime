// SPDX-License-Identifier: GPL-3.0-or-later
//! dxg-origin Linux sync_file capabilities; GPU waits are never CPU waits.
use super::*;
use trames_platform::dxg::ShareSource;

pub(super) fn handles(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::CreateSyncFile | Operation::WaitSyncFile | Operation::OpenSyncObjectFromSyncFile
    )
}
fn fence(control: &Control, fd: u64) -> Result<crate::sync_file::DxgFence> {
    let fd = u32::try_from(fd).map_err(|_| Errno(22))?;
    control
        .factory
        .as_ref()
        .ok_or(Errno(95))?
        .descriptor_control(fd)
        .map_err(|_| Errno(22))?
        .shared_file()
        .sync_file()
        .and_then(|file| file.dxg_fence())
        .ok_or(Errno(22))
}
pub(super) fn prepare(
    file: &File,
    control: &mut Control,
    operation: Operation,
    address: u64,
    memory: &impl CpuMemory,
    output: &mut CopiedOutput,
) -> Result<u64> {
    // Linux reserves before even copying CreateSyncFile's root input.
    let reservation = if operation == Operation::CreateSyncFile {
        Some(control.factory.as_ref().ok_or(Errno(95))?.files.reserve()?)
    } else {
        None
    };
    let mut args = vec![0; ((operation as u32 >> 16) & 0x3fff) as usize];
    memory.read(address, &mut args).map_err(|_| Errno(14))?;
    if operation == Operation::CreateSyncFile {
        let device = match control.object(u32_at(&args, 0))? {
            Object::Device(device) => device,
            _ => return Err(Errno(22)),
        };
        let object = match control.object(u32_at(&args, 4))? {
            Object::Synchronization { native, .. } if native.monitored() => native,
            _ => return Err(Errno(22)),
        };
        // This admission requires a shared monitored fence; foreign/nonshared
        // sources cannot be silently replaced with a fabricated GPU object.
        let (_, shared) = file
            .backend
            .share(ShareSource::Synchronization(object.clone()))
            .map_err(Errno)?;
        let value = u64_at(&args, 8);
        let completion = file
            .backend
            .synchronize(SyncCall {
                operation: Operation::WaitForSynchronizationObjectFromCpu,
                device: Some(device),
                context: None,
                contexts: Vec::new(),
                objects: vec![object],
                values: vec![value],
                value: 0,
                flags: 0,
            })
            .map_err(Errno)?
            .completion
            .ok_or(Errno(5))?;
        let factory = control.factory.as_ref().unwrap();
        let sync = crate::sync_file::File::dxg(factory.fence_origin, completion, shared, value);
        let reservation = reservation.unwrap();
        args[16..24].copy_from_slice(&u64::from(reservation.number()).to_le_bytes());
        control.prepared_fd = Some(crate::PreparedDescriptor {
            reservation,
            descriptor: crate::events::anonymous_descriptor(
                factory.open_id(),
                O_CLOEXEC,
                crate::events::Anonymous::Sync(sync),
            ),
        });
        output.push(address, args);
        return Ok(0);
    }
    let fence = fence(control, u64_at(&args, 0))?;
    if operation == Operation::OpenSyncObjectFromSyncFile {
        let device_id = u32_at(&args, 8);
        let device = match control.object(device_id)? {
            Object::Device(device) => device,
            _ => return Err(Errno(22)),
        };
        let info = device
            .clone()
            .open_shared_sync(fence.shared, 0x13, 0)
            .map_err(Errno)?;
        if info.memory.is_none() {
            return Err(Errno(1));
        }
        let gpu = info.gpu_address;
        let handle = control.insert_sync(
            device_id,
            &device,
            info,
            address.checked_add(24).ok_or(Errno(14))?,
            None,
        )?;
        args[12..16].copy_from_slice(&handle.to_le_bytes());
        args[16..24].copy_from_slice(&fence.value.to_le_bytes());
        args[32..40].copy_from_slice(&gpu.to_le_bytes());
        control.imports.last_mut().unwrap().whole = Some((address, args, 24));
        return Ok(0);
    }
    let (device_id, context) = match control.object(u32_at(&args, 8))? {
        Object::Context { device, native } => (device, native),
        _ => return Err(Errno(22)),
    };
    let device = match control.object(device_id)? {
        Object::Device(device) => device,
        _ => return Err(Errno(22)),
    };
    let info = device
        .clone()
        .open_shared_sync(fence.shared, 0x13, 0)
        .map_err(Errno)?;
    // Kernel destroys this local handle after accepting the GPU wait. The
    // queued native operation owns its fence dependency; the job retains the
    // original object through the potentially blocking submission itself.
    gpuva::submit_sync_wait(
        file,
        control,
        SyncCall {
            operation: Operation::WaitForSynchronizationObjectFromGpu,
            device: Some(device),
            context: Some(context),
            contexts: Vec::new(),
            objects: vec![info.object],
            values: vec![fence.value],
            value: 0,
            flags: 0,
        },
    )
}
