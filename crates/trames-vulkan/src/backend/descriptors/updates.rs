// SPDX-License-Identifier: GPL-3.0-or-later
//! Owned synchronous driver arrays. Reused on the executing worker; no guest
//! pointer or RefCell borrow survives the native update.
use super::*;
use std::collections::HashMap;
type Key = (usize, u32, u32);
struct Update {
    set: Rc<Object>,
    key: (u32, u32),
    slot: slots::Slot,
    range: Option<(u64, u64)>,
}
#[derive(Default)]
pub(in crate::backend) struct Scratch {
    pub buffers: Vec<vk::DescriptorBufferInfo>,
    pub images: Vec<vk::DescriptorImageInfo>,
    pub texels: Vec<vk::BufferView>,
    pub copies: Vec<vk::CopyDescriptorSet<'static>>,
    writes: Vec<(vk::WriteDescriptorSet<'static>, usize)>,
    native: Vec<vk::WriteDescriptorSet<'static>>,
    updates: Vec<Update>,
    latest: HashMap<Key, usize>,
    track_sources: bool,
    pending: HashMap<usize, (Rc<Object>, Vec<Rc<Object>>)>,
}
impl Scratch {
    pub(in crate::backend) fn payload_start(&self, ty: u32) -> usize {
        match ty {
            6..=9 => self.buffers.len(),
            4 | 5 => self.texels.len(),
            _ => self.images.len(),
        }
    }
    pub(in crate::backend) fn write(
        &mut self,
        set: u64,
        binding: u32,
        offset: u32,
        count: u32,
        ty: u32,
        start: usize,
    ) {
        let mut write = vk::WriteDescriptorSet::default()
            .dst_set(vk::DescriptorSet::from_raw(set))
            .dst_binding(binding)
            .dst_array_element(offset)
            .descriptor_type(vk::DescriptorType::from_raw(ty as i32));
        write.descriptor_count = count;
        self.writes.push((write, start));
    }
    pub(in crate::backend) fn put(
        &mut self,
        set: Rc<Object>,
        key: (u32, u32),
        slot: slots::Slot,
        range: Option<(u64, u64)>,
    ) {
        let identity = Rc::as_ptr(&set) as usize;
        if set.pending_submissions.get() != 0 {
            self.pending
                .entry(identity)
                .or_insert_with(|| (set.clone(), Vec::new()))
                .1
                .extend(slot.iter().flatten().cloned());
        }
        if self.track_sources {
            self.latest
                .insert((identity, key.0, key.1), self.updates.len());
        }
        self.updates.push(Update {
            set,
            key,
            slot,
            range,
        });
    }
    pub(in crate::backend) fn source(
        &self,
        set: &Rc<Object>,
        key: (u32, u32),
    ) -> (Option<slots::Slot>, Option<(u64, u64)>) {
        if let Some(&i) = self.latest.get(&(Rc::as_ptr(set) as usize, key.0, key.1)) {
            let update = &self.updates[i];
            (Some(update.slot.clone()), update.range)
        } else {
            let data = set.descriptors().borrow();
            (data.get(key).cloned(), data.range(key).copied())
        }
    }
    fn clear(&mut self) {
        self.buffers.clear();
        self.images.clear();
        self.texels.clear();
        self.copies.clear();
        self.writes.clear();
        self.native.clear();
        self.updates.clear();
        self.latest.clear();
        self.pending.clear();
    }
    fn finish(&mut self, backend: &mut Backend, memory: &mut impl CpuMemory) -> Result<()> {
        for (_, (set, resources)) in self.pending.drain() {
            backend.descriptor_pending(memory, &set, resources)?;
        }
        // All payload vectors have finished growing. Raw pointers refer only to
        // their initialized, owned elements and are consumed synchronously below.
        // No vector mutation or guest-memory borrow occurs until the call returns.
        for &(mut write, start) in &self.writes {
            match write.descriptor_type.as_raw() {
                6..=9 => write.p_buffer_info = unsafe { self.buffers.as_ptr().add(start) },
                4 | 5 => write.p_texel_buffer_view = unsafe { self.texels.as_ptr().add(start) },
                _ => write.p_image_info = unsafe { self.images.as_ptr().add(start) },
            }
            self.native.push(write);
        }
        if !self.native.is_empty() || !self.copies.is_empty() {
            unsafe {
                backend
                    .device
                    .as_ref()
                    .unwrap()
                    .native
                    .update_descriptor_sets(&self.native, &self.copies);
            }
        }
        for update in self.updates.drain(..) {
            update
                .set
                .descriptors()
                .borrow_mut()
                .put(update.key, update.slot, update.range);
        }
        self.clear();
        Ok(())
    }
}
impl Backend {
    fn descriptor_update(
        &mut self,
        memory: &mut impl CpuMemory,
        records: &[[u64; 9]],
    ) -> Result<()> {
        let mut scratch = std::mem::take(&mut self.descriptor_scratch);
        scratch.track_sources = records.iter().any(|r| r[0] == 216);
        let result = (|| {
            static BATCH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let enabled = *BATCH.get_or_init(|| {
                std::env::var("TRAMES_VULKAN_DESCRIPTOR_BATCH_DRIVER")
                    .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"))
            });
            for record in records {
                // Vulkan applies all writes before all copies. Preserve legacy
                // mixed packets by ending a segment before a write after a copy.
                if record[0] == 33 && !scratch.copies.is_empty() {
                    scratch.finish(self, memory)?;
                }
                let mut args = [0; 16];
                args[..8].copy_from_slice(&record[1..]);
                match record[0] {
                    33 => self.prepare_descriptor_write(memory, args, &mut scratch)?,
                    216 => self.prepare_descriptor_copy(args, &mut scratch)?,
                    _ => unreachable!(),
                }
                if !enabled {
                    scratch.finish(self, memory)?;
                }
            }
            scratch.finish(self, memory)
        })();
        scratch.clear();
        self.descriptor_scratch = scratch;
        result
    }
    pub(in crate::backend) fn descriptor_batch(
        &mut self,
        m: &mut impl CpuMemory,
        a: [u64; 16],
    ) -> Result<()> {
        let count = bounded(a[2], 128)?;
        let mut records = [[0; 9]; 128];
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(records.as_mut_ptr().cast::<u8>(), count * 72)
        };
        m.read(a[1], bytes)?;
        for record in &mut records[..count] {
            for word in record.iter_mut() {
                *word = u64::from_le(*word);
            }
            if record[1] != a[0] || !matches!(record[0], 33 | 216) {
                return invalid();
            }
        }
        self.descriptor_update(m, &records[..count])
    }
    pub(in crate::backend) fn write_descriptors(
        &mut self,
        m: &mut impl CpuMemory,
        a: [u64; 16],
    ) -> Result<()> {
        let mut record = [0; 9];
        record[0] = 33;
        record[1..].copy_from_slice(&a[..8]);
        self.descriptor_update(m, &[record])
    }
    pub(in crate::backend) fn copy_descriptors(
        &mut self,
        m: &mut impl CpuMemory,
        a: [u64; 16],
    ) -> Result<()> {
        let mut record = [0; 9];
        record[0] = 216;
        record[1..].copy_from_slice(&a[..8]);
        self.descriptor_update(m, &[record])
    }
}
