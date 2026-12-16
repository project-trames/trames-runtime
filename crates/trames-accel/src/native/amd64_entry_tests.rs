// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::Permissions;
#[test]
fn amd64_media_stub_checks_unaligned_cross_page_bytes_and_live_permissions() {
    for offset in [0, 1, 2, 3, 4096 - 13, 4096 - 16] {
        let mut memory = Memory::default();
        memory.map(0x1000, 8192, Permissions::RW).unwrap();
        let start = 0x1000 + offset;
        memory
            .write(
                start,
                &trames_execution::x86_64_native::stub(AUDIO_PROFILE as u32, 1),
            )
            .unwrap();
        memory.protect(0x1000, 8192, Permissions::RX).unwrap();
        let mut registry = Registry::default();
        for _ in 0..3 {
            registry
                .authorize_stateful_amd64(&memory, start + 12, AUDIO_PROFILE, 1)
                .unwrap();
        }
        assert_eq!(registry.metrics.validation_hits, 2);
        memory.protect(0x1000, 8192, Permissions::R).unwrap();
        assert!(matches!(
            registry.authorize_stateful_amd64(&memory, start + 12, AUDIO_PROFILE, 1),
            Err(Error::InvalidEntry)
        ));
        memory.protect(0x1000, 8192, Permissions::RW).unwrap();
        memory.write(start + 16, &[0x90]).unwrap();
        memory.protect(0x1000, 8192, Permissions::RX).unwrap();
        assert!(matches!(
            registry.authorize_stateful_amd64(&memory, start + 12, AUDIO_PROFILE, 1),
            Err(Error::InvalidEntry)
        ));
    }
}
#[test]
fn architecture_cache_hits_never_authorize_the_other_instruction_layout() {
    let mut memory = Memory::default();
    memory.map(0x1000, 4096, Permissions::RW).unwrap();
    for (i, word) in [
        0xd2800110u32,
        0xf2a00030,
        0xd2800031,
        INSTRUCTION,
        0xd65f03c0,
    ]
    .into_iter()
    .enumerate()
    {
        memory
            .write_array(0x1000 + 4 * i as u64, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, 4096, Permissions::RX).unwrap();
    let mut registry = Registry::default();
    registry
        .authorize_stateful(&memory, 0x100c, AUDIO_PROFILE, 1)
        .unwrap();
    assert!(matches!(
        registry.authorize_stateful_amd64(&memory, 0x100c, AUDIO_PROFILE, 1),
        Err(Error::InvalidEntry)
    ));
    memory.protect(0x1000, 4096, Permissions::RW).unwrap();
    memory
        .write(
            0x1000,
            &trames_execution::x86_64_native::stub(AUDIO_PROFILE as u32, 1),
        )
        .unwrap();
    memory.protect(0x1000, 4096, Permissions::RX).unwrap();
    registry
        .authorize_stateful_amd64(&memory, 0x100c, AUDIO_PROFILE, 1)
        .unwrap();
    assert!(matches!(
        registry.authorize_stateful(&memory, 0x100c, AUDIO_PROFILE, 1),
        Err(Error::InvalidEntry)
    ));
    assert!(matches!(
        registry.authorize_stateful_amd64(&memory, 0xab00_0000_0000_100c, AUDIO_PROFILE, 1),
        Err(Error::InvalidEntry)
    ));
}
