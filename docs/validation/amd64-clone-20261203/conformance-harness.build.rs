fn main() {
    println!("cargo:rustc-cfg=trames_interpreter_conformance");
    println!("cargo:rustc-check-cfg=cfg(trames_interpreter_conformance)");
}
