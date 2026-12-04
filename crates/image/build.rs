//! Selects the linker script of the target architecture.

fn main() {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").expect("cargo sets the target architecture");
    let os = std::env::var("CARGO_CFG_TARGET_OS").expect("cargo sets the target OS");
    if os != "none" {
        // Building the image for the host (cargo check, rust-analyzer) links nothing useful.
        return;
    }
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets the manifest directory");
    let script = format!("{dir}/link-{arch}.ld");
    println!("cargo:rerun-if-changed={script}");
    println!("cargo:rustc-link-arg-bins=-T{script}");
    println!("cargo:rustc-link-arg-bins=-zmax-page-size=4096");
    println!("cargo:rustc-link-arg-bins=--no-dynamic-linker");
}
