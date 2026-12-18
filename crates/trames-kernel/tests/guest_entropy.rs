// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(feature = "guest-crng")]

use trames_kernel::entropy::{generate, reseed_due, Unavailable};

#[test]
fn reseed_depends_on_the_clock_not_request_volume() {
    assert!(!reseed_due(25, 6024, 100));
    assert!(reseed_due(25, 6025, 100));
    assert!(reseed_due(25, 24, 100));
}

#[test]
fn empty_or_unseeded_input_does_not_advance_or_expose_data() {
    let mut key = [42; 32];
    generate(&mut key, &mut []).unwrap();
    assert_eq!(key, [42; 32]);
    let mut out = [13; 16];
    assert_eq!(generate(&mut [0; 32], &mut out), Err(Unavailable));
    assert_eq!(out, [13; 16]);
}

#[test]
fn rekey_bytes_are_never_returned_to_the_caller() {
    use rand_chacha::{
        rand_core::{RngCore, SeedableRng},
        ChaCha20Rng,
    };
    let mut key = [75; 32];
    for len in [1, 31, 32, 33, 4096, 4097] {
        let mut reference = vec![0; len + 32];
        ChaCha20Rng::from_seed(key).fill_bytes(&mut reference);
        let mut out = vec![0; len];
        generate(&mut key, &mut out).unwrap();
        assert_eq!(&key, &reference[..32]);
        assert_eq!(out, &reference[32..]);
    }
}
