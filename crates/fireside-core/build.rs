// Exposes the target triple so the updater can pick the matching release asset, and sets
// `cfg(web)` for the browser build.
fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=FIRESIDE_TARGET={target}");
    println!("cargo::rustc-check-cfg=cfg(web)");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if arch == "wasm32" && os == "unknown" {
        println!("cargo:rustc-cfg=web");
    }
}
