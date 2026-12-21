// Exposes the target triple so the updater can pick the matching release asset.
fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=FIRESIDE_TARGET={target}");
}
