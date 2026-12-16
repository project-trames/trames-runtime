// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux anonymous descriptors retain actual NT object capabilities. Output
//! faults never publish/relook up an FD; fork/dup/SCM_RIGHTS share its real OFD.
use super::*;
use trames_platform::dxg::{ShareSource, SharedKind, SharedObject};

pub(super) fn handles(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::ShareObjectsInternal
            | Operation::OpenSyncObjectFromNtHandle2
            | Operation::QueryResourceInfoFromNtHandle
            | Operation::OpenResourceFromNtHandle
    )
}
fn object(control: &Control, fd: u64, kind: SharedKind) -> Result<Arc<dyn SharedObject>> {
    let factory = control.factory.as_ref().ok_or(Errno(95))?;
    let fd = u32::try_from(fd).map_err(|_| Errno(22))?;
    let object = factory
        .descriptor_control(fd)
        .map_err(|_| Errno(22))?
        .shared_file()
        .dxg_shared()
        .ok_or(Errno(22))?;
    if object.kind() != kind {
        return Err(Errno(22));
    }
    Ok(object)
}
pub(super) fn prepare(
    file: &File,
    control: &mut Control,
    operation: Operation,
    address: u64,
    memory: &impl CpuMemory,
    output: &mut CopiedOutput,
) -> Result<u64> {
    let mut args = vec![0; ((operation as u32 >> 16) & 0x3fff) as usize];
    memory.read(address, &mut args).map_err(|_| Errno(14))?;
    if operation == Operation::ShareObjectsInternal {
        if u32_at(&args, 0) != 1 {
            return Err(Errno(22));
        }
        let handle = memory
            .read_array::<4>(u64_at(&args, 8))
            .map_err(|_| Errno(14))?;
        let source = match control.object(u32::from_le_bytes(handle))? {
            Object::Synchronization { native, .. } => ShareSource::Synchronization(native),
            Object::Resource { native, .. } => ShareSource::Resource(native),
            _ => return Err(Errno(22)),
        };
        let factory = control.factory.as_ref().ok_or(Errno(95))?;
        let reservation = factory.files.reserve()?;
        let number = reservation.number();
        let (status, object) = file.backend.share(source).map_err(Errno)?;
        let descriptor = crate::events::anonymous_descriptor(
            factory.open_id(),
            O_CLOEXEC,
            crate::events::Anonymous::DxgShared(object),
        );
        control.prepared_fd = Some(crate::PreparedDescriptor {
            reservation,
            descriptor,
        });
        output.push_scalar(u64_at(&args, 32), &u64::from(number).to_le_bytes());
        return Ok(u64::from(status));
    }
    let device_id = u32_at(
        &args,
        if operation == Operation::OpenSyncObjectFromNtHandle2 {
            8
        } else {
            0
        },
    );
    let device = match control.object(device_id)? {
        Object::Device(device) => device,
        _ => return Err(Errno(22)),
    };
    if operation == Operation::OpenSyncObjectFromNtHandle2 {
        let object = object(control, u64_at(&args, 0), SharedKind::Synchronization)?;
        let info = device
            .clone()
            .open_shared_sync(object, u32_at(&args, 12), u32_at(&args, 40))
            .map_err(Errno)?;
        let status = info.status;
        let gpu = info.gpu_address;
        if info.memory.is_none() {
            return Err(Errno(1));
        }
        let handle = control.insert_sync(
            device_id,
            &device,
            info,
            address.checked_add(24).ok_or(Errno(14))?,
            None,
        )?;
        args[16..20].copy_from_slice(&handle.to_le_bytes());
        args[32..40].copy_from_slice(&gpu.to_le_bytes());
        control.imports.last_mut().unwrap().whole = Some((address, args, 24));
        return Ok(u64::from(status));
    }
    let object = object(control, u64_at(&args, 8), SharedKind::Resource)?;
    let info = device.shared_resource_info(object.clone()).map_err(Errno)?;
    if operation == Operation::QueryResourceInfoFromNtHandle {
        args[24..28].copy_from_slice(&info.runtime_size.to_le_bytes());
        args[28..32].copy_from_slice(&info.allocation_size.to_le_bytes());
        args[32..36].copy_from_slice(&info.resource_size.to_le_bytes());
        args[36..40].copy_from_slice(&info.count.to_le_bytes());
        output.push(address, args); // Same captured complete root as dxgkrnl.
        return Ok(u64::from(info.status));
    }
    let count = u32_at(&args, 16);
    if count == 0
        || count > 1024
        || count != info.count
        || u32_at(&args, 32) < info.runtime_size
        || u32_at(&args, 48) < info.resource_size
        || u32_at(&args, 64) < info.allocation_size
    {
        return Err(Errno(22));
    }
    if u64_at(&args, 88) != 0 || u32_at(&args, 96) != 0 {
        return Err(Errno(1));
    }
    let opened = device
        .clone()
        .open_shared_resource(object, count)
        .map_err(Errno)?;
    if opened.allocations.len() != count as usize {
        return Err(Errno(22));
    }
    let first = file
        .next
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.checked_add(count + 1)
        })
        .map_err(|_| Errno(24))?;
    // Driver private bytes precede the full open-allocation records, then the
    // resource handle and actual total byte count, matching pinned dxgkrnl.
    if !opened.runtime.is_empty() {
        output.push(u64_at(&args, 40), opened.runtime);
    }
    if !opened.private.is_empty() {
        output.push(u64_at(&args, 56), opened.private);
    }
    let total = opened.allocation_private.len();
    if total != 0 {
        output.push(u64_at(&args, 72), opened.allocation_private);
    }
    let mut records = vec![(
        first,
        Object::Resource {
            device: device_id,
            native: opened.resource,
        },
    )];
    for (i, allocation) in opened.allocations.into_iter().enumerate() {
        if allocation
            .private_offset
            .checked_add(allocation.private_size)
            .is_none_or(|n| n > total)
        {
            return Err(Errno(22));
        }
        let handle = first + 1 + i as u32;
        let pointer = u64_at(&args, 72)
            .checked_add(allocation.private_offset as u64)
            .ok_or(Errno(14))?;
        let mut info = vec![0; 80];
        info[..4].copy_from_slice(&handle.to_le_bytes());
        info[8..16].copy_from_slice(&pointer.to_le_bytes());
        info[16..20].copy_from_slice(&(allocation.private_size as u32).to_le_bytes());
        let at = u64_at(&args, 24)
            .checked_add(i as u64 * 80)
            .ok_or(Errno(14))?;
        output.push(at, info); // GPU VA/reserved fields are zero in Linux's record.
        records.push((
            handle,
            Object::Allocation {
                device: device_id,
                parent: first,
                native: allocation.object,
                sysmem: None,
            },
        ));
    }
    file.objects.edit(|objects| {
        if !matches!(objects.get(&device_id), Some(Object::Device(original)) if Arc::ptr_eq(original, &device))
        {
            return Err(Errno(22));
        }
        for (id, record) in &records {
            objects.insert(*id, record.clone());
        }
        Ok(())
    })?;
    control
        .unpublished
        .extend(records.into_iter().map(|(id, _)| id));
    output.push_scalar(
        address.checked_add(80).ok_or(Errno(14))?,
        &first.to_le_bytes(),
    );
    output.push_scalar(
        address.checked_add(64).ok_or(Errno(14))?,
        &(total as u32).to_le_bytes(),
    );
    Ok(u64::from(opened.status))
}
