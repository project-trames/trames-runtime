// SPDX-License-Identifier: GPL-3.0-or-later
//! Describe CPU inputs using the retained device graph. A query never queues
//! work, polls a wait, consumes a signal, or advances a coherence baseline.
use super::*;

impl Backend {
    fn submission_inputs(
        &mut self,
        m: &impl CpuMemory,
        op: u64,
        a: [u64; 16],
    ) -> Result<coherent::Scope> {
        let stride = if op == 120 { 9 } else { 7 };
        let wire = if op == 52 {
            vec![0, 0, 0, a[2], a[3], 0, 0]
        } else {
            descriptors::words(m, a[2], a[3], stride)?
        };
        let mut commands = Vec::new();
        let width = if op == 271 { 2 } else { 1 };
        for batch in wire.chunks_exact(stride) {
            for entry in descriptors::words(m, batch[3], batch[4], width)?.chunks_exact(width) {
                let command = self.object(entry[0], Kind::CommandBuffer)?;
                // An unfinished recording cannot be frozen by a planning request.
                if command.flags != 0 || !matches!(command.state.get(), 2 | 3) {
                    return invalid();
                }
                commands.push(command);
            }
        }
        // Semaphores do not bind memory. Device-address resources do, even
        // when the command buffer list itself is empty.
        Ok(self.capture_resources(commands, Vec::new()).coherent_scope)
    }

    pub(crate) fn mapping_inputs(
        &mut self,
        m: &impl CpuMemory,
        op: u64,
        a: [u64; 16],
        limit: usize,
    ) -> Option<Vec<u8>> {
        self.device(a[0]).ok()?;
        let mut data = Vec::new();
        let mut emit = |memory: u64, region: u64, start: u64, length: u64| -> Result<()> {
            if data.len().checked_add(32).is_none_or(|n| n > limit) || data.try_reserve(32).is_err()
            {
                return Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY.into());
            }
            for word in [memory, region, start, length] {
                data.extend_from_slice(&word.to_le_bytes());
            }
            Ok(())
        };
        let scope = match op {
            52 | 56 | 120 | 271 => self.submission_inputs(m, op, a).ok()?,
            33 | 216 | 250 => self.update_scope(m, op, a).ok()?,
            118 | 223 => self.coherent_producers(),
            51 | 119 | 201 | 202 | 222 => self.coherent_pending.clone(),
            259..=261 => {
                let image = self.object(a[1], Kind::Image).ok()?;
                if op == 259 {
                    self.image_inputs(m, a, &image, |i, start, len| emit(0, i, start, len))
                        .ok()?;
                }
                let mut images = vec![image];
                if op == 261 {
                    images.push(self.object(a[5], Kind::Image).ok()?);
                }
                coherent::Scope::resources(&images)
            }
            _ => return None,
        };
        for &(id, ref ranges) in scope.map() {
            let Some(map) = self
                .mappings
                .get(&id)
                .filter(|map| map.coherent.as_ref().is_some_and(|bytes| !bytes.pinned()))
            else {
                continue;
            };
            for &(left, right) in ranges {
                if let Some((start, len)) = map.intersection(left, right) {
                    emit(id, 0, start, len).ok()?;
                }
            }
        }
        Some(data)
    }
}
