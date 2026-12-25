//! The microphone test on Settings → Voice, and what's taken out of your microphone. The test
//! shows, and plays if you like, what others would hear. You're muted everywhere while it runs,
//! and nothing it does leaves this device.

use std::collections::VecDeque;

use fireside_core::{Command, NoiseSuppression};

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
        self.forget_strong_stopped();
        self.mic_cleanup_changed();
    }

    /// Standard or strong. Choosing strong again after it was too slow gives it another go.
    pub fn choose_strong_suppression(&mut self, strong: bool) {
        self.settings.strong_noise_suppression = strong;
        self.forget_strong_stopped();
        self.mic_cleanup_changed();
    }

    /// The engine went down to standard. The setting stays on strong, for the next start or
    /// another go.
    pub fn strong_suppression_stopped(&mut self, too_slow: bool) {
        // Standard or off may have been chosen while this was on its way.
        if self.settings.noise_suppression_level() != NoiseSuppression::Strong {
            return;
        }
        let why = if too_slow { StrongStopped::TooSlow } else { StrongStopped::Failed };
        self.strong_stopped = Some(why);
        // Strong may have been asked for again meanwhile, by switching echo cancellation: what's
        // shown is what it does.
        self.mic_cleanup_changed();
        // The page says it itself. Another error matters more than this, which the page still says.
        if self.page != Page::UserSettings(UserTab::Voice) && self.error.is_none() {
            self.error = Some(why.bar().into());
        }
    }

    fn forget_strong_stopped(&mut self) {
        self.drop_strong_bar();
        self.strong_stopped = None;
    }

    /// Takes down the bar about it: the page says it, or it's no longer so.
    pub fn drop_strong_bar(&mut self) {
        if let Some(why) = self.strong_stopped {
            self.error.take_if(|e| e == why.bar());
        }
    }

    pub fn toggle_echo_cancellation(&mut self) {
        self.settings.echo_cancellation = !self.settings.echo_cancellation;
        self.mic_cleanup_changed();
    }

    fn mic_cleanup_changed(&mut self) {
        self.save_settings();
        let noise_suppression = match self.settings.noise_suppression_level() {
            // Asking for strong would try it again, when only echo cancellation changed.
            NoiseSuppression::Strong if self.strong_stopped.is_some() => NoiseSuppression::Standard,
            level => level,
        };
        self.command(Command::SetMicCleanup { echo_cancellation: self.settings.echo_cancellation, noise_suppression });
    }
}

/// What the engine reports for digital silence, in dBFS.
const SILENCE_DB: f32 = -100.0;

/// Why standard noise suppression is in use with strong chosen.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum StrongStopped {
    TooSlow,
    /// It broke, or couldn't be loaded.
    Failed,
}

impl StrongStopped {
    /// For Settings → Voice.
    pub fn note(self) -> &'static str {
        match self {
            Self::TooSlow => "Your computer couldn't keep up with Strong, so Standard is in use.",
            Self::Failed => "Strong stopped working, so Standard is in use.",
        }
    }

    /// For the bar on any other page.
    fn bar(self) -> &'static str {
        match self {
            Self::TooSlow => {
                "Your computer couldn't keep up with Strong noise suppression, so Standard is in use. \
                 You can try Strong again in Settings → Voice."
            }
            Self::Failed => {
                "Strong noise suppression stopped working, so Standard is in use. \
                 You can try Strong again in Settings → Voice."
            }
        }
    }
}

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
    fn the_highest_threshold_has_no_minus() {
        let mut s = testing();
        for db in [-0.0, -0.3, 5.0] {
            s.set_threshold(-20.0);
            s.set_threshold(db);
            assert_eq!(format!("{:.0} dB", s.settings.voice_activity_threshold), "0 dB", "{db}");
        }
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

    use NoiseSuppression::{Off, Standard, Strong};

    /// Echo cancellation and the level, each time the engine is told.
    type Told = Vec<(bool, NoiseSuppression)>;
    type Act = fn(&mut State);

    /// A state on the server page, and what it tells the engine.
    fn told(settings: Settings) -> (State, impl FnMut(&mut State, Act) -> Told) {
        let mut s = state(settings, None);
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        s.page = Page::Server;
        let told = move |s: &mut State, act: Act| {
            act(s);
            let mut sent = Vec::new();
            while let Ok(command) = commands.try_recv() {
                if let Command::SetMicCleanup { echo_cancellation, noise_suppression } = command {
                    sent.push((echo_cancellation, noise_suppression));
                }
            }
            sent
        };
        (s, told)
    }

    fn strong() -> Settings {
        Settings { strong_noise_suppression: true, ..Settings::default() }
    }

    fn too_slow(s: &mut State) {
        s.apply(Event::StrongSuppressionStopped { too_slow: true });
    }

    #[test]
    fn choosing_a_level_tells_the_engine() {
        let (mut s, mut told) = told(Settings::default());
        assert_eq!(told(&mut s, |s| s.choose_strong_suppression(true)), [(true, Strong)]);
        assert_eq!(told(&mut s, State::toggle_echo_cancellation), [(false, Strong)]);
        // Off and on again keeps the choice.
        assert_eq!(told(&mut s, State::toggle_noise_suppression), [(false, Off)]);
        assert_eq!(told(&mut s, State::toggle_noise_suppression), [(false, Strong)]);
        assert_eq!(told(&mut s, |s| s.choose_strong_suppression(false)), [(false, Standard)]);
    }

    #[test]
    fn stepping_down_keeps_the_setting_and_says_so() {
        let (mut s, mut told) = told(strong());
        assert_eq!(told(&mut s, too_slow), [(true, Standard)]);
        assert!(s.strong_stopped.is_some() && s.settings.strong_noise_suppression);
        assert_eq!(s.error.as_deref(), Some(StrongStopped::TooSlow.bar()));
        // The page says it instead.
        s.open_user_settings(UserTab::Voice);
        assert!(s.strong_stopped.is_some() && s.error.is_none());
        too_slow(&mut s);
        assert_eq!(s.error, None);
        // Another error isn't covered up, or taken down with it.
        s.page = Page::Server;
        s.error = Some("no speakers".into());
        too_slow(&mut s);
        s.choose_strong_suppression(false);
        assert_eq!(s.error.as_deref(), Some("no speakers"));
    }

    #[test]
    fn echo_cancellation_doesnt_try_strong_again() {
        let (mut s, mut told) = told(strong());
        assert_eq!(told(&mut s, too_slow), [(true, Standard)]);
        assert_eq!(told(&mut s, State::toggle_echo_cancellation), [(false, Standard)]);
        assert_eq!(told(&mut s, State::toggle_echo_cancellation), [(true, Standard)]);
        assert!(s.strong_stopped.is_some() && s.settings.strong_noise_suppression);
        // Trying again does, and from then on so does everything else.
        assert_eq!(told(&mut s, |s| s.choose_strong_suppression(true)), [(true, Strong)]);
        assert!(s.strong_stopped.is_none() && s.error.is_none());
        assert_eq!(told(&mut s, State::toggle_echo_cancellation), [(false, Strong)]);
        // It can be too slow again.
        too_slow(&mut s);
        assert!(s.strong_stopped.is_some() && s.error.is_some());
    }

    /// Switched after the engine stopped it, and before that was known here.
    #[test]
    fn switching_echo_cancellation_as_strong_stops_leaves_standard() {
        let (mut s, mut told) = told(strong());
        assert_eq!(told(&mut s, State::toggle_echo_cancellation), [(false, Strong)]);
        assert_eq!(told(&mut s, too_slow), [(false, Standard)]);
    }

    #[test]
    fn strong_that_fails_isnt_called_slow() {
        let (mut s, _) = told(strong());
        s.apply(Event::StrongSuppressionStopped { too_slow: false });
        assert_eq!(s.error.as_deref(), Some(StrongStopped::Failed.bar()));
        s.choose_strong_suppression(true);
        assert!(s.strong_stopped.is_none() && s.error.is_none());
    }

    #[test]
    fn standard_or_off_clears_the_note() {
        let (mut s, mut told) = told(strong());
        assert_eq!(told(&mut s, too_slow), [(true, Standard)]);
        assert_eq!(told(&mut s, |s| s.choose_strong_suppression(false)), [(true, Standard)]);
        assert!(s.strong_stopped.is_none() && s.error.is_none());

        s.choose_strong_suppression(true);
        too_slow(&mut s);
        told(&mut s, |_| {});
        assert_eq!(told(&mut s, State::toggle_noise_suppression), [(true, Off)]);
        assert!(s.strong_stopped.is_none() && s.error.is_none());
        // One that was on its way when it was switched off.
        too_slow(&mut s);
        assert!(s.strong_stopped.is_none() && s.error.is_none());
    }

    #[test]
    fn the_level_is_chosen_on_the_page() {
        use rune::{Env, Runtime};
        let mut s = state(Settings::default(), None);
        s.open_user_settings(UserTab::Voice);
        let mut rt = Runtime::new(s, crate::ui::view, (940.0, 3000.0), Env::new(true, 1.0));
        let mut click = |key: &str| {
            rt.frame(1.0);
            rt.click(key);
            rt.frame(1.0);
            let level = rt.state.settings.noise_suppression_level();
            (level, rt.find("voice/suppression-strong").is_some())
        };
        assert_eq!(click("voice/suppression-strong"), (Strong, true));
        assert_eq!(click("voice/noise-suppression"), (Off, false));
        assert_eq!(click("voice/noise-suppression"), (Strong, true));
        assert_eq!(click("voice/suppression-standard"), (Standard, true));
        click("voice/suppression-strong");
        assert!(rt.find("voice/strong-again").is_none());
        too_slow(&mut rt.state);
        rt.frame(1.0);
        rt.click("voice/strong-again");
        rt.frame(1.0);
        assert!(rt.state.strong_stopped.is_none() && rt.find("voice/strong-again").is_none());
    }
}
