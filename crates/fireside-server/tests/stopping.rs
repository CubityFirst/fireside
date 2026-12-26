//! Being told to stop the way systemd and Docker do it.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

#[test]
fn a_polite_kill_shuts_down_properly() {
    let mut tag = [0u8; 8];
    getrandom::fill(&mut tag).unwrap();
    let dir = std::env::temp_dir().join(format!("fireside-stopping-test-{}", hex::encode(tag)));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "bind = \"127.0.0.1:0\"\n").unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_fireside-server"))
        .arg("--data")
        .arg(&dir)
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(server.stdout.take().unwrap()).lines().map_while(Result::ok);
    let up = log.find(|line| line.contains("listening"));
    let sent = Command::new("kill").arg(server.id().to_string()).status().unwrap();
    let goodbye = log.find(|line| line.contains("shutting down"));
    let status = server.wait().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(up.is_some() && sent.success() && goodbye.is_some() && status.success(), "{status}");
}
