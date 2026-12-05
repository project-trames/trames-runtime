// SPDX-License-Identifier: GPL-3.0-or-later
use trames_memory::{Memory, Permissions, ADDRESS_LIMIT, PAGE_SIZE};
#[test]
fn automatic_placement_limit_is_inherited_and_preserves_fixed_address_semantics() {
    let mut memory = Memory::default();
    assert_eq!(memory.va_limit(), ADDRESS_LIMIT);
    for invalid in [0, (1 << 32) - 1, (1 << 34) + PAGE_SIZE, 1 << 49] {
        assert!(memory.set_va_limit(invalid).is_err());
    }
    memory.set_va_limit(1 << 34).unwrap();
    assert_eq!(
        memory.find_free((1 << 34) - PAGE_SIZE, PAGE_SIZE),
        Some((1 << 34) - PAGE_SIZE)
    );
    assert_eq!(memory.find_free((1 << 34) - PAGE_SIZE, 2 * PAGE_SIZE), None);
    assert_eq!(memory.clone().va_limit(), 1 << 34);
    let shared = memory.share();
    assert_eq!(shared.va_limit(), 1 << 34);
    // A guest MAP_FIXED outside the fast arena remains legal; the CPU uses
    // canonical checked access rather than wrapping into an unrelated alias.
    memory.map(1 << 35, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(1 << 35, 42u64.to_le_bytes()).unwrap();
    assert_eq!(
        shared.read_array::<8>(1 << 35).unwrap(),
        42u64.to_le_bytes()
    );
    assert!(memory.set_va_limit(1 << 34).is_err());
}
