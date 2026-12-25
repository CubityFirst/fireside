// Sets `cfg(web)` for the browser build.
fn main() {
    // Without this, Cargo watches every file in the package, so editing an example or a test rebuilds the
    // library and everything that uses it.
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(web)");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if arch == "wasm32" && os == "unknown" {
        println!("cargo:rustc-cfg=web");
    }
}
