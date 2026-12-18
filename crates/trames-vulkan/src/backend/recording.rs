// SPDX-License-Identifier: GPL-3.0-or-later
//! Recording uses the arena for lookup and command-owned mutation, with private
//! transport scratch. Resource creation and submission remain Backend controls.
use super::*;
#[derive(Default)]
pub(super) struct Scratch {
    pub(super) tape: Vec<u64>,
    pub(super) data: Vec<u8>,
    pub(super) packet: Vec<u8>,
}
pub(super) struct Recorder<'a> {
    pub(super) backend: &'a Backend,
    pub(super) command_data: Vec<u8>,
}
impl std::ops::Deref for Recorder<'_> {
    type Target = Backend;
    fn deref(&self) -> &Backend {
        self.backend
    }
}
pub(super) fn operation(op: u64) -> bool {
    core_commands::records_only(op) || matches!(op, 39 | 219)
}
impl Recorder<'_> {
    pub(super) fn call(
        &mut self,
        m: &mut impl CpuMemory,
        op: u64,
        a: [u64; 16],
        dev: &Arc<Device>,
        resolved: Option<&Arc<Object>>,
    ) -> Result<()> {
        let d = &dev.native;
        match op {
            39 => {
                let c = self.command(a[1], resolved)?;
                if c.state.get() != 1
                    || (c.flags == 0 || c.command_usage.get() & 2 == 0)
                        && c.recording.borrow().pass.is_some()
                    || c.recording.borrow().feedback_active
                    || !c.recording.borrow().queries.is_empty()
                {
                    return invalid();
                }
                unsafe { d.end_command_buffer(vk::CommandBuffer::from_raw(c.raw)) }?;
                c.finish_summary();
                c.state.set(2);
            }
            41..=47 => {
                let c = self.command(a[1], resolved)?;
                if c.state.get() != 1 {
                    return invalid();
                }
                let raw = vk::CommandBuffer::from_raw(c.raw);
                match op {
                    41 => {
                        let p = self.object(a[2], Kind::Pipeline)?;
                        if a[3] != p.flags as u64 || a[3] > 1 {
                            return invalid();
                        }
                        unsafe {
                            d.cmd_bind_pipeline(
                                raw,
                                vk::PipelineBindPoint::from_raw(p.flags as i32),
                                vk::Pipeline::from_raw(p.raw),
                            );
                        }
                        if p.flags == vk::PipelineBindPoint::GRAPHICS.as_raw() as u32 {
                            c.recording.borrow_mut().pipeline = Some(p.clone());
                        } else {
                            c.recording.borrow_mut().compute_pipeline = Some(p.clone());
                        }
                        c.retain(p);
                    }
                    42 => {
                        let layout = self.object(a[2], Kind::PipelineLayout)?;
                        if a[6] > 1 {
                            return unsupported();
                        }
                        if a[3]
                            .checked_add(a[5])
                            .is_none_or(|n| n > layout.deps.borrow().len() as u64)
                        {
                            return invalid();
                        }
                        let count = bounded(a[5], 8)?;
                        let offset_count = bounded(a[8], 64)?;
                        let mut ids = [0u64; 8];
                        let mut offsets = [0u32; 64];
                        descriptors::stack64(m, a[4], &mut ids[..count])?;
                        descriptors::stack32(m, a[7], &mut offsets[..offset_count])?;
                        let mut used_offsets = 0;
                        let mut sets = [vk::DescriptorSet::null(); 8];
                        let mut retained = [const { None }; 8];
                        for (i, id) in ids[..count].iter().copied().enumerate() {
                            let s = self.object(id, Kind::DescriptorSet)?;
                            let expected = layout.deps.borrow()[a[3] as usize + i].clone();
                            let actual = s.deps.borrow()[1].clone();
                            if !Arc::ptr_eq(&expected, &actual)
                                && expected.layout().bindings != actual.layout().bindings
                            {
                                return invalid();
                            }
                            let limits = dev.limits;
                            let data = s.descriptors().borrow();
                            for meta in actual.layout().dynamic.iter() {
                                let (binding, ty, count) = (meta.binding, meta.ty, meta.count);
                                let alignment = if ty == 8 {
                                    limits.min_uniform_buffer_offset_alignment
                                } else {
                                    limits.min_storage_buffer_offset_alignment
                                };
                                for index in 0..count {
                                    let dynamic = *offsets[..offset_count]
                                        .get(used_offsets)
                                        .ok_or(Failure::Vk(vk::Result::ERROR_UNKNOWN))?
                                        as u64;
                                    used_offsets += 1;
                                    let Some(&(base, range)) = data.range_at(
                                        meta.range_base + index as usize,
                                        (binding, index),
                                    ) else {
                                        // PARTIALLY_BOUND also covers unused dynamic
                                        // descriptors. Their offset still occupies
                                        // its native slot; no backing is required.
                                        if meta.flags
                                            & vk::DescriptorBindingFlags::PARTIALLY_BOUND.as_raw()
                                            != 0
                                        {
                                            continue;
                                        }
                                        return invalid();
                                    };
                                    let buffer = data
                                        .slot_at(meta.slot_base + index as usize, (binding, index))
                                        .and_then(|slot| slot[0].as_ref())
                                        .ok_or(Failure::Vk(vk::Result::ERROR_UNKNOWN))?;
                                    if !dynamic.is_multiple_of(alignment.max(1))
                                        || base
                                            .checked_add(dynamic)
                                            .and_then(|n| n.checked_add(range))
                                            .is_none_or(|end| end > buffer.size)
                                    {
                                        return invalid();
                                    }
                                }
                            }
                            drop(data);
                            sets[i] = vk::DescriptorSet::from_raw(s.raw);
                            retained[i] = Some(s);
                        }
                        if used_offsets != offset_count {
                            return invalid();
                        }
                        unsafe {
                            d.cmd_bind_descriptor_sets(
                                raw,
                                if a[6] == 1 {
                                    vk::PipelineBindPoint::GRAPHICS
                                } else {
                                    vk::PipelineBindPoint::COMPUTE
                                },
                                vk::PipelineLayout::from_raw(layout.raw),
                                a[3] as u32,
                                &sets[..count],
                                &offsets[..offset_count],
                            );
                        }
                        for set in retained.into_iter().flatten() {
                            c.retain(set);
                        }
                        c.retain(layout);
                    }
                    43 => {
                        if c.recording.borrow().pass.is_some()
                            || c.recording.borrow().compute_pipeline.is_none()
                        {
                            return invalid();
                        }
                        let lim = dev.compute_workgroup_count;
                        if (0..3).any(|i| a[2 + i] > lim[i] as u64) {
                            return invalid();
                        }
                        unsafe {
                            d.cmd_dispatch(raw, a[2] as u32, a[3] as u32, a[4] as u32);
                        }
                    }
                    44 => {
                        if a[9] & !7 != 0 {
                            return unsupported();
                        }
                        // Preserve the native empty dependency mask at barrier
                        // ingress, without accepting it as a queue-wait stage.
                        let stage = |value| {
                            if value == 0 {
                                Ok(vk::PipelineStageFlags::empty())
                            } else {
                                dev.stage(value)
                            }
                        };
                        let images = self.image_barriers(m, &c, a[6], a[7], a[8])?;
                        let buffers = self.buffer_barriers(m, &c, a[10], a[11])?;
                        let barriers = [vk::MemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::from_raw(a[4] as u32))
                            .dst_access_mask(vk::AccessFlags::from_raw(a[5] as u32))];
                        unsafe {
                            d.cmd_pipeline_barrier(
                                raw,
                                stage(a[2] as u32)?,
                                stage(a[3] as u32)?,
                                vk::DependencyFlags::from_raw(a[9] as u32),
                                &barriers,
                                &buffers,
                                &images,
                            );
                        }
                    }
                    45 => {
                        if c.recording.borrow().pass.is_some() {
                            return invalid();
                        }
                        let src = self.object(a[2], Kind::Buffer)?;
                        let dst = self.object(a[3], Kind::Buffer)?;
                        if src.deps.borrow().is_empty()
                            || dst.deps.borrow().is_empty()
                            || src.flags & vk::BufferUsageFlags::TRANSFER_SRC.as_raw() == 0
                            || dst.flags & vk::BufferUsageFlags::TRANSFER_DST.as_raw() == 0
                        {
                            return invalid();
                        }
                        let count = bounded(a[5], 64)?;
                        let mut wire = [0u64; 192];
                        descriptors::stack64(m, a[4], &mut wire[..count * 3])?;
                        let mut regions = [vk::BufferCopy::default(); 64];
                        for (out, x) in regions.iter_mut().zip(wire[..count * 3].chunks_exact(3)) {
                            if x[2] == 0
                                || x[0].checked_add(x[2]).is_none_or(|n| n > src.size)
                                || x[1].checked_add(x[2]).is_none_or(|n| n > dst.size)
                            {
                                return invalid();
                            }
                            *out = vk::BufferCopy::default()
                                .src_offset(x[0])
                                .dst_offset(x[1])
                                .size(x[2]);
                        }
                        unsafe {
                            d.cmd_copy_buffer(
                                raw,
                                vk::Buffer::from_raw(src.raw),
                                vk::Buffer::from_raw(dst.raw),
                                &regions[..count],
                            );
                        }
                        c.retain_read(src);
                        c.retain(dst);
                    }
                    46 => {
                        if c.recording.borrow().pass.is_some() {
                            return invalid();
                        }
                        let b = self.object(a[2], Kind::Buffer)?;
                        if b.deps.borrow().is_empty()
                            || b.flags & vk::BufferUsageFlags::TRANSFER_DST.as_raw() == 0
                        {
                            return invalid();
                        }
                        let len = if a[4] == u64::MAX {
                            b.size.saturating_sub(a[3])
                        } else {
                            a[4]
                        };
                        if !a[3].is_multiple_of(4)
                            || len % 4 != 0
                            || a[3].checked_add(len).is_none_or(|n| n > b.size)
                        {
                            return invalid();
                        }
                        unsafe {
                            d.cmd_fill_buffer(
                                raw,
                                vk::Buffer::from_raw(b.raw),
                                a[3],
                                a[4],
                                a[5] as u32,
                            );
                        }
                        c.retain(b);
                    }
                    47 => {
                        let layout = self.object(a[2], Kind::PipelineLayout)?;
                        let stages = visibility_stages(if a[6] == 0 { 32 } else { a[6] })?;
                        let mut covered = 0;
                        for &(offset, size, flags) in layout.push_ranges.borrow().iter() {
                            if a[3] >= offset as u64
                                && a[3]
                                    .checked_add(a[4])
                                    .is_some_and(|end| end <= (offset as u64 + size as u64))
                            {
                                covered |= flags;
                            }
                        }
                        if covered & stages.as_raw() != stages.as_raw() {
                            return invalid();
                        }
                        if !a[3].is_multiple_of(4)
                            || a[4] == 0
                            || !a[4].is_multiple_of(4)
                            || a[3].checked_add(a[4]).is_none_or(|n| n > 128)
                        {
                            return invalid();
                        }
                        let mut bytes = [0u8; 128];
                        let bytes = &mut bytes[..a[4] as usize];
                        m.read(a[5], bytes)?;
                        unsafe {
                            d.cmd_push_constants(
                                raw,
                                vk::PipelineLayout::from_raw(layout.raw),
                                stages,
                                a[3] as u32,
                                bytes,
                            );
                        }
                        c.retain(layout);
                    }
                    _ => unreachable!(),
                }
            }
            71..=76 | 94..=97 | 114 | 123..=124 | 134..=136 | 151 | 215 => {
                self.graphics_record(m, op, a, dev, resolved)?
            }
            132 => self.dynamic_call(m, a, resolved)?,
            203..=205 | 235..=236 => self.indirect_call(op, a, resolved)?,
            210..=211 | 213 => self.core_record(m, op, a, dev, resolved)?,
            140 | 142..=149 => self.feedback_record(m, op, a, dev, resolved)?,
            218..=219 => self.command_control(m, op, a, resolved)?,
            225..=227 => self.sync_record(m, op, a, resolved)?,
            253..=254 => self.dynamic_rendering(m, op, a, resolved)?,
            255 => self.extended_state(m, a, resolved)?,
            266..=270 => self.sync2_command(m, op, a, resolved)?,
            _ => return unsupported(),
        }
        Ok(())
    }
}

impl Backend {
    pub(crate) fn parallel_recording(op: u64) -> bool {
        (core_commands::records_only(op) || matches!(op, 39 | 276 | 277))
            && crate::acceleration::enabled()
            // Diagnostic trace preserves the existing complete entry/error log.
            && !Self::trace_enabled()
    }
    /// Caller holds the arena read lease. No create/free/update/submit operation
    /// can race these resource lookups; only the selected pool's commands mutate.
    pub(crate) fn try_recording(
        &self,
        memory: &mut impl CpuMemory,
        op: u64,
        a: [u64; 16],
    ) -> crate::RecordingAdmission {
        use crate::RecordingAdmission as Admission;
        fn complete(result: Result<()>) -> Admission {
            let value = match result {
                Ok(()) => Ok(Invocation::Complete(0)),
                Err(Failure::Vk(error)) => Ok(Invocation::Complete(error.as_raw() as i64 as u64)),
                Err(Failure::Memory(error)) => Err(error),
            };
            Admission::Complete((value, TransferMetrics::default()))
        }
        let device = match self.device(a[0]) {
            Ok(v) => v,
            Err(e) => return complete(Err(e)),
        };
        let command = match self.object(a[1], Kind::CommandBuffer) {
            Ok(v) => v,
            Err(e) => return complete(Err(e)),
        };
        let pool = command
            .command_pool
            .as_ref()
            .expect("original command pool");
        let Some(lane) = pool.pool.as_ref() else {
            return Admission::Fallback;
        };
        let mut scratch = match lane.scratch.try_lock() {
            Ok(v) => v,
            Err(std::sync::TryLockError::WouldBlock) => return Admission::Busy,
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("GPU recording pool poisoned"),
        };
        let mut recorder = Recorder {
            backend: self,
            command_data: std::mem::take(&mut scratch.data),
        };
        let result = if op == 276 {
            let framed = (|| {
                let count = bounded(a[3], 64)?;
                let size = bounded(a[5], 16384)?;
                if count == 0 || size < 8 {
                    return invalid();
                }
                if scratch.tape.len() < count * 17 {
                    scratch.tape.resize(count * 17, 0);
                }
                descriptors::stack64(memory, a[2], &mut scratch.tape[..count * 17])?;
                if scratch.packet.len() < size {
                    scratch.packet.resize(size, 0);
                }
                memory.read(a[4], &mut scratch.packet[..size])?;
                let mut secondary = false;
                for row in scratch.tape[..count * 17].chunks_exact(17) {
                    if !(core_commands::records_only(row[0]) || row[0] == 219)
                        || row[1] != a[0]
                        || row[2] != a[1]
                    {
                        return invalid();
                    }
                    secondary |= row[0] == 219;
                }
                Ok((count, size, secondary))
            })();
            match framed {
                Ok((_, _, true)) => {
                    scratch.data = recorder.command_data;
                    return Admission::Fallback;
                }
                Err(error) => Err(error),
                Ok((count, size, false)) => {
                    let mut packet = command_batch::Packet(&scratch.packet[..size]);
                    (|| {
                        for row in scratch.tape[..count * 17].chunks_exact(17) {
                            let mut args = [0; 16];
                            args.copy_from_slice(&row[1..]);
                            match recorder.call(&mut packet, row[0], args, &device, Some(&command))
                            {
                                Err(Failure::Memory(_)) => return invalid(),
                                result => result?,
                            }
                        }
                        Ok(())
                    })()
                }
            }
        } else if op == 277 {
            let result = (|| {
                let length = bounded(a[3], command_batch::tape::WORDS)?;
                if length == 0 {
                    return invalid();
                }
                if scratch.tape.len() < length {
                    scratch.tape.resize(length, 0);
                }
                // Owned, initialized u64 storage is a writable byte destination.
                let bytes = unsafe {
                    std::slice::from_raw_parts_mut(
                        scratch.tape.as_mut_ptr().cast::<u8>(),
                        length * 8,
                    )
                };
                memory.read(a[2], bytes)?;
                command_batch::tape::preflight(&scratch.tape[..length], a[0], a[1])
            })();
            match result {
                Ok(false) => {
                    scratch.data = recorder.command_data;
                    return Admission::Fallback;
                }
                Err(error) => Err(error),
                Ok(true) => {
                    let tape = &scratch.tape[..a[3] as usize];
                    let mut at = 0;
                    (|| {
                        while at < tape.len() {
                            let header = u64::from_le(tape[at]);
                            let op = header & 0xffff;
                            let argc = ((header >> 16) & 0x1f) as usize;
                            let length = ((header >> 32) & 0xffff) as usize;
                            let frame = &tape[at..at + length];
                            let mut args = [0; 16];
                            for (out, word) in args.iter_mut().zip(&frame[1..1 + argc]) {
                                *out = u64::from_le(*word);
                            }
                            let mut packet =
                                command_batch::Packet(command_batch::tape::bytes(frame));
                            match recorder.call(&mut packet, op, args, &device, Some(&command)) {
                                Err(Failure::Memory(_)) => return invalid(),
                                result => result?,
                            }
                            at += length;
                        }
                        Ok(())
                    })()
                }
            }
        } else {
            recorder.call(memory, op, a, &device, Some(&command))
        };
        scratch.data = recorder.command_data;
        complete(result)
    }
}

#[cfg(test)]
impl Backend {
    pub(crate) fn with_recording_pool_locked(&self, command: u64, body: impl FnOnce()) {
        let command = self.object(command, Kind::CommandBuffer).unwrap();
        let pool = command.command_pool.as_ref().unwrap();
        let _guard = pool.pool.as_ref().unwrap().scratch.lock().unwrap();
        body();
    }
}
