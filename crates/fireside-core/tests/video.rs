//! Starting streams through the core, against a scratch config directory.

use std::sync::mpsc;
use std::time::Duration;

use fireside_core::store::Paths;
use fireside_core::video::{Resolution, RunId, VideoTarget};
use fireside_core::{Command, CoreConfig, Event, Identity};

#[test]
fn a_failed_start_is_only_reported_for_that_start() {
    let dir = std::env::temp_dir().join(format!("fireside-test-video-{}", std::process::id()));
    let (tx, events) = mpsc::channel();
    let config = CoreConfig {
        identity: Identity::generate("alpha").unwrap(),
        paths: Paths { dir: dir.clone() },
        auto_update_check: false,
        self_mute: true,
        self_deaf: true,
        audio: Default::default(),
    };
    let core = fireside_core::start(config, move |event| {
        let _ = tx.send(event);
    });
    // Nothing to send them to. A share, and a camera.
    let runs = [(0, false), (1, true)].map(|(stream, camera)| {
        let run = RunId::new();
        let target = VideoTarget::TestPattern { width: 64, height: 64, camera };
        let resolution = Resolution::P720;
        core.send(Command::StartVideo {
            run,
            server: 1,
            stream,
            target,
            fps: 15,
            resolution,
            mirrored: Default::default(),
            preview: None,
            sound: true,
        });
        run
    });
    let mut ended = Vec::new();
    while ended.len() < runs.len() {
        match events.recv_timeout(Duration::from_secs(10)).expect("timed out waiting for the core") {
            Event::VideoEnded { run, reason, .. } => ended.push((run, reason)),
            // It couldn't be told from news about whatever replaced that start.
            Event::Error(e) => panic!("an error that doesn't say which start it's about: {e}"),
            _ => {}
        }
    }
    assert_eq!(ended, runs.map(|run| (run, Some("not connected to that server".into()))));
    drop(core);
    let _ = std::fs::remove_dir_all(dir);
}
