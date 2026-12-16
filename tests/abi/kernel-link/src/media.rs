// SPDX-License-Identifier: GPL-3.0-or-later
//! Transport fixtures use production Session records, VFS, memory and events.
use crate::devices::{self, Audio, Media};
use alloc::{boxed::Box, sync::Arc};
use trames_audio::{Device, Notify, Parameters, Pcm, Samples};
use trames_graphics::Format;
use trames_memory::{Memory, Permissions, PAGE_SIZE};
use trames_shared::state::Slot;
use trames_vfs::{Vfs, O_NONBLOCK};
use trames_video::{Completion, Decoder, Submission};

const REQUEST: u64 = 0x1000;
const DATA: u64 = 0x2000;
const OUT: u64 = 0x3000;
fn record(memory: &mut Memory, args: &[u64]) {
    let mut bytes = [0; 128];
    for (slot, arg) in bytes.chunks_exact_mut(8).zip(args) {
        slot.copy_from_slice(&arg.to_le_bytes());
    }
    memory.write(REQUEST, &bytes).unwrap();
}

struct Sound;
struct Stream(Notify, u64);
impl Device for Sound {
    fn capabilities(&self) -> u64 {
        3
    }
    fn open(&self, p: Parameters, notify: Notify) -> Result<Box<dyn Pcm>, i64> {
        assert!(!crate::PREEMPT.disabled());
        assert!(p.rate == 48000 && p.channels == 2 && !p.float32);
        assert!(p.period_frames == 240 && p.buffer_frames == 960);
        Ok(Box::new(Stream(notify, 0)))
    }
}
impl Pcm for Stream {
    fn control(&mut self, op: u64) -> i64 {
        self.1 = op;
        0
    }
    fn status(&self) -> Result<[u64; 8], i64> {
        Ok([self.1; 8])
    }
    fn transfer(&mut self, samples: Samples<'_>) -> i64 {
        assert!(!crate::PREEMPT.disabled());
        match samples {
            Samples::Capture(bytes) => {
                bytes.fill(61);
                match self.1 {
                    4 => return 3,
                    5 => return bytes.len() as i64 + 4,
                    _ => {}
                }
            }
            Samples::Playback(bytes) => assert!(bytes == [61; 4]),
        }
        self.0.notify();
        4
    }
}
fn sound(media: &Media, vfs: &mut Vfs, memory: &mut Memory) {
    let fd = vfs.eventfd(0, O_NONBLOCK).unwrap();
    let original = vfs.direct_descriptors().get(fd).unwrap();
    let audio = Audio {
        context: media.audio_context(2),
        events: vfs.native_events(),
    };
    let call = |ctx: &trames_audio::Context, mem: &mut Memory, op, args: &[u64]| {
        record(mem, args);
        devices::audio_for_guest(ctx, Some(&audio.events), mem, op, REQUEST, 128).unwrap() as i64
    };
    assert_eq!(call(&Media::default().audio_context(3), memory, 0, &[]), 0);
    let ctx = &audio.context;
    assert_eq!(call(ctx, memory, 0, &[]), 2);
    let mut open = [fd as u64, 0, 48000, 2, 0, 240, 960];
    assert_eq!(call(ctx, memory, 1, &open), -13);
    open[1] = 1;
    let id = call(ctx, memory, 1, &open) as u64;
    assert_eq!(id, 1);
    vfs.close(fd).unwrap();
    assert_eq!(vfs.eventfd(77, O_NONBLOCK).unwrap(), fd);
    for op in [4, 5] {
        assert_eq!(call(ctx, memory, op, &[id]), 0);
        assert_eq!(call(ctx, memory, 6, &[id, DATA, 2]), -5);
        assert_eq!(memory.read_u64(DATA).unwrap(), 0);
    }
    assert_eq!(call(ctx, memory, 8, &[id, 1]), 0);
    assert_eq!(call(ctx, memory, 7, &[id, OUT]), 0);
    assert_eq!(memory.read_u64(OUT).unwrap(), 8);
    assert_eq!(call(ctx, memory, 8, &[id, 0]), 0);
    assert_eq!(call(ctx, memory, 6, &[id, DATA, 2]), 1);
    assert_eq!(
        memory.read_array::<8>(DATA).unwrap(),
        [61, 61, 61, 61, 0, 0, 0, 0]
    );
    assert_eq!(original.read(8).unwrap(), 1u64.to_le_bytes());
    assert_eq!(vfs.read(fd, 8).unwrap(), 77u64.to_le_bytes());
    assert_eq!(call(ctx, memory, 2, &[id]), 0);
    assert_eq!(call(ctx, memory, 2, &[id]), -2);
    let output = media.audio_context(1);
    open[1] = 0;
    let handle = call(&output, memory, 1, &open) as u64;
    assert_eq!(call(&output, memory, 6, &[handle, DATA, 1]), 1);
    assert_eq!(vfs.read(fd, 8).unwrap(), 1u64.to_le_bytes());
    vfs.close(fd).unwrap();
}

#[derive(Default)]
struct Codec(Arc<Slot<Option<Completion>>>);
impl trames_video::Device for Codec {
    fn capabilities(&self) -> u64 {
        1
    }
    fn open(&self, w: u32, h: u32, codec: u32) -> Result<Arc<dyn Decoder>, i64> {
        assert_eq!((w, h, codec), (4, 2, 0));
        Ok(Arc::new(Codec(self.0.clone())))
    }
}
impl Decoder for Codec {
    fn submit(&self, packet: Submission, done: Completion) {
        assert!(!crate::PREEMPT.disabled());
        assert_eq!(packet.configuration, [1]);
        assert!(packet.pps == [2] || packet.pps.is_empty());
        assert_eq!(packet.data, [3, 4]);
        assert!(self.0.replace(Some(done)).is_none());
    }
}
fn pictures(media: &Media, codec: &Codec, vfs: &mut Vfs, memory: &mut Memory) {
    let fd = vfs.eventfd(0, O_NONBLOCK).unwrap();
    let original = vfs.direct_descriptors().get(fd).unwrap();
    let ctx = media.video_context();
    let events = vfs.native_events();
    let images = vfs.image_fds();
    let call = |mem: &mut Memory, op, args: &[u64]| {
        record(mem, args);
        devices::video(&ctx, Some(&events), Some(&images), mem, op, REQUEST, 128).unwrap() as i64
    };
    assert_eq!(call(memory, 0, &[]), 1);
    assert_eq!(call(memory, 1, &[4, 2, 1]), -95);
    let decoder = call(memory, 1, &[4, 2, 0]) as u64;
    let surface = call(memory, 3, &[fd as u64, 4, 2]) as u64;
    assert_eq!((decoder, surface), (1, 2));
    memory.write(DATA, &[1, 2, 3, 4]).unwrap();
    let packet = [decoder, surface, DATA, 1, DATA + 1, 1, DATA + 2, 2];
    assert_eq!(call(memory, 5, &packet), 0);
    assert_eq!(call(memory, 5, &packet), -11);
    assert_eq!(call(memory, 6, &[surface]), -11);
    let y = ctx.allocate_image(Format::R8, 4, 2).unwrap();
    let uv = ctx.allocate_image(Format::Rg8, 2, 1).unwrap();
    let page = y.cpu_pages(0, PAGE_SIZE).unwrap().pop().unwrap();
    page.write(0, &[1, 2, 3, 4]).unwrap();
    page.write(y.info().pitch as usize, &[5, 6, 7, 8]).unwrap();
    uv.cpu_pages(0, PAGE_SIZE).unwrap()[0]
        .write(0, &[9, 10, 11, 12])
        .unwrap();
    codec.0.take().unwrap().finish(Ok([y, uv]));
    assert_eq!(original.read(8).unwrap(), 1u64.to_le_bytes());
    assert_eq!(call(memory, 6, &[surface]), 0);
    assert_eq!(call(memory, 7, &[surface, DATA, 11, OUT]), -22);
    assert_eq!(call(memory, 7, &[surface, DATA, 12, OUT]), 0);
    assert_eq!(
        memory.read_array::<12>(DATA).unwrap(),
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
    );
    assert_eq!(memory.read_u64(OUT).unwrap(), 4);
    assert_eq!(memory.read_u64(OUT + 8).unwrap(), 2);
    assert_eq!(call(memory, 8, &[surface, OUT]), 0);
    let first = memory.read_u64(OUT + 16).unwrap() as u32;
    let second = memory.read_u64(OUT + 24).unwrap() as u32;
    let alias = images
        .lookup(first)
        .unwrap()
        .cpu_pages(0, PAGE_SIZE)
        .unwrap();
    assert!(Arc::ptr_eq(
        &page.shared_page().unwrap(),
        &alias[0].shared_page().unwrap()
    ));
    images.close(first);
    images.close(second);
    let complete = [decoder, surface, DATA, 1, DATA + 2, 2];
    assert_eq!(call(memory, 9, &complete), 0);
    drop(codec.0.take().unwrap());
    assert_eq!(original.read(8).unwrap(), 1u64.to_le_bytes());
    assert_eq!(call(memory, 6, &[surface]), -5);
    assert_eq!(call(memory, 5, &packet), 0);
    assert_eq!(call(memory, 4, &[surface]), 0);
    assert_eq!(call(memory, 2, &[decoder]), 0);
    vfs.close(fd).unwrap();
    assert_eq!(vfs.eventfd(13, O_NONBLOCK).unwrap(), fd);
    codec.0.take().unwrap().finish(Err(-5));
    assert_eq!(original.read(8).unwrap(), 1u64.to_le_bytes());
    assert_eq!(vfs.read(fd, 8).unwrap(), 13u64.to_le_bytes());
    let mut bytes = [0; 4];
    alias[0].read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [1, 2, 3, 4]);
    // The test allocator is only 16 MiB. Mapping the tail of a 4 GiB plane
    // must allocate neither a contiguous buffer nor an eager per-page table.
    assert_eq!(call(memory, 10, &[Format::R8 as u64, 65536, 65536, OUT]), 0);
    let image_fd = memory.read_u64(OUT).unwrap() as u32;
    let image = images.lookup(image_fd).unwrap();
    let size = 1u64 << 32;
    assert_eq!(image.info().size, size);
    assert!(image.cpu_pages(size, PAGE_SIZE).is_err());
    let tail = image.cpu_pages(size - PAGE_SIZE, PAGE_SIZE).unwrap();
    tail[0].write(4095, &[9]).unwrap();
    assert!(tail[0].next_page(u64::MAX).is_err());
    images.close(image_fd);
    vfs.close(fd).unwrap();
}
pub fn probe() {
    let mut memory = Memory::default();
    memory.map(REQUEST, 3 * PAGE_SIZE, Permissions::RW).unwrap();
    let mut vfs = Vfs::default();
    let codec = Arc::new(Codec::default());
    let media = Media {
        audio: Some(Arc::new(Sound)),
        video: Some(codec.clone()),
    };
    sound(&media, &mut vfs, &mut memory);
    pictures(&media, &codec, &mut vfs, &mut memory);
}
