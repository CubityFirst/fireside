//! The microphone test on Settings → Voice, and what's taken out of your microphone. The test
//! shows, and plays if you like, what others would hear. You're muted everywhere while it runs,
//! and nothing it does leaves this device.

use std::collections::VecDeque;

use fireside_core::Command;

use crate::state::{MIC_FLOOR_DB, Page, State, UserTab};

/// Levels kept for the graph (about 8 seconds at the engine's ~16 Hz).
pub const SAMPLES: usize = 120;
/// Levels in a row of nothing at all before saying so: about 2 seconds.
const SILENT: usize = 32;

/// One moment's microphone level, in dBFS.
#[derive(Clone, Copy)]
pub struct Level {
    /// What others would hear.
    pub db: f32,
    /// Before echo and noise were taken out, at the same volume.
    pub raw_db: f32,
}

/// A running test.
#[derive(Default)]
pub struct MicTest {
    /// Oldest first.
    pub levels: VecDeque<Level>,
    /// Playing it on your speakers.
    pub hear: bool,
    silent: usize,
}

impl MicTest {
    /// The microphone is open but delivers digital silence: it's muted in hardware, or the
    /// system isn't letting the app have it, which some don't admit to.
    pub fn is_silent(&self) -> bool {
        self.silent >= SILENT
    }
}

impl State {
    pub fn start_mic_test(&mut self) {
        if self.mic_test.is_none() {
            self.mic_test_error = None;
            self.mic_test = Some(MicTest::default());
            self.send_voice_state();
            self.command(Command::HearMicrophone(false));
            self.command(Command::MonitorInputLevel(true));
        }
    }

    pub fn stop_mic_test(&mut self) {
        self.mic_test_error = None;
        if self.mic_test.take().is_some() {
            self.command(Command::MonitorInputLevel(false));
            self.command(Command::HearMicrophone(false));
            self.send_voice_state();
        }
    }

    pub fn toggle_hear_microphone(&mut self) {
        let Some(test) = &mut self.mic_test else { return };
        test.hear = !test.hear;
        let hear = test.hear;
        self.command(Command::HearMicrophone(hear));
    }

    /// A level from the engine.
    pub fn mic_level(&mut self, db: f32, raw_db: f32) {
        if self.page != Page::UserSettings(UserTab::Voice) {
            // However the page was left, the test doesn't outlive it.
            self.stop_mic_test();
        }
        let volume = 20.0 * self.settings.input_volume.max(1e-3).log10();
        let Some(test) = &mut self.mic_test else { return };
        test.silent = if raw_db <= SILENCE_DB { test.silent + 1 } else { 0 };
        if test.levels.len() == SAMPLES {
            test.levels.pop_front();
        }
        let shown = |db: f32| db.clamp(MIC_FLOOR_DB, 0.0);
        test.levels.push_back(Level { db: shown(db), raw_db: shown(raw_db + volume) });
    }

    /// The microphone couldn't be opened, or went away. Ends a test or a recording and says why there;
    /// otherwise it's an error like any other.
    pub fn mic_failed(&mut self, why: String) {
        if self.mic_test.is_some() {
            self.stop_mic_test();
            self.mic_test_error = Some(why);
        } else if !self.recording_failed(&why) {
            self.error = Some(why);
        }
    }

    pub fn toggle_noise_suppression(&mut self) {
        self.settings.noise_suppression = !self.settings.noise_suppression;
        self.mic_cleanup_changed();
    }

    pub fn toggle_echo_cancellation(&mut self) {
        self.settings.echo_cancellation = !self.settings.echo_cancellation;
        self.mic_cleanup_changed();
    }

    fn mic_cleanup_changed(&self) {
        self.save_settings();
        self.command(Command::SetMicCleanup {
            echo_cancellation: self.settings.echo_cancellation,
            noise_suppression: self.settings.noise_suppression,
        });
    }
}

/// What the engine reports for digital silence, in dBFS.
const SILENCE_DB: f32 = -100.0;

#[cfg(test)]
mod tests {
    use fireside_core::store::Settings;
    use fireside_core::{Event, IdentitySummary};

    use super::*;

    fn state(settings: Settings, path: Option<std::path::PathBuf>) -> State {
        let me = IdentitySummary {
            uid: "me".into(),
            nickname: "me".into(),
            security_level: 8,
            avatar: None,
            profile: Default::default(),
        };
        State::new(me, Vec::new(), settings, None, None, path)
    }

    fn testing() -> State {
        let mut s = state(Settings::default(), None);
        s.open_user_settings(UserTab::Voice);
        s.start_mic_test();
        s.apply(Event::InputLevel { db: -30.0, raw_db: -25.0 });
        assert_eq!(s.mic_test.as_ref().unwrap().levels.len(), 1);
        s
    }

    #[test]
    fn leaving_the_page_ends_the_test() {
        let leave: [fn(&mut State); 5] = [
            |s| s.close_settings(),
            |s| s.open_user_settings(UserTab::Identity),
            |s| s.open_add(),
            |s| s.open_call_stats(),
            // Some way of leaving that forgets to say so: the next level ends it.
            |s| {
                s.page = Page::Server;
                s.apply(Event::InputLevel { db: -30.0, raw_db: -25.0 });
            },
        ];
        for (i, leave) in leave.into_iter().enumerate() {
            let mut s = testing();
            leave(&mut s);
            assert!(s.mic_test.is_none(), "way {i}");
        }
    }

    #[test]
    fn switching_identity_ends_the_test() {
        let mut s = testing();
        s.apply(Event::IdentitySwitched);
        assert!(s.mic_test.is_none());
    }

    #[test]
    fn losing_the_microphone_ends_the_test_and_says_why() {
        let mut s = testing();
        s.apply(Event::MicError("microphone stopped: unplugged".into()));
        assert!(s.mic_test.is_none());
        assert_eq!(s.mic_test_error.as_deref(), Some("microphone stopped: unplugged"));
        assert_eq!(s.error, None);
        // Trying again clears it.
        s.start_mic_test();
        assert_eq!(s.mic_test_error, None);
        // Outside a test it's an ordinary error.
        s.stop_mic_test();
        s.apply(Event::MicError("no microphone".into()));
        assert_eq!(s.error.as_deref(), Some("no microphone"));
        assert_eq!(s.mic_test_error, None);
    }

    #[test]
    fn a_failed_test_leaves_you_as_muted_as_before() {
        for muted in [false, true] {
            let mut s = state(Settings { self_mute: muted, ..Settings::default() }, None);
            let (core, mut commands) = fireside_core::CoreHandle::detached();
            s.core = Some(core);
            s.open_user_settings(UserTab::Voice);
            let mut told = |s: &mut State, act: fn(&mut State)| {
                act(s);
                let (mut mute, mut monitor) = (None, None);
                while let Ok(command) = commands.try_recv() {
                    match command {
                        Command::SetVoiceState { self_mute, .. } => mute = Some(self_mute),
                        Command::MonitorInputLevel(on) => monitor = Some(on),
                        _ => {}
                    }
                }
                (mute, monitor)
            };
            // The second one starts after a failure.
            for _ in 0..2 {
                assert_eq!(told(&mut s, State::start_mic_test), (Some(true), Some(true)));
                let failed = |s: &mut State| s.apply(Event::MicError("couldn't start audio".into()));
                assert_eq!(told(&mut s, failed), (Some(muted), Some(false)));
                assert_eq!(s.mic_test_error.as_deref(), Some("couldn't start audio"));
            }
        }
    }

    #[test]
    fn total_silence_is_pointed_out() {
        let mut s = testing();
        for _ in 0..SILENT {
            assert!(!s.mic_test.as_ref().unwrap().is_silent());
            s.apply(Event::InputLevel { db: -100.0, raw_db: -100.0 });
        }
        assert!(s.mic_test.as_ref().unwrap().is_silent());
        // A quiet room cleaned up to nothing isn't that.
        s.apply(Event::InputLevel { db: -100.0, raw_db: -72.0 });
        assert!(!s.mic_test.as_ref().unwrap().is_silent());
    }

    #[test]
    fn the_switches_are_separate_and_saved() {
        let dir = std::env::temp_dir().join(format!("fireside-mic-cleanup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.toml");
        // From before there were any: both on.
        std::fs::write(&path, "input_volume = 1.5\n").unwrap();
        let settings = Settings::load(&path).unwrap();
        assert!(settings.noise_suppression && settings.echo_cancellation);
        let mut s = state(settings, Some(path.clone()));
        s.toggle_noise_suppression();
        let saved = Settings::load(&path).unwrap();
        assert_eq!((saved.noise_suppression, saved.echo_cancellation), (false, true));
        s.toggle_noise_suppression();
        s.toggle_echo_cancellation();
        let saved = Settings::load(&path).unwrap();
        assert_eq!((saved.noise_suppression, saved.echo_cancellation), (true, false));
        assert_eq!(saved.input_volume, 1.5);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
