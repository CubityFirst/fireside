// Exposes the target triple so the updater can pick the matching release asset.
fn main() {
    // Without this, Cargo watches every file in the package, so editing an example or a test rebuilds the
    // library and everything that uses it.
    println!("cargo::rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=FIRESIDE_TARGET={target}");
}
