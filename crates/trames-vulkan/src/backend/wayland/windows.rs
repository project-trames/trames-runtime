// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable, GPU-copied external frames. Guest swapchain storage stays on its
//! original device/queue. Each exported snapshot transfers ownership once and
//! is never overwritten; presentation leases retain it through consumer reads.
use super::*;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
pub(super) struct Export {
    pub info: trames_graphics::Win32Image,
    _handle: OwnedHandle,
}
impl Export {
    pub fn new(
        device: &Device,
        memory: vk::DeviceMemory,
        size: u64,
        memory_type: u32,
        width: u32,
        height: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<Self> {
        let loader =
            ash::khr::external_memory_win32::Device::new(&device.instance.native, &device.native);
        let handle = unsafe {
            loader.get_memory_win32_handle(
                &vk::MemoryGetWin32HandleInfoKHR::default()
                    .memory(memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_WIN32),
            )
        }?;
        // NT handle is caller owned. The frame owns both it and the allocation.
        let owner = unsafe { OwnedHandle::from_raw_handle(handle as _) };
        let mut id = vk::PhysicalDeviceIDProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
        unsafe {
            device
                .instance
                .query_commands
                .get_physical_device_properties2(device.physical, &mut properties)
        };
        if id.device_luid_valid == 0 {
            return unsupported();
        }
        Ok(Self {
            info: trames_graphics::Win32Image {
                handle: handle as usize,
                size,
                memory_type,
                width,
                height,
                format: vk::Format::B8G8R8A8_UNORM.as_raw() as u32,
                usage: usage.as_raw(),
                device_uuid: id.device_uuid,
                driver_uuid: id.driver_uuid,
                luid: id.device_luid,
            },
            _handle: owner,
        })
    }
}
pub(super) struct Commands {
    device: Arc<Device>,
    pool: vk::CommandPool,
    pub raw: vk::CommandBuffer,
}
impl Drop for Commands {
    fn drop(&mut self) {
        unsafe { self.device.native.destroy_command_pool(self.pool, None) };
    }
}
pub(super) fn snapshot(
    backend: &Backend,
    device: &Arc<Device>,
    queue: vk::Queue,
    source: &Arc<NativeImage>,
) -> Result<(Arc<NativeImage>, Commands)> {
    let destination = NativeImage::allocate_impl(
        backend,
        device.clone(),
        source.width,
        source.height,
        (vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED).as_raw(),
        true,
    )?;
    let family = backend
        .queues
        .values()
        .find(|(q, _, _)| *q == queue)
        .map(|(_, f, _)| *f)
        .ok_or(Failure::Vk(vk::Result::ERROR_INITIALIZATION_FAILED))?;
    let d = &device.native;
    let pool = unsafe {
        d.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(family),
            None,
        )
    }?;
    let mut commands = Commands {
        device: device.clone(),
        pool,
        raw: vk::CommandBuffer::null(),
    };
    let cmd = unsafe {
        d.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1),
        )
    }?[0];
    commands.raw = cmd;
    unsafe {
        d.begin_command_buffer(
            cmd,
            &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
        )
    }?;
    let range = vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1);
    let src = vk::ImageMemoryBarrier::default()
        .image(source.image)
        .old_layout(vk::ImageLayout::GENERAL)
        .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
        .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(range);
    let dst = vk::ImageMemoryBarrier::default()
        .image(destination.image)
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(range);
    let layers = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .layer_count(1);
    unsafe {
        d.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[src, dst],
        );
        d.cmd_copy_image(
            cmd,
            source.image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            destination.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[vk::ImageCopy::default()
                .src_subresource(layers)
                .dst_subresource(layers)
                .extent(vk::Extent3D {
                    width: source.width,
                    height: source.height,
                    depth: 1,
                })],
        );
        d.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[
                src.old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE),
                dst.old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty())
                    .src_queue_family_index(family)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL),
            ],
        );
        d.end_command_buffer(cmd)
    }?;
    Ok((destination, commands))
}
