// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    println!(
        "native={} engine={} cpu={}",
        trames_jit::NATIVE_COMPILED,
        std::mem::size_of::<trames_jit::Engine>(),
        std::mem::size_of::<trames_jit::Cpu>()
    );
}
