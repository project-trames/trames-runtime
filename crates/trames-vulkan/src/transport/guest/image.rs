// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest gralloc owns descriptors. The display owns storage and only sees
//! the token retained by an open file, including transfers through Binder.
use super::*;
use trames_graphics::{Image, ImageInfo};
use trames_shared::{display_wire as wire, io, Published};

struct Plane {
    link: Connector,
    token: u64,
    info: ImageInfo,
    cpu: Published<Arc<dyn Image>>,
}
impl Drop for Plane {
    fn drop(&mut self) {
        let _ = self
            .link
            .display(wire::CLOSE, self.token, &mut [0; 16], &[]);
    }
}
// SAFETY: the token is retained for the file lifetime. CPU mappings refer
// only to guest-owned pages. No native pointer crosses the device boundary.
unsafe impl Image for Plane {
    fn info(&self) -> ImageInfo {
        self.info
    }
    fn display_token(&self) -> Option<u64> {
        Some(self.token)
    }
    fn cpu_source(
        &self,
        offset: u64,
        length: u64,
    ) -> io::Result<Arc<dyn trames_memory::PageBacking>> {
        if self.cpu.get().is_none() {
            let width = u32::try_from(self.info.pitch / self.info.format.bytes() as u64)
                .map_err(|_| io::Error::from_raw_os_error(75))?;
            #[allow(clippy::default_constructed_unit_structs)]
            let cpu = trames_graphics::Context::default().allocate(
                self.info.format,
                width,
                self.info.height,
            )?;
            let _ = self.cpu.set(cpu);
        }
        self.cpu.get().unwrap().cpu_source(offset, length)
    }
    fn cpu_access(&self, begin: bool) -> io::Result<()> {
        let Some(cpu) = self.cpu.get() else {
            return Ok(());
        };
        let mut bytes = Vec::new();
        let mut offset = 0;
        while offset < self.info.size {
            let len = (self.info.size - offset).min(65536) as usize;
            let mut args = [0; 16];
            args[0] = offset;
            args[1] = len as u64;
            if begin {
                let (_, mut reply) =
                    self.link
                        .display(wire::IMAGE_READ, self.token, &mut args, &[])?;
                if reply.len() != len {
                    return Err(io::Error::from_raw_os_error(5));
                }
                trames_graphics::plane_bytes(&**cpu, offset, &mut reply, true)?;
            } else {
                bytes.resize(len, 0);
                trames_graphics::plane_bytes(&**cpu, offset, &mut bytes, false)?;
                self.link
                    .display(wire::IMAGE_WRITE, self.token, &mut args, &bytes)?;
            }
            offset += len as u64;
        }
        Ok(())
    }
}

pub(super) fn invoke(
    link: &Connector,
    r: &Request<'_>,
    m: &mut dyn Buffers,
) -> Result<Submission, MemoryError> {
    let status = crate::android_image::invoke(
        m,
        r.operation,
        r.args,
        r.images.map(AsRef::as_ref),
        |format, width, height| {
            let mut args = [0; 16];
            args[..3].copy_from_slice(&[format as u64, width as u64, height as u64]);
            let (token, _) = link.display(wire::IMAGE_CREATE, 0, &mut args, &[])?;
            let info = ImageInfo {
                width,
                height,
                format,
                pitch: args[3],
                size: args[4],
            };
            Ok(Arc::new(Plane {
                link: link.clone(),
                token,
                info,
                cpu: Published::new(),
            }))
        },
    )?;
    Ok(Submission::Complete(status as i64 as u64))
}
