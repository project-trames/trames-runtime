// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux linear image import. The guest FD retains a sealed host allocation,
//! never a native DMA-BUF. Only the original host mapping reaches Vulkan.
use super::*;
use trames_graphics::{Format, Image};
use trames_shared::io;

pub(in crate::backend) const HANDLE: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;

pub(in crate::backend) fn coherent(flags: vk::MemoryPropertyFlags) -> bool {
    flags.contains(vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
        && !flags.intersects(
            vk::MemoryPropertyFlags::PROTECTED | vk::MemoryPropertyFlags::LAZILY_ALLOCATED,
        )
}

fn usage() -> vk::ImageUsageFlags {
    vk::ImageUsageFlags::SAMPLED
        | vk::ImageUsageFlags::COLOR_ATTACHMENT
        | vk::ImageUsageFlags::TRANSFER_SRC
        | vk::ImageUsageFlags::TRANSFER_DST
}

pub(in crate::backend) fn importable(
    instance: &Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
    flags: vk::ImageCreateFlags,
) -> bool {
    let mut handle = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(HANDLE);
    let input = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(usage)
        .flags(flags)
        .push_next(&mut handle);
    let mut external = vk::ExternalImageFormatProperties::default();
    let mut output = vk::ImageFormatProperties2::default().push_next(&mut external);
    if unsafe {
        instance
            .query_commands
            .get_physical_device_image_format_properties2(physical, &input, &mut output)
    }
    .is_err()
    {
        return false;
    }
    let features = external.external_memory_properties.external_memory_features;
    features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        && !features.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY)
}

fn alignment(instance: &Instance, physical: vk::PhysicalDevice) -> u64 {
    let mut host = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
    let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut host);
    unsafe {
        instance
            .query_commands
            .get_physical_device_properties2(physical, &mut props)
    };
    host.min_imported_host_pointer_alignment
}

pub(in crate::backend) fn supports(instance: &Instance, physical: vk::PhysicalDevice) -> bool {
    if !instance.queries2 || !alignment(instance, physical).is_power_of_two() {
        return false;
    }
    let memory = instance.physical_properties(physical).memory;
    memory.memory_types[..memory.memory_type_count as usize]
        .iter()
        .any(|m| coherent(m.property_flags))
        && [vk::Format::R8G8B8A8_UNORM, vk::Format::B8G8R8A8_UNORM]
            .into_iter()
            .all(|f| {
                importable(
                    instance,
                    physical,
                    f,
                    usage(),
                    vk::ImageCreateFlags::empty(),
                )
            })
}

// Gralloc can run before the application or compositor creates a VkDevice.
// This device only queries unbound image geometry. No submission or queue wait.
pub(in crate::backend) struct Layouts {
    _instance: Arc<Instance>,
    device: ash::Device,
    alignment: usize,
    limit: u32,
}
impl Drop for Layouts {
    fn drop(&mut self) {
        unsafe { self.device.destroy_device(None) }
    }
}
fn plane(device: &ash::Device, image: vk::Image) -> vk::SubresourceLayout {
    let subresource = vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::COLOR);
    unsafe { device.get_image_subresource_layout(image, subresource) }
}
impl Layouts {
    pub(super) fn new() -> Result<Self> {
        let mut backend = Backend::new().with_native_images();
        backend.create_instance(0)?;
        if backend.capabilities.bits & CAPABILITY == 0 {
            return unsupported();
        }
        let instance = backend.instance.as_ref().unwrap().clone();
        let physical = backend.physical;
        let properties = instance.physical_properties(physical);
        let family = properties
            .queues
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE))
            .ok_or(vk::Result::ERROR_INITIALIZATION_FAILED)?;
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family as u32)
            .queue_priorities(&[1.0])];
        let names = [ash::ext::external_memory_host::NAME.as_ptr()];
        let create = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&names);
        let device = unsafe { instance.native.create_device(physical, &create, None) }?;
        Ok(Self {
            device,
            limit: properties.native.limits.max_image_dimension2_d,
            alignment: alignment(&instance, physical) as usize,
            _instance: instance,
        })
    }
    pub(super) fn allocate(
        &self,
        format: Format,
        width: u32,
        height: u32,
    ) -> io::Result<Arc<dyn Image>> {
        if width == 0 || height == 0 || width.max(height) > self.limit {
            return Err(io::Error::from_raw_os_error(22));
        }
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(HANDLE);
        let info = vk::ImageCreateInfo::default()
            .push_next(&mut external)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::from_raw(format as i32))
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::LINEAR)
            .usage(usage());
        let image = unsafe { self.device.create_image(&info, None) }
            .map_err(|_| io::Error::from_raw_os_error(12))?;
        let layout = plane(&self.device, image);
        let req = unsafe { self.device.get_image_memory_requirements(image) };
        unsafe { self.device.destroy_image(image, None) };
        if layout.offset != 0 {
            return Err(io::Error::from_raw_os_error(95));
        }
        trames_graphics::Context.allocate_plane(
            format,
            width,
            height,
            layout.row_pitch,
            req.size,
            self.alignment,
        )
    }
}

pub(in crate::backend) struct Allocation {
    device: Arc<Device>,
    memory: vk::DeviceMemory,
    _mapping: trames_memory::SharedMapping,
}
impl Drop for Allocation {
    fn drop(&mut self) {
        // The dependent image is destroyed before its allocation, and the
        // mapping remains pinned until vkFreeMemory has returned.
        unsafe { self.device.native.free_memory(self.memory, None) }
    }
}
pub(super) fn bind(
    device: &Arc<Device>,
    object: &Object,
    memory: &Object,
    native: &dyn Image,
) -> Result<()> {
    let invalid_handle = vk::Result::ERROR_INVALID_EXTERNAL_HANDLE;
    let mut payload = memory.external.borrow_mut();
    let Some(Resource::Memory { allocation, .. }) = payload.as_deref_mut() else {
        return invalid();
    };
    if allocation.is_some() {
        return invalid();
    }
    let d = &device.native;
    let image = vk::Image::from_raw(object.raw);
    let req = unsafe { d.get_image_memory_requirements(image) };
    let actual = plane(d, image);
    let mapping = native.shared_mapping().ok_or(invalid_handle)?;
    let pointer = mapping.pointer().cast();
    let align = device.host_alignment;
    let available = mapping
        .allocation_len()
        .saturating_sub(mapping.allocation_offset()) as u64;
    let size = req
        .size
        .checked_next_multiple_of(align.max(1))
        .ok_or(invalid_handle)?;
    if actual.offset != 0
        || actual.row_pitch != native.info().pitch
        || !mapping.writable()
        || !align.is_power_of_two()
        || !(pointer as u64).is_multiple_of(align)
        || size > available
    {
        return Err(invalid_handle.into());
    }
    let mut props = vk::MemoryHostPointerPropertiesEXT::default();
    unsafe {
        (device
            .commands
            .external_host
            .fp()
            .get_memory_host_pointer_properties_ext)(d.handle(), HANDLE, pointer, &mut props)
        .result()
    }?;
    let index = memory.state.get() as u32;
    if req.memory_type_bits
        & props.memory_type_bits
        & device.external_image_memory_types
        & (1 << index)
        == 0
    {
        return Err(invalid_handle.into());
    }
    let mut import = vk::ImportMemoryHostPointerInfoEXT::default()
        .handle_type(HANDLE)
        .host_pointer(pointer);
    let mut flags = vk::MemoryAllocateFlagsInfo::default().flags(
        vk::MemoryAllocateFlags::from_raw(memory.allocation_flags.get()),
    );
    let mut info = vk::MemoryAllocateInfo::default()
        .allocation_size(size)
        .memory_type_index(index)
        .push_next(&mut import);
    if !flags.flags.is_empty() {
        info = info.push_next(&mut flags);
    }
    // The retained mapping owns the full aligned range, including row padding.
    let owner = Allocation {
        device: device.clone(),
        memory: unsafe { d.allocate_memory(&info, None) }?,
        _mapping: mapping,
    };
    unsafe { d.bind_image_memory(image, owner.memory, 0) }?;
    *allocation = Some(owner);
    Ok(())
}
