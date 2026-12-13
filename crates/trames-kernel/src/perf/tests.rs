// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

struct Image {
    base: u64,
    data: [u8; 4096],
    block: bool,
    read: usize,
    write: Result<(), Failure<u64>>,
}
impl Image {
    fn new(base: u64, size: u32) -> (Self, Input) {
        let mut data = [0; 4096];
        data[0] = 1;
        data[4..8].copy_from_slice(&size.to_le_bytes());
        data[8] = 6;
        (
            Self {
                base,
                data,
                block: true,
                read: 0,
                write: Ok(()),
            },
            Input::new([base, 0, 0, 0, 0, 0]),
        )
    }
}
impl UserMemory for Image {
    type Fault = u64;
    fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<u64>> {
        assert!(at % 4096 + bytes.len() as u64 <= 4096);
        if self.block && at >= 0x2000 {
            return Err(Failure::Page(at));
        }
        let offset = (at - self.base) as usize;
        bytes.copy_from_slice(&self.data[offset..offset + bytes.len()]);
        self.read += bytes.len();
        Ok(())
    }
    fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u64>> {
        assert_eq!(at, self.base + 4);
        self.write.clone()?;
        self.data[4..8].copy_from_slice(bytes);
        Ok(())
    }
}
#[test]
fn preserve_split_size_and_completed_body_or_tail() {
    for (base, size) in [(0x1ffa, 136), (0x1ff0, 136), (0x1f68, 4096)] {
        let (mut m, mut call) = Image::new(base, size);
        assert_eq!(call.progress(&mut m).unwrap_err(), Failure::Page(0x2000));
        if base == 0x1ffa {
            m.data[4] = 63;
        } else {
            m.data[8] = 9;
            m.data[140] = 1;
        }
        m.block = false;
        assert_eq!(call.progress(&mut m).unwrap().into_fields().config, 6);
        assert_eq!(m.read, size as usize + 4);
    }
}
#[test]
fn bad_size_and_nonzero_extension_retry_only_the_hint() {
    for size in [63, 4097, 137] {
        let (mut m, mut call) = Image::new(0x1000, size);
        m.data[136] = 1;
        m.write = Err(Failure::Page(0x1004));
        assert_eq!(call.progress(&mut m).unwrap_err(), Failure::Page(0x1004));
        let reads = m.read;
        m.data[4..8].copy_from_slice(&64u32.to_le_bytes());
        m.write = if size == 63 {
            Err(Failure::Error(14))
        } else {
            Ok(())
        };
        assert_eq!(call.progress(&mut m).unwrap_err(), Failure::Error(7));
        assert_eq!(m.read, reads);
        assert_eq!(m.data[4], if size == 63 { 64 } else { 136 });
    }
}
#[test]
fn flags_precede_memory_and_legacy_size_zero_ignores_later_fields() {
    let (mut m, mut call) = Image::new(0x1000, 0);
    m.data[110] = 1;
    assert_eq!(
        Input::new([0, 0, 0, 0, 16, 0])
            .progress(&mut m)
            .unwrap_err(),
        Failure::Error(22)
    );
    assert_eq!(m.read, 0);
    assert_eq!(call.progress(&mut m).unwrap().into_fields().config, 6);
    assert_eq!(m.read, 68);
    for (offset, value, error) in [(0, 0, 2), (8, 7, 2), (32, 32, 22), (52, 1, 95)] {
        let (mut m, mut call) = Image::new(0x1000, 136);
        m.data[offset] = value;
        assert_eq!(call.progress(&mut m).unwrap_err(), Failure::Error(error));
    }
}
#[test]
fn scope_separates_output_group_and_cpu_binding() {
    let parse = |pid, cpu, flags| Scope::parse([0, pid, cpu, 3, flags, 0], 4);
    let any = u64::MAX;
    assert_eq!(parse(77, any, 0).unwrap().target, Target::Task(77));
    assert_eq!(parse(0, any, 0).unwrap().target, Target::Caller);
    assert_eq!(parse(any, 2, 0).unwrap().target, Target::Cpu);
    assert_eq!(
        parse(7, 3, 15),
        Ok(Scope {
            target: Target::Cgroup(7),
            cpu: Some(3),
            group: Some(3),
            leader: false,
            output: true,
            cloexec: true
        })
    );
    for (pid, cpu, flags) in [
        (any, any, 0),
        (any, 0, 4),
        (0, any, 4),
        (0, 4, 0),
        (0, 1, 16),
    ] {
        assert_eq!(parse(pid, cpu, flags), Err(22));
    }
}
