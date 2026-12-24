//! Lists the migrations for `src/migrations.rs` to build into the server.

use std::fmt::Write as _;
use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=migrations");
    let dir =
        Path::new(&std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR")).join("migrations");
    let mut found: Vec<(i64, String, String)> = std::fs::read_dir(&dir)
        .expect("reading migrations")
        .map(|entry| {
            let name = entry.expect("reading migrations").file_name().into_string().expect("a UTF-8 file name");
            let (version, description) = name
                .strip_suffix(".sql")
                // `.up.sql` and `.down.sql` would be sqlx's reversible ones, which we don't use.
                .filter(|stem| !stem.contains('.'))
                .and_then(|stem| stem.split_once('_'))
                .and_then(|(version, rest)| Some((version.parse().ok()?, rest.replace('_', " "))))
                .unwrap_or_else(|| panic!("migrations/{name} isn't named like 0001_what_it_does.sql"));
            (version, description, name)
        })
        .collect();
    found.sort();
    for pair in found.windows(2) {
        assert!(pair[0].0 != pair[1].0, "migrations/{} and {} have the same number", pair[0].2, pair[1].2);
    }
    let mut out = String::from("&[\n");
    for (version, description, name) in &found {
        let path = dir.join(name);
        writeln!(out, "    ({version}, {description:?}, include_str!({path:?})),").unwrap();
    }
    out.push_str("]\n");
    let to = Path::new(&std::env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("migrations.rs");
    std::fs::write(to, out).expect("writing the list of migrations");
}
