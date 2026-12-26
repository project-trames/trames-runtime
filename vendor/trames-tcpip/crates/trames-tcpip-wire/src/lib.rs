//! Borrowed packet views. Parsing validates structure, not checksum policy.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
pub mod buf;
pub mod checksum;
pub mod icmp;
pub mod ip;
pub mod link;
pub mod transport;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Short,
    Invalid,
    TooLarge,
    Unsupported,
    Exhausted,
}
pub type Result<T> = core::result::Result<T, Error>;

fn array<const N: usize>(b: &[u8], i: usize) -> [u8; N] {
    b[i..i + N].try_into().unwrap()
}
fn word(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes(array(b, i))
}
fn long(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(array(b, i))
}
fn put(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_be_bytes())
}
fn put32(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_be_bytes())
}
fn split(b: &[u8], n: usize) -> Result<(&[u8], &[u8])> {
    b.split_at_checked(n).ok_or(Error::Short)
}
