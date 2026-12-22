//! `fireside-server owner`, run as whoever runs the server would.

use std::path::Path;
use std::process::{Command, Output};

fn owner(data: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fireside-server"))
        .arg("--data")
        .arg(data)
        .arg("owner")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_mistyped_data_directory_is_refused_and_not_made() {
    let mut tag = [0u8; 8];
    getrandom::fill(&mut tag).unwrap();
    let dir = std::env::temp_dir().join(format!("fireside-owner-test-{}", hex::encode(tag)));
    let uid = "-AAAAAAAAAAAAAAAAAAAAAAAAAA";
    for args in [&["show"][..], &["set", uid, "--in-advance"], &["clear"]] {
        // Not there, and there without a server in it.
        let _ = std::fs::remove_dir(&dir);
        for exists in [false, true] {
            if exists {
                std::fs::create_dir(&dir).unwrap();
            }
            let out = owner(&dir, args);
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success() && error.contains("there's no server in"), "{args:?}: {error}");
            assert_eq!(dir.exists(), exists, "{args:?}");
            assert!(!exists || std::fs::read_dir(&dir).unwrap().next().is_none(), "{args:?} left something behind");
        }
    }

    // The other commands still set a server up, and then these work.
    let token = Command::new(env!("CARGO_BIN_EXE_fireside-server")).arg("--data").arg(&dir).arg("token").output();
    assert!(token.unwrap().status.success());
    assert!(owner(&dir, &["set", uid, "--in-advance"]).status.success());
    let shown = owner(&dir, &["show"]);
    assert!(shown.status.success() && String::from_utf8_lossy(&shown.stdout).contains(uid));
    std::fs::remove_dir_all(&dir).unwrap();
}
