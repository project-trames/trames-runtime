// SPDX-License-Identifier: GPL-3.0-or-later
//! Dedicated imports of retained Android gralloc buffers.
use super::*;
pub(in crate::backend) const HANDLE: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::ANDROID_HARDWARE_BUFFER_ANDROID;
pub(in crate::backend) struct Allocation {
    device: Arc<Device>,
    memory: vk::DeviceMemory,
}
impl Drop for Allocation {
    fn drop(&mut self) {
        // Memory is a dependency of the VkImage and survives all recorded users.
        unsafe { self.device.native.free_memory(self.memory, None) }
    }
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
        .tiling(vk::ImageTiling::OPTIMAL)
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
}

pub(super) fn bind(
    device: &Arc<Device>,
    object: &Object,
    memory: &Object,
    native: &dyn trames_graphics::Image,
) -> Result<()> {
    let bad = vk::Result::ERROR_INVALID_EXTERNAL_HANDLE;
    let buffer = native.android_buffer().ok_or(bad)?;
    let mut payload = memory.external.borrow_mut();
    let Some(Resource::Memory { allocation, .. }) = payload.as_deref_mut() else {
        return invalid();
    };
    if allocation.is_some() || memory.allocation_flags.get() != 0 {
        return invalid();
    }
    let d = &device.native;
    let api = ash::android::external_memory_android_hardware_buffer::Device::new(
        &device.instance.native,
        d,
    );
    let mut format = vk::AndroidHardwareBufferFormatPropertiesANDROID::default();
    let mut props = vk::AndroidHardwareBufferPropertiesANDROID::default().push_next(&mut format);
    // SAFETY: this is the original buffer retained by the guest image file.
    unsafe { api.get_android_hardware_buffer_properties(buffer.as_ptr().cast(), &mut props) }?;
    let size = props.allocation_size;
    let types = props.memory_type_bits & device.external_image_memory_types;
    if types == 0
        || size < native.info().size
        || format.format.as_raw() != native.info().format as i32
    {
        return Err(bad.into());
    }
    // The guest selects a virtual device-local type. AHB imposes its own
    // type mask and allocation size, including vendor row and tail padding.
    let image = vk::Image::from_raw(object.raw);
    let mut import =
        vk::ImportAndroidHardwareBufferInfoANDROID::default().buffer(buffer.as_ptr().cast());
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(size)
        .memory_type_index(types.trailing_zeros())
        .push_next(&mut import)
        .push_next(&mut dedicated);
    let owned = Allocation {
        device: device.clone(),
        memory: unsafe { d.allocate_memory(&info, None) }?,
    };
    unsafe { d.bind_image_memory(image, owned.memory, 0) }?;
    *allocation = Some(owned);
    Ok(())
}
