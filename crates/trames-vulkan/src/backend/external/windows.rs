// SPDX-License-Identifier: GPL-3.0-or-later
//! Import retained D3D11 decoder planes and Android display targets.
//! No Win32 handle, Vulkan allocation or native pitch is sent over the wire.
use super::*;

const HANDLE: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE;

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

pub(in crate::backend) fn supports(instance: &Instance, physical: vk::PhysicalDevice) -> bool {
    if !instance.queries2 {
        return false;
    }
    [vk::Format::R8_UNORM, vk::Format::R8G8_UNORM]
        .into_iter()
        .all(|format| {
            let mut handle =
                vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(HANDLE);
            let input = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(format)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .push_next(&mut handle);
            let mut external = vk::ExternalImageFormatProperties::default();
            let mut output = vk::ImageFormatProperties2::default().push_next(&mut external);
            unsafe {
                instance
                    .query_commands
                    .get_physical_device_image_format_properties2(physical, &input, &mut output)
            }
            .is_ok()
                && external
                    .external_memory_properties
                    .external_memory_features
                    .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        })
}

pub(super) fn bind(
    device: &Arc<Device>,
    object: &Object,
    memory: &Object,
    native: &dyn trames_graphics::Image,
    shape: graphics::ImageShape,
    layout: &ImageLayout,
) -> Result<vk::Image> {
    let d = &device.native;
    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
    unsafe {
        device
            .instance
            .query_commands
            .get_physical_device_properties2(device.physical, &mut props)
    };
    if id.device_luid_valid == 0
        || !matches!(
            shape.format,
            vk::Format::R8_UNORM
                | vk::Format::R8G8_UNORM
                | vk::Format::R8G8B8A8_UNORM
                | vk::Format::B8G8R8A8_UNORM
        )
    {
        return Err(vk::Result::ERROR_INVALID_EXTERNAL_HANDLE.into());
    }
    // SAFETY: this LUID is the consuming adapter. Texture retains the frame
    // that owns the shared NT handle until vkAllocateMemory returns.
    let texture =
        unsafe { native.native_texture(trames_graphics::NativeDevice::D3D11(id.device_luid)) }
            .map_err(|_| vk::Result::ERROR_INVALID_EXTERNAL_HANDLE)?;
    let trames_graphics::NativeHandle::D3D11Texture(handle) = texture.native_handle() else {
        return Err(vk::Result::ERROR_INVALID_EXTERNAL_HANDLE.into());
    };
    let api = ash::khr::external_memory_win32::Device::new(&device.instance.native, d);
    let mut properties = vk::MemoryWin32HandlePropertiesKHR::default();
    unsafe { api.get_memory_win32_handle_properties(HANDLE, handle as isize, &mut properties) }?;
    let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(HANDLE);
    let create = vk::ImageCreateInfo::default()
        .push_next(&mut external)
        .image_type(vk::ImageType::TYPE_2D)
        .format(shape.format)
        .extent(vk::Extent3D {
            width: shape.width,
            height: shape.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::from_raw(object.flags))
        .sharing_mode(if layout.families.is_empty() {
            vk::SharingMode::EXCLUSIVE
        } else {
            vk::SharingMode::CONCURRENT
        })
        .queue_family_indices(&layout.families)
        .flags(vk::ImageCreateFlags::from_raw(object.image_flags.get()));
    let mut payload = memory.external.borrow_mut();
    let Some(Resource::Memory { allocation, .. }) = payload.as_deref_mut() else {
        return invalid();
    };
    if allocation.is_some() {
        return invalid();
    }
    let image = unsafe { d.create_image(&create, None) }?;
    let allocate = || -> Result<Allocation> {
        let req = unsafe { d.get_image_memory_requirements(image) };
        let types =
            req.memory_type_bits & properties.memory_type_bits & device.external_image_memory_types;
        if types == 0 {
            return Err(vk::Result::ERROR_INVALID_EXTERNAL_HANDLE.into());
        }
        let mut import = vk::ImportMemoryWin32HandleInfoKHR::default()
            .handle_type(HANDLE)
            .handle(handle as isize);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(types.trailing_zeros())
            .push_next(&mut import)
            .push_next(&mut dedicated);
        let allocation = Allocation {
            device: device.clone(),
            memory: unsafe { d.allocate_memory(&info, None) }?,
        };
        unsafe { d.bind_image_memory(image, allocation.memory, 0) }?;
        Ok(allocation)
    };
    match allocate() {
        Ok(value) => *allocation = Some(value),
        Err(error) => {
            unsafe { d.destroy_image(image, None) };
            return Err(error);
        }
    }
    Ok(image)
}
