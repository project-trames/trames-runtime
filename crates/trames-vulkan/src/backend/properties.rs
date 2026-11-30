// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable driver capabilities belong to their original instance/physical device.
use super::*;
use std::sync::{Mutex, OnceLock};
pub(super) struct Physical {
    pub native: vk::PhysicalDeviceProperties,
    pub words: Vec<u64>,
    pub features: vk::PhysicalDeviceFeatures,
    pub queues: Vec<vk::QueueFamilyProperties>,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    formats: [OnceLock<vk::FormatProperties>; 185],
    extended_formats: Mutex<BTreeMap<i32, vk::FormatProperties>>,
    imports: [AtomicU64; 256],
}
impl Physical {
    fn new(instance: &ash::Instance, physical: vk::PhysicalDevice) -> Self {
        // Keep the original initialized, naturally aligned wire bytes, including
        // driver ABI padding. POD projections are never reserialized as bytes.
        let mut words = vec![0u64; std::mem::size_of::<vk::PhysicalDeviceProperties>().div_ceil(8)];
        unsafe {
            (instance.fp_v1_0().get_physical_device_properties)(
                physical,
                words.as_mut_ptr().cast(),
            );
        }
        let native = unsafe { words.as_ptr().cast::<vk::PhysicalDeviceProperties>().read() };
        Self {
            native,
            words,
            features: unsafe { instance.get_physical_device_features(physical) },
            queues: unsafe { instance.get_physical_device_queue_family_properties(physical) },
            memory: unsafe { instance.get_physical_device_memory_properties(physical) },
            formats: std::array::from_fn(|_| OnceLock::new()),
            extended_formats: Mutex::default(),
            imports: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
    pub(super) fn format(
        &self,
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        format: vk::Format,
    ) -> vk::FormatProperties {
        if let Some(slot) = usize::try_from(format.as_raw())
            .ok()
            .and_then(|i| self.formats.get(i))
        {
            return *slot.get_or_init(|| unsafe {
                instance.get_physical_device_format_properties(physical, format)
            });
        }
        *self
            .extended_formats
            .lock()
            .unwrap()
            .entry(format.as_raw())
            .or_insert_with(|| unsafe {
                instance.get_physical_device_format_properties(physical, format)
            })
    }
    pub(super) fn importable(
        &self,
        usage: vk::BufferUsageFlags,
        query: impl FnOnce() -> bool,
    ) -> bool {
        let key = usage.as_raw() as u64;
        let index = ((key ^ (key >> 8)) & 255) as usize;
        // Whole key/result share one relaxed word. Concurrent immutable queries
        // may evict each other; they never publish a result for a different key.
        let cached = self.imports[index].load(Ordering::Relaxed);
        if cached & !(1 << 32) == key | (1 << 33) {
            return cached & (1 << 32) != 0;
        }
        let result = query();
        self.imports[index].store(key | (1 << 33) | ((result as u64) << 32), Ordering::Relaxed);
        result
    }
}
impl Instance {
    pub(super) fn physical_properties(&self, physical: vk::PhysicalDevice) -> Arc<Physical> {
        self.physical_cache
            .lock()
            .unwrap()
            .entry(physical.as_raw())
            .or_insert_with(|| Arc::new(Physical::new(&self.native, physical)))
            .clone()
    }
}
impl Device {
    pub(super) fn format_properties(&self, format: vk::Format) -> vk::FormatProperties {
        self.properties
            .format(&self.instance.native, self.physical, format)
    }
}

impl Backend {
    pub(super) fn physical_data(&self) -> &Physical {
        self.physical_data.as_deref().unwrap()
    }
}
