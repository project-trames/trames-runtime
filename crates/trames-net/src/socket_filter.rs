// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted receive adapter for the shared classic socket filter.
#[derive(Debug)]
pub(crate) struct Program(trames_kernel_net::filter::Program);
impl Program {
    pub fn new(bytes: &[u8]) -> crate::Result<Self> {
        trames_kernel_net::filter::Program::new(bytes).map(Self)
    }
    pub fn run(&self, packet: &[u8]) -> usize {
        self.0.run(packet)
    }
}
impl trames_tcpip_core::socket::ReceiveFilter for Program {
    fn keep(&self, packet: &[u8]) -> usize {
        self.run(packet)
    }
}
