// SPDX-License-Identifier: GPL-3.0-or-later
//! Native device controls use the caller's original live Files authority.
use trames_memory::{CpuMemory, MemoryError};
use trames_vfs::NativeEvents;

/// Per-deployment device endpoints. Fork and exec retain access to the
/// providers, while the handles themselves belong to the original mm.
#[cfg(target_os = "none")]
#[derive(Clone, Default)]
pub struct Media {
    pub audio: Option<alloc::sync::Arc<dyn trames_audio::Device>>,
    pub video: Option<alloc::sync::Arc<dyn trames_video::Device>>,
}
#[cfg(target_os = "none")]
impl Media {
    pub(super) fn audio_context(&self, granted: u64) -> trames_audio::Context {
        self.audio
            .as_ref()
            .map(|d| trames_audio::Context::with_device(granted, d.clone()))
            .unwrap_or_default()
    }
    pub(super) fn video_context(&self) -> trames_video::Context {
        self.video
            .as_ref()
            .map(|d| trames_video::Context::with_device(d.clone()))
            .unwrap_or_default()
    }
}

#[derive(Clone)]
pub(super) struct Audio {
    pub context: trames_audio::Context,
    pub events: NativeEvents,
}
fn notification(
    events: Option<&NativeEvents>,
    memory: &impl CpuMemory,
    address: u64,
) -> Result<Option<alloc::sync::Arc<dyn Fn() + Send + Sync>>, MemoryError> {
    // Preserve the original FD lookup before reading the rest of the record.
    let fd = memory.read_u64(address)?;
    Ok(u32::try_from(fd)
        .ok()
        .and_then(|fd| events?.event(fd).ok())
        .map(|event| {
            alloc::sync::Arc::new(move || event.notify())
                as alloc::sync::Arc<dyn Fn() + Send + Sync>
        }))
}
struct AudioNotification(trames_vfs::NativeEvent);
impl trames_audio::Notification for AudioNotification {
    fn notify(&self) {
        self.0.notify()
    }
    fn register(
        &self,
        source: alloc::sync::Weak<dyn trames_shared::ReadinessDriver>,
    ) -> trames_shared::io::Result<()> {
        self.0.attach_source(source);
        Ok(())
    }
}
pub(super) fn audio(
    context: &trames_audio::Context,
    events: Option<&NativeEvents>,
    memory: &mut impl CpuMemory,
    op: u64,
    address: u64,
    size: u64,
) -> Result<u64, MemoryError> {
    let notify = if op == trames_audio::OPEN && size == 128 {
        let fd = memory.read_u64(address)?;
        let Some(event) = u32::try_from(fd).ok().and_then(|fd| events?.event(fd).ok()) else {
            return Ok((-22i64) as u64);
        };
        Some(alloc::sync::Arc::new(AudioNotification(event)) as trames_audio::Notify)
    } else {
        None
    };
    context.invoke(memory, op, address, size, notify)
}
/// Keep ARM's original access path; amd64 applies the same compile-selected
/// user view used by syscalls, including pointers nested in the audio record.
pub(super) fn audio_for_guest(
    context: &trames_audio::Context,
    events: Option<&NativeEvents>,
    memory: &mut impl CpuMemory,
    op: u64,
    address: u64,
    size: u64,
) -> Result<u64, MemoryError> {
    use trames_memory::UserAbi;
    trames_kernel::GuestAbi::with_user(memory, |memory| {
        audio(context, events, memory, op, address, size)
    })
}
pub(super) fn video(
    context: &trames_video::Context,
    events: Option<&NativeEvents>,
    images: Option<&alloc::sync::Arc<dyn trames_graphics::ImageFds>>,
    memory: &mut impl CpuMemory,
    op: u64,
    address: u64,
    size: u64,
) -> Result<u64, MemoryError> {
    if matches!(
        op,
        trames_video::EXPORT_FRAME | trames_video::ALLOCATE_IMAGE
    ) {
        return crate::video::image_call(
            context,
            &**images.expect("native image FD authority"),
            memory,
            op,
            address,
            size,
        );
    }
    let notify = if op == trames_video::CREATE_SURFACE && size == 128 {
        let Some(notify) = notification(events, memory, address)? else {
            return Ok((-22i64) as u64);
        };
        Some(notify)
    } else {
        None
    };
    context.invoke(memory, op, address, size, notify)
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    use trames_vfs::{Vfs, O_NONBLOCK};
    #[test]
    fn late_device_notification_uses_original_event_and_preserves_fd_before_record_fault_order() {
        let mut vfs = Vfs::default();
        let events = vfs.native_events();
        let factory = vfs.descriptor_factory();
        let fd = std::thread::spawn(move || factory.eventfd(0, O_NONBLOCK).unwrap())
            .join()
            .unwrap();
        let original = vfs.direct_descriptors().get(fd).unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x1ff8, (fd as u64).to_le_bytes())
            .unwrap();
        let notify = notification(Some(&events), &memory, 0x1ff8)
            .unwrap()
            .unwrap();
        vfs.close(fd).unwrap();
        assert_eq!(vfs.eventfd(77, 0).unwrap(), fd);
        std::thread::spawn(move || notify()).join().unwrap();
        assert_eq!(original.read(8).unwrap(), 1u64.to_le_bytes());
        assert_eq!(vfs.read(fd, 8).unwrap(), 77u64.to_le_bytes());
        let video = trames_video::Context::default();
        memory
            .write_array(0x1ff8, (u32::MAX as u64).to_le_bytes())
            .unwrap();
        assert_eq!(
            super::video(
                &video,
                Some(&events),
                None,
                &mut memory,
                trames_video::CREATE_SURFACE,
                0x1ff8,
                128
            )
            .unwrap() as i64,
            -22
        );
        memory
            .write_array(0x1ff8, (fd as u64).to_le_bytes())
            .unwrap();
        assert!(super::video(
            &video,
            Some(&events),
            None,
            &mut memory,
            trames_video::CREATE_SURFACE,
            0x1ff8,
            128
        )
        .is_err());
        assert!(!vfs.has_native_event_sources());
    }
}

#[cfg(all(test, feature = "guest-amd64"))]
mod amd64_tests {
    use super::*;
    #[test]
    fn audio_record_uses_native_pointer_bounds_and_queries_capabilities() {
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x1000, 4096, trames_memory::Permissions::RW)
            .unwrap();
        let context = trames_audio::Context::new(1);
        assert_eq!(
            audio_for_guest(&context, None, &mut memory, 0, 0x1000, 128),
            Ok(1)
        );
        assert!(
            audio_for_guest(&context, None, &mut memory, 0, 0xab00_0000_0000_1000, 128).is_err()
        );
        assert_eq!(
            audio_for_guest(&context, None, &mut memory, 0, 0x1000, 127),
            Ok((-22i64) as u64)
        );
    }
}
