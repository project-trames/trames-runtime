// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the original registry, including wrappers left by another deployment.
use trames_accel::{
    native::{self, Error, Registry},
    streams,
};
use trames_memory::{Memory, Permissions, PAGE_SIZE};

fn code(memory: &mut Memory, start: u64, module: u64, function: u64) -> u64 {
    let words = [
        0xd2800010 | ((module as u32 & 0xffff) << 5),
        0xf2a00030,
        0xd2800011 | (function as u32) << 5,
        native::INSTRUCTION,
        0xd65f03c0,
    ];
    for (i, word) in words.into_iter().enumerate() {
        memory
            .write_array(start + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    start + 12
}
pub fn probe() {
    let mut memory = Memory::default();
    memory.map(0x1000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let copy = code(&mut memory, 0x1000, native::PROFILE, 1);
    let fill = code(&mut memory, 0x1020, native::PROFILE, 3);
    let len = code(&mut memory, 0x1040, native::PROFILE, 5);
    let stream = code(&mut memory, 0x1060, streams::PROFILE, 1);
    let parse = code(&mut memory, 0x1080, native::PROFILE, 32);
    let host_profiles = [
        (trames_accel::allocator::PROFILE, 1),
        (trames_accel::compute::PROFILE, 4),
        (trames_accel::numeric::PROFILE, 1),
        (trames_accel::integer::PROFILE, 1),
        (trames_accel::glibc::PROFILE, 1),
        (trames_accel::bionic::PROFILE, 9),
    ];
    for (index, (module, f)) in host_profiles.into_iter().enumerate() {
        code(&mut memory, 0x1100 + index as u64 * 32, module, f);
    }
    #[cfg(target_arch = "x86_64")]
    {
        let bytes = trames_execution::x86_64_native::stub(native::AUDIO_PROFILE as u32, 1);
        memory.write(0x1ff3, &bytes).unwrap();
    }
    #[cfg(target_arch = "aarch64")]
    code(&mut memory, 0x1ff4, native::AUDIO_PROFILE, 1);
    memory
        .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
        .unwrap();
    memory.write(0x3ffd, b"across\0").unwrap();
    let copied = registry
        .invoke(&mut memory, copy, native::PROFILE, 1, [0x3100, 0x3ffd, 7])
        .unwrap();
    assert!(!copied.fallback && copied.value == 0x3100);
    assert_eq!(&memory.read_array::<7>(0x3100).unwrap(), b"across\0");
    let size = registry
        .invoke(&mut memory, len, native::PROFILE, 5, [0x3ffd, 0, 0])
        .unwrap();
    assert!(!size.fallback && size.value == 6);
    let result = registry
        .invoke(&mut memory, fill, native::PROFILE, 3, [0x3100, 0x5a, 7])
        .unwrap();
    assert!(!result.fallback && memory.read_array::<7>(0x3100).unwrap() == [0x5a; 7]);
    assert_eq!(native::FEATURES, (1u64 << 30) - 1);
    assert!(
        registry
            .invoke(&mut memory, parse, native::PROFILE, 32, [0; 3])
            .unwrap()
            .fallback
    );
    for (index, (module, f)) in host_profiles.into_iter().enumerate() {
        let result = registry
            .invoke(&mut memory, 0x110c + index as u64 * 32, module, f, [0; 3])
            .unwrap();
        assert!(result.fallback);
    }
    assert!(
        registry
            .invoke(&mut memory, stream, streams::PROFILE, 1, [0; 3])
            .unwrap()
            .fallback
    );
    let post = registry
        .invoke(&mut memory, stream, streams::PROFILE, 1, [0, 1, 313])
        .unwrap();
    assert!(!post.fallback && post.value == 313);
    assert!(matches!(
        registry.invoke(&mut memory, parse, native::PROFILE, 31, [0; 3]),
        Err(Error::InvalidEntry)
    ));
    #[cfg(target_arch = "x86_64")]
    let authorize = |r: &mut Registry, m: &Memory| {
        r.authorize_stateful_amd64(m, 0x1fff, native::AUDIO_PROFILE, 1)
    };
    #[cfg(target_arch = "aarch64")]
    let authorize =
        |r: &mut Registry, m: &Memory| r.authorize_stateful(m, 0x2000, native::AUDIO_PROFILE, 1);
    authorize(&mut registry, &memory).unwrap();
    authorize(&mut registry, &memory).unwrap();
    memory.protect(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    assert!(authorize(&mut registry, &memory).is_err());
    let mut digest = trames_accel::Registry {
        enabled: true,
        ..Default::default()
    };
    assert_eq!(
        digest.sha256(b"abc").unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}
