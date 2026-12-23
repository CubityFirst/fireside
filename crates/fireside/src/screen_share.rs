//! Screen sharing state: the picker and your own share. Watching is in [`crate::video`]; no
//! drawing here, `ui::screen_share` draws it.

use std::collections::HashMap;

use fireside_core::video::{
    CaptureSource, FRAME_RATES, Large, Mirrored, Resolution, RunId, SelfView, ShareSound, SharingStatus, SourceId,
    VideoTarget, check_sound,
};
use fireside_core::{Command, Event};
use fireside_proto::video::{SCREEN_STREAM, StreamId};
use rune::Pixels;

use crate::state::State;
use crate::video::output_to;

/// The "share your screen" dialog.
pub struct Picker {
    /// Server whose voice channel you'll share in.
    pub server: u64,
    /// `None` while the list loads.
    pub sources: Option<Result<Vec<CaptureSource>, String>>,
    pub thumbnails: HashMap<SourceId, Pixels>,
    pub selected: Option<SourceId>,
    /// Send the selected window's sound too. Off for every new pick.
    pub sound: bool,
    /// Whether the selected window's sound can be sent, or why not.
    pub sound_check: Result<(), String>,
}

impl Picker {
    pub fn selected_source(&self) -> Option<&CaptureSource> {
        let selected = self.selected?;
        self.sources.as_ref()?.as_ref().ok()?.iter().find(|s| s.id == selected)
    }

    fn select(&mut self, id: SourceId) {
        if self.selected != Some(id) {
            self.selected = Some(id);
            // Agreeing to send one program's sound isn't agreeing to send another's.
            self.sound = false;
            self.sound_check = check_sound(id);
        }
    }
}

/// Your share.
pub struct MyShare {
    pub run: RunId,
    pub server: u64,
    pub stream: StreamId,
    /// What you picked, e.g. "Screen 1" or a window title.
    pub name: String,
    /// What's being sent, straight from this device. Each share gets its own, so an
    /// earlier one's last pictures never show here.
    pub preview: Pixels,
    /// It's shown large, so `preview` is sharper.
    pub large: Large,
    /// Its application's sound was asked for, and hasn't been turned off since.
    pub with_sound: bool,
    /// Latest numbers; `None` until the first report.
    pub status: Option<SharingStatus>,
}

impl MyShare {
    /// A new share of `source`, and the command that starts it.
    fn start(server: u64, source: CaptureSource, fps: u32, resolution: Resolution, sound: bool) -> (Self, Command) {
        let target = VideoTarget::Screen { source: source.id, size: (source.width, source.height) };
        let (run, stream, preview) = (RunId::new(), SCREEN_STREAM, Pixels::new());
        let large = Large::default();
        let self_view = Some(SelfView { output: output_to(&preview), large: large.clone() });
        let command = Command::StartVideo {
            run,
            server,
            stream,
            target,
            fps,
            resolution,
            mirrored: Mirrored::default(),
            preview: self_view,
            sound,
        };
        (Self { run, server, stream, name: source.name, preview, large, with_sound: sound, status: None }, command)
    }

    /// What's happening with its sound.
    pub fn sound(&self) -> ShareSound {
        match &self.status {
            _ if !self.with_sound => ShareSound::Off,
            Some(status) => status.sound.clone(),
            None => ShareSound::Starting,
        }
    }

    /// Whether the first picture has arrived.
    pub fn has_picture(&self) -> bool {
        self.preview.size().0 > 0
    }
}

impl State {
    /// Opens the picker for the server you're in voice on.
    pub fn open_share_picker(&mut self) {
        let Some(server) = self.voice_server().filter(|s| !s.timed_out()).map(|s| s.bookmark.id) else { return };
        self.video.picker = Some(Picker {
            server,
            sources: None,
            thumbnails: HashMap::new(),
            selected: None,
            sound: false,
            sound_check: Ok(()),
        });
        self.command(Command::ListScreenSources);
    }

    pub fn close_share_picker(&mut self) {
        self.video.picker = None;
    }

    pub fn pick_source(&mut self, id: SourceId) {
        if let Some(picker) = &mut self.video.picker {
            picker.select(id);
        }
    }

    /// Why the picker can't offer the selected source's sound, if it can't.
    pub fn no_share_sound(&self, picker: &Picker) -> Option<String> {
        let Some(SourceId::Window(_)) = picker.selected else {
            return Some(
                "Choose a window to share its sound too. A whole screen has none: that would be everything playing \
                 on this computer, other calls included."
                    .into(),
            );
        };
        if self.video.limits_for(picker.server).max_sound_bitrate == 0 {
            return Some("This server doesn't carry sound with screen shares.".into());
        }
        if let Err(why) = &picker.sound_check {
            return Some(crate::ui::sentence(why));
        }
        let server = self.servers.iter().find(|s| s.bookmark.id == picker.server)?;
        (!server.may_speak(server.me()?)).then(|| "You need permission to speak in this channel to send sound.".into())
    }

    pub fn toggle_share_sound(&mut self) {
        let refused = self.video.picker.as_ref().is_none_or(|p| self.no_share_sound(p).is_some());
        if let Some(picker) = &mut self.video.picker {
            picker.sound = !picker.sound && !refused;
        }
    }

    /// Stops sending your share's sound. Its picture goes on.
    pub fn stop_share_sound(&mut self) {
        if let Some(share) = &mut self.video.sharing {
            share.with_sound = false;
            let stream = share.stream;
            self.command(Command::StopStreamSound { stream });
        }
    }

    pub fn set_share_fps(&mut self, fps: u32) {
        if FRAME_RATES.contains(&fps) {
            self.video.fps = fps;
        }
    }

    pub fn set_share_resolution(&mut self, resolution: Resolution) {
        self.video.resolution = resolution;
    }

    /// The fps and resolution the picker offers, brought within the server's limits.
    pub fn share_choices(&self, server: u64) -> (u32, Resolution) {
        let limits = self.video.limits_for(server).screen;
        let fps = if self.video.fps <= limits.max_fps {
            self.video.fps
        } else {
            FRAME_RATES.iter().copied().filter(|f| *f <= limits.max_fps).max().unwrap_or(FRAME_RATES[0])
        };
        let resolution = if self.video.resolution.allowed(&limits) {
            self.video.resolution
        } else {
            Resolution::SCREEN.into_iter().rfind(|r| r.allowed(&limits)).unwrap_or(Resolution::P720)
        };
        (fps, resolution)
    }

    /// "Go live" in the picker.
    pub fn start_share(&mut self) {
        let Some(picker) = &self.video.picker else { return };
        let Some(source) = picker.selected_source().cloned() else { return };
        let server = picker.server;
        if !self.can_start_video(server) {
            return;
        }
        let sound = picker.sound && self.no_share_sound(picker).is_none();
        let (fps, resolution) = self.share_choices(server);
        let (share, start) = MyShare::start(server, source, fps, resolution, sound);
        self.command(start);
        self.video.sharing = Some(share);
        self.video.picker = None;
    }

    pub fn stop_share(&mut self) {
        if let Some(share) = self.video.sharing.take() {
            self.command(Command::StopVideo { stream: share.stream });
        }
    }

    pub(crate) fn apply_screen_picker(&mut self, event: Event) {
        let Some(picker) = &mut self.video.picker else { return };
        match event {
            Event::ScreenSources(sources) => {
                let first = sources.as_ref().ok().and_then(|list| list.first()).map(|s| s.id);
                if let (None, Some(first)) = (picker.selected, first) {
                    picker.select(first);
                }
                picker.sources = Some(sources);
            }
            Event::ScreenThumbnail { id, thumbnail } => {
                picker.thumbnails.insert(id, Pixels::from_rgba(thumbnail.width, thumbnail.height, thumbnail.rgba));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use fireside_core::video::Picture;
    use fireside_core::{ServerEvent, store};
    use fireside_proto::{Channel, ChannelKind, ClientMsg, EVERYONE_ROLE, Permissions, ServerMsg, UserInfo};
    use fireside_video::{EncodedFrame, FrameSink, ShareConfig, SharePreview, Sharer};

    use super::*;
    use crate::state::Server;
    use crate::test_support::{channel, role, user};

    fn me(voice_channel: Option<i64>) -> UserInfo {
        UserInfo { voice_channel, ..user(1, "me") }
    }

    fn source(id: usize, name: &str) -> CaptureSource {
        CaptureSource { id: SourceId::Window(id), name: name.into(), detail: String::new(), width: 800, height: 600 }
    }

    fn picture(value: u8) -> Picture {
        Picture { width: 4, height: 2, rgba: vec![value; 32], captured_us: 1 }
    }

    /// In voice on server 1, sharing a window whose picture is showing.
    fn sharing() -> State {
        let mut s = crate::test_support::state();
        let mut server =
            Server::new(store::Bookmark { id: 1, name: "x".into(), address: "x.example".into(), fingerprint: None });
        server.session = Some(1);
        server.users = vec![me(Some(3))];
        s.servers.push(server);
        s.selected = Some(0);
        share(&mut s, source(11, "One"));
        show(&s, 1);
        s
    }

    fn share(s: &mut State, source: CaptureSource) {
        s.open_share_picker();
        let id = source.id;
        s.apply(Event::ScreenSources(Ok(vec![source])));
        s.pick_source(id);
        s.start_share();
    }

    /// A picture arrives from the running share.
    fn show(s: &State, value: u8) {
        (output_to(&s.video.sharing.as_ref().unwrap().preview).0)(picture(value));
        assert_eq!(s.video.sharing.as_ref().unwrap().preview.size(), (4, 2));
    }

    fn server_event(event: ServerEvent) -> Event {
        Event::Server { server: 1, event }
    }

    #[test]
    fn starting_a_share_asks_for_its_own_pictures() {
        let (share, command) = MyShare::start(1, source(11, "One"), 30, Resolution::P1080, false);
        let Command::StartVideo { preview: Some(SelfView { output, .. }), .. } = command else {
            panic!("no preview asked for")
        };
        (output.0)(picture(9));
        assert_eq!(share.preview.rgba(), vec![9; 32]);
    }

    /// The picker open on two windows, with sound possible, and the commands sent from here on.
    fn picking() -> (State, impl FnMut() -> Vec<Command>) {
        let mut s = sharing();
        s.stop_share();
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        s.apply(server_event(ServerEvent::Message(ServerMsg::VideoLimits(fireside_proto::video::Limits {
            max_sound_bitrate: 128_000,
            ..Default::default()
        }))));
        s.open_share_picker();
        s.apply(Event::ScreenSources(Ok(vec![source(11, "One"), source(12, "Two")])));
        pick(&mut s, 11);
        (s, move || std::iter::from_fn(|| rx.try_recv().ok()).collect())
    }

    /// Picks a window that isn't really there, as if it were.
    fn pick(s: &mut State, window: usize) {
        s.pick_source(SourceId::Window(window));
        s.video.picker.as_mut().unwrap().sound_check = Ok(());
    }

    /// Whether the last share that was started asked for sound.
    fn asked_for_sound(commands: Vec<Command>) -> Option<bool> {
        commands.into_iter().rev().find_map(|c| match c {
            Command::StartVideo { sound, .. } => Some(sound),
            _ => None,
        })
    }

    #[test]
    fn sound_is_off_until_its_asked_for_each_time() {
        let (mut s, mut sent) = picking();
        s.start_share();
        assert_eq!(asked_for_sound(sent()), Some(false));
        assert_eq!(s.video.sharing.as_ref().unwrap().sound(), ShareSound::Off);

        let (mut s, mut sent) = picking();
        s.toggle_share_sound();
        s.start_share();
        assert_eq!(asked_for_sound(sent()), Some(true));
        assert_eq!(s.video.sharing.as_ref().unwrap().sound(), ShareSound::Starting);
        // The next time, it's off again.
        s.open_share_picker();
        s.apply(Event::ScreenSources(Ok(vec![source(11, "One")])));
        pick(&mut s, 11);
        s.start_share();
        assert_eq!(asked_for_sound(sent()), Some(false));
    }

    #[test]
    fn picking_something_else_turns_sound_off() {
        let (mut s, mut sent) = picking();
        s.toggle_share_sound();
        pick(&mut s, 11);
        assert!(s.video.picker.as_ref().unwrap().sound, "it's the same window");
        pick(&mut s, 12);
        assert!(!s.video.picker.as_ref().unwrap().sound);
        s.start_share();
        assert_eq!(asked_for_sound(sent()), Some(false));
    }

    #[test]
    fn sound_is_only_offered_where_it_can_be_sent() {
        let offered = |change: fn(&mut State)| {
            let (mut s, mut sent) = picking();
            s.toggle_share_sound();
            // What was agreed to doesn't count once it's no longer possible.
            change(&mut s);
            let why = s.no_share_sound(s.video.picker.as_ref().unwrap());
            s.start_share();
            assert_eq!(asked_for_sound(sent()), Some(why.is_none()), "{why:?}");
            why.unwrap_or_default()
        };
        assert_eq!(offered(|_| {}), "");
        assert!(
            offered(|s| s.video.picker.as_mut().unwrap().sound_check = Err("it's gone".into()))
                .starts_with("It's gone")
        );
        // An older server's limits say nothing about sound.
        let old = |s: &mut State| {
            let limits = ServerMsg::VideoLimits(Default::default());
            s.apply(server_event(ServerEvent::Message(limits)));
        };
        assert!(offered(old).contains("doesn't carry sound"));
        // Nobody may speak in this channel.
        let hushed = |s: &mut State| {
            let kind = fireside_proto::ChannelKind::Voice;
            s.servers[0].channels = vec![fireside_proto::Channel { kind, ..channel(3, "Stage") }];
        };
        assert!(offered(hushed).contains("permission to speak"));

        let (mut s, _) = picking();
        s.video.picker.as_mut().unwrap().select(SourceId::Monitor(1));
        assert!(s.no_share_sound(s.video.picker.as_ref().unwrap()).unwrap().contains("whole screen"));
        s.toggle_share_sound();
        assert!(!s.video.picker.as_ref().unwrap().sound);
    }

    #[test]
    fn sound_can_be_turned_off_while_sharing() {
        let (mut s, mut sent) = picking();
        s.toggle_share_sound();
        s.start_share();
        let share = s.video.sharing.as_ref().unwrap();
        let status = |sound| {
            Event::Sharing(SharingStatus {
                run: share.run,
                stream: share.stream,
                stats: Default::default(),
                viewers: 0,
                sound,
            })
        };
        let (on, late) = (status(ShareSound::On { quiet: false }), status(ShareSound::On { quiet: true }));
        s.apply(on);
        assert_eq!(s.video.sharing.as_ref().unwrap().sound(), ShareSound::On { quiet: false });
        s.stop_share_sound();
        assert!(sent().iter().any(|c| matches!(c, Command::StopStreamSound { stream: SCREEN_STREAM })));
        // A report from just before doesn't bring the indicator back.
        s.apply(late);
        assert_eq!(s.video.sharing.as_ref().unwrap().sound(), ShareSound::Off);
    }

    #[test]
    fn another_source_starts_blank_and_ignores_the_last_ones_pictures() {
        let mut s = sharing();
        let last = output_to(&s.video.sharing.as_ref().unwrap().preview);
        share(&mut s, source(12, "Two"));
        // The first share is still stopping, and sends one more.
        (last.0)(picture(2));
        let now = s.video.sharing.as_ref().unwrap();
        assert_eq!((now.name.as_str(), now.preview.size()), ("Two", (0, 0)));
        // The same source again is a new share too.
        show(&s, 3);
        share(&mut s, source(12, "Two"));
        assert_eq!(s.video.sharing.as_ref().unwrap().preview.size(), (0, 0));
    }

    fn failed(run: RunId, stream: StreamId) -> Event {
        Event::VideoEnded { run, server: 1, stream, reason: Some("it went away".into()) }
    }

    #[test]
    fn a_late_failure_of_the_last_share_leaves_the_new_one_alone() {
        let mut s = sharing();
        let last = s.video.sharing.as_ref().unwrap().run;
        share(&mut s, source(12, "Two"));
        show(&s, 5);
        s.apply(failed(last, SCREEN_STREAM));
        let now = s.video.sharing.as_ref().expect("the new share is still there to stop");
        assert_eq!((now.name.as_str(), now.preview.rgba()), ("Two", vec![5; 32]));
        assert_eq!(s.error, None);
        // Its own failure isn't missed.
        let run = now.run;
        s.apply(failed(run, SCREEN_STREAM));
        assert!(s.video.sharing.is_none());
        assert_eq!(s.error.as_deref(), Some("Your screen share ended: it went away"));
    }

    /// Turns on a camera on server 1.
    fn camera(s: &mut State) -> RunId {
        let run = RunId::new();
        s.video.cameras.push(crate::camera::MyCamera {
            run,
            server: 1,
            stream: 1,
            device: fireside_core::video::CameraId("cam".into()),
            name: "Cam".into(),
            self_view: Pixels::new(),
            large: Large::default(),
            mirrored: Mirrored::default(),
            status: None,
        });
        run
    }

    #[test]
    fn a_restarted_camera_ignores_the_failure_of_its_last_run() {
        let mut s = sharing();
        let first = camera(&mut s);
        s.set_camera_fps(15);
        s.apply(failed(first, 1));
        assert_eq!((s.video.cameras.len(), &s.error), (1, &None));
        let run = s.video.cameras[0].run;
        s.apply(failed(run, 1));
        assert!(s.video.cameras.is_empty());
        assert_eq!(s.error.as_deref(), Some("Cam turned off: it went away"));
        assert!(s.video.sharing.is_some(), "a camera failing isn't the share's business");
    }

    #[test]
    fn leaving_the_server_ends_the_share_without_an_error() {
        let mut s = sharing();
        s.remove_server(1);
        assert!(s.video.sharing.is_none());
        assert_eq!(s.error, None);
    }

    /// The server can't end one that's still starting: it hasn't heard of it yet.
    #[test]
    fn nothing_you_send_goes_along_to_another_channel_or_server() {
        type End = (&'static str, Option<&'static str>, fn(&mut State));
        let lost = Some("Cam turned off: disconnected from the server");
        let ends: [End; 6] = [
            ("left voice", None, |s| s.apply(server_event(ServerEvent::Message(ServerMsg::UserUpdated(me(None)))))),
            ("moved", None, |s| s.apply(server_event(ServerEvent::Message(ServerMsg::UserUpdated(me(Some(4))))))),
            ("left the server", None, |s| s.remove_server(1)),
            ("disconnected", lost, |s| s.apply(server_event(ServerEvent::Disconnected { reason: "lost".into() }))),
            ("reconnected", lost, |s| s.connect(0)),
            ("switched identity", lost, |s| s.apply(Event::IdentitySwitched)),
        ];
        for (how, error, end) in ends {
            let mut s = sharing();
            camera(&mut s);
            let (core, mut rx) = fireside_core::CoreHandle::detached();
            s.core = Some(core);
            end(&mut s);
            assert!(s.video.sharing.is_none() && s.video.cameras.is_empty(), "{how}");
            assert_eq!(s.error.as_deref(), error, "{how}");
            let stopped: Vec<StreamId> = std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|c| if let Command::StopVideo { stream } = c { Some(stream) } else { None })
                .collect();
            assert_eq!(stopped, [SCREEN_STREAM, 1], "{how}");
        }
    }

    /// Sharing, with a camera on, in channel 3 of server 1. You may join 3, 4 and 5, there and on
    /// server 2. And the commands sent from here on.
    fn two_servers() -> (State, impl FnMut() -> Vec<Command>) {
        let mut s = sharing();
        camera(&mut s);
        let bookmark = store::Bookmark { id: 2, name: "y".into(), address: "y.example".into(), fingerprint: None };
        let mut other = Server::new(bookmark);
        other.session = Some(1);
        other.users = vec![me(None)];
        s.servers.push(other);
        for server in &mut s.servers {
            server.roles = vec![role(EVERYONE_ROLE, Permissions::ALL)];
            server.channels = [3, 4, 5].map(|id| Channel { kind: ChannelKind::Voice, ..channel(id, "Call") }).into();
        }
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        (s, move || std::iter::from_fn(|| rx.try_recv().ok()).collect())
    }

    /// How the servers answer what's sent to them, in order: a join with your new channel, or an
    /// error if it's to `refuses`.
    struct Far {
        /// Where you are on each, by its id.
        places: [Option<i64>; 3],
        refuses: Option<i64>,
    }

    impl Far {
        fn answers(&mut self, commands: Vec<Command>) -> Vec<(u64, ServerMsg)> {
            let mut answers = Vec::new();
            for command in commands {
                let Command::Send { server, msg } = command else { continue };
                let place = &mut self.places[server as usize];
                let to = match msg {
                    ClientMsg::JoinVoice { channel } if self.refuses == Some(channel) => {
                        answers.push((server, ServerMsg::Error { message: "you can't".into() }));
                        continue;
                    }
                    ClientMsg::JoinVoice { channel } => Some(channel),
                    ClientMsg::LeaveVoice => None,
                    ClientMsg::FetchUser { uid } => {
                        answers.push((server, ServerMsg::UserUnknown { uid }));
                        continue;
                    }
                    _ => continue,
                };
                // It says nothing when that changes nothing.
                if std::mem::replace(place, to) != to {
                    answers.push((server, ServerMsg::UserUpdated(me(to))));
                }
            }
            answers
        }
    }

    fn hear(s: &mut State, (server, msg): (u64, ServerMsg)) {
        s.apply(Event::Server { server, event: ServerEvent::Message(msg) });
    }

    fn stream_of(session: u32, channel: i64) -> fireside_proto::video::VideoStream {
        fireside_proto::video::VideoStream {
            session,
            stream: SCREEN_STREAM,
            channel,
            source: fireside_proto::video::ShareSource::Screen,
            width: 640,
            height: 360,
            fps: 30,
            sound: false,
            av1: false,
            viewers: Vec::new(),
            av1_viewers: Vec::new(),
        }
    }

    /// Where the app shows you.
    fn places(s: &State) -> [Option<i64>; 2] {
        [0, 1].map(|i| s.servers[i].my_voice_channel())
    }

    #[test]
    fn however_fast_you_switch_you_end_up_where_you_clicked_last() {
        type Place = Option<i64>;
        type Run = (Place, &'static [(usize, Place)], [Place; 2]);
        // Where you start on server 1, what you click (a channel of a server, or leave), and where
        // that puts you.
        let runs: [Run; 8] = [
            (None, &[(0, Some(3)), (1, Some(4))], [None, Some(4)]),
            (Some(3), &[(0, Some(4)), (1, Some(4))], [None, Some(4)]),
            (Some(3), &[(1, Some(4)), (0, Some(3))], [Some(3), None]),
            (Some(3), &[(0, Some(4)), (0, Some(3))], [Some(3), None]),
            (Some(3), &[(0, Some(4)), (0, Some(5)), (0, Some(4))], [Some(4), None]),
            (Some(3), &[(0, None), (0, Some(3))], [Some(3), None]),
            (Some(3), &[(0, Some(4)), (0, None)], [None, None]),
            (None, &[(0, Some(3)), (0, None)], [None, None]),
        ];
        // All answers come after the last click, or one comes after each.
        for ((start, clicks, end), early) in runs.into_iter().flat_map(|run| [(run, false), (run, true)]) {
            let (mut s, mut sent) = two_servers();
            hear(&mut s, (1, ServerMsg::UserUpdated(me(start))));
            sent();
            let mut far = Far { places: [None, start, None], refuses: None };
            let mut answers = std::collections::VecDeque::new();
            for &(server, to) in clicks {
                s.selected = Some(server);
                match to {
                    Some(channel) => s.toggle_voice(channel),
                    None => s.leave_voice(),
                }
                answers.extend(far.answers(sent()));
                if early {
                    hear(&mut s, answers.pop_front().unwrap());
                }
                // Something else went wrong meanwhile. It says nothing about the switch.
                for server in [1, 2] {
                    hear(&mut s, (server, ServerMsg::Error { message: "too fast".into() }));
                }
            }
            for answer in answers {
                hear(&mut s, answer);
            }
            assert_eq!((places(&s), &far.places[1..]), (end, &end[..]), "{start:?}, then {clicks:?}, early: {early}");
        }
    }

    #[test]
    fn a_camera_or_share_only_starts_where_you_see_that_you_are() {
        let runs: [&[i64]; 5] = [&[4], &[4, 3], &[4, 5], &[4, 5, 4], &[4, 3, 4]];
        for clicks in runs {
            for refuses in [None, Some(4), Some(5)] {
                let how = format!("{clicks:?}, {refuses:?} refused");
                let (mut s, mut sent) = two_servers();
                s.toggle_voice(clicks[0]);
                s.open_share_picker();
                s.apply(Event::ScreenSources(Ok(vec![source(11, "One")])));
                s.pick_source(SourceId::Window(11));
                s.open_camera_picker();
                let id = fireside_core::video::CameraId("cam".into());
                s.apply(Event::Cameras(Ok(vec![fireside_core::video::CameraDevice { id, name: "Cam".into() }])));
                for &channel in &clicks[1..] {
                    s.toggle_voice(channel);
                }
                let mut far = Far { places: [None, Some(3), None], refuses };
                let answers = far.answers(sent());
                let last = answers.len() - 1;
                for (i, answer) in answers.into_iter().enumerate() {
                    assert!(!s.can_start_video(1), "{how}: before answer {i}");
                    s.start_share();
                    s.turn_camera_on();
                    assert!(s.video.sharing.is_none() && s.video.cameras.is_empty(), "{how}: before answer {i}");
                    hear(&mut s, answer);
                    assert_eq!(s.can_start_video(1), i == last, "{how}: after answer {i}");
                }
                assert_eq!(places(&s)[0], far.places[1], "{how}");
                // The dialogs stayed open, and work now.
                sent();
                s.start_share();
                s.turn_camera_on();
                let started = sent().iter().filter(|c| matches!(c, Command::StartVideo { .. })).count();
                assert_eq!(started, 2, "{how}");
            }
        }
    }

    #[test]
    fn a_switch_asked_for_while_reconnecting_waits_for_its_answer() {
        let (mut s, mut sent) = two_servers();
        s.connect(0);
        s.toggle_voice(4);
        let server = &s.servers[0];
        s.apply(server_event(ServerEvent::Connected {
            version: fireside_proto::PROTOCOL_VERSION,
            session: 1,
            info: fireside_proto::ServerInfo {
                name: "x".into(),
                motd: String::new(),
                min_security_level: 0,
                icon: None,
                emoji: Vec::new(),
                direct_messages: false,
                sounds: Vec::new(),
                attachments: None,
            },
            roles: server.roles.clone(),
            channels: server.channels.clone(),
            users: vec![me(None)],
            categories: Vec::new(),
        }));
        assert!(!s.can_start_video(1));
        let mut far = Far { places: [None; 3], refuses: None };
        for answer in far.answers(sent()) {
            hear(&mut s, answer);
        }
        assert!(s.can_start_video(1));
        assert_eq!(places(&s)[0], Some(4));
    }

    #[test]
    fn a_switch_is_over_when_its_connection_is() {
        let ends: [fn(&mut State); 3] = [
            |s| s.apply(server_event(ServerEvent::Disconnected { reason: "lost".into() })),
            |s| s.connect(0),
            |s| {
                let me = fireside_core::IdentitySummary { uid: "someone else".into(), ..s.me.clone() };
                s.apply(Event::Identity(me));
            },
        ];
        for end in ends {
            let (mut s, _sent) = two_servers();
            s.toggle_voice(4);
            assert!(s.servers[0].switching_voice());
            end(&mut s);
            assert!(!s.servers[0].switching_voice());
        }
    }

    #[test]
    fn clicking_your_channel_opens_the_call_once_youre_there() {
        let (mut s, mut sent) = two_servers();
        let mut far = Far { places: [None, Some(3), None], refuses: None };
        s.toggle_voice(4);
        // A double click.
        s.toggle_voice(4);
        assert_eq!(s.video.call_open, None);
        for answer in far.answers(sent()) {
            hear(&mut s, answer);
        }
        s.toggle_voice(4);
        assert_eq!((s.video.call_open, sent().len()), (Some(1), 0));
    }

    #[test]
    fn seeing_cameras_takes_you_to_their_call_in_the_middle_of_a_switch() {
        // What you asked for just before, from channel 3, and whose cameras you want to see.
        for (to, channel) in [(Some(4), 4), (Some(4), 3), (None, 4), (None, 3)] {
            let (mut s, mut sent) = two_servers();
            // Someone's share in channel 3 is shown large, which opened the call.
            s.servers[0].users.push(UserInfo { voice_channel: Some(3), ..user(9, "bo") });
            hear(&mut s, (1, ServerMsg::VideoStreams(vec![stream_of(9, 3)])));
            s.focus_stream(9, SCREEN_STREAM);
            s.sync_feeds();
            assert!(s.video.focus.as_ref().is_some_and(|f| f.opened_call && f.arrived));
            match to {
                Some(to) => s.toggle_voice(to),
                None => s.leave_voice(),
            }
            s.sync_feeds();
            s.see_cameras(channel);
            let mut far = Far { places: [None, Some(3), None], refuses: None };
            for answer in far.answers(sent()) {
                hear(&mut s, answer);
                s.sync_feeds();
            }
            assert_eq!((places(&s)[0], s.video.call_open), (Some(channel), Some(1)), "{to:?}, then {channel}");
        }
    }

    /// They stop before the server is asked, not once it answers.
    #[test]
    fn nothing_you_send_is_on_when_you_ask_to_switch_or_leave() {
        type Switch = (&'static str, fn(&mut State), fn(&ClientMsg) -> bool);
        let joins: fn(&ClientMsg) -> bool = |m| matches!(m, ClientMsg::JoinVoice { channel: 4 });
        let leaves: fn(&ClientMsg) -> bool = |m| matches!(m, ClientMsg::LeaveVoice);
        let switches: [Switch; 3] = [
            ("another channel", |s| s.toggle_voice(4), joins),
            (
                "another server",
                |s| {
                    s.selected = Some(1);
                    s.toggle_voice(4);
                },
                leaves,
            ),
            ("leaving", |s| s.leave_voice(), leaves),
        ];
        for (how, switch, asks) in switches {
            let (mut s, mut sent) = two_servers();
            switch(&mut s);
            assert!(s.video.sharing.is_none() && s.video.cameras.is_empty(), "{how}");
            let mut stopped = Vec::new();
            let asked = sent().into_iter().any(|c| match c {
                Command::StopVideo { stream } => {
                    stopped.push(stream);
                    false
                }
                Command::Send { server: 1, msg } => asks(&msg),
                _ => false,
            });
            assert!(asked, "{how}");
            assert_eq!(stopped, [SCREEN_STREAM, 1], "{how}");
        }

        // Opening the call you're in, or a channel you can't join, leaves them on.
        let mut s = sharing();
        camera(&mut s);
        s.toggle_voice(3);
        s.toggle_voice(4);
        assert!(s.servers[0].notice.is_some());
        assert!(s.video.sharing.is_some() && !s.video.cameras.is_empty());
    }

    #[test]
    fn a_lost_connection_doesnt_turn_the_camera_back_on_for_its_dialog() {
        let ends: [fn(&mut State); 3] = [
            |s| s.apply(server_event(ServerEvent::Disconnected { reason: "lost".into() })),
            |s| s.connect(0),
            |s| s.apply(Event::IdentitySwitched),
        ];
        for end in ends {
            let mut s = sharing();
            camera(&mut s);
            s.open_camera_picker();
            let (core, mut rx) = fireside_core::CoreHandle::detached();
            s.core = Some(core);
            end(&mut s);
            assert!(s.video.camera_picker.is_none() && s.video.cameras.is_empty());
            let sent: Vec<Command> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
            assert!(!sent.iter().any(|c| matches!(c, Command::PreviewCamera(Some(_)))));
        }
    }

    #[test]
    fn the_picture_goes_with_the_share_however_it_ends() {
        type End = (&'static str, fn(&mut State));
        let ends: [End; 7] = [
            ("stopped", |s| s.stop_share()),
            ("left voice", |s| s.apply(server_event(ServerEvent::Message(ServerMsg::UserUpdated(me(None)))))),
            ("moved channel", |s| s.apply(server_event(ServerEvent::Message(ServerMsg::UserUpdated(me(Some(4))))))),
            ("capture lost", |s| {
                let run = s.video.sharing.as_ref().unwrap().run;
                s.apply(failed(run, SCREEN_STREAM))
            }),
            ("disconnected", |s| s.apply(server_event(ServerEvent::Disconnected { reason: "lost".into() }))),
            // Both close the old connection without a `Disconnected`.
            ("reconnected", |s| s.connect(0)),
            ("switched identity", |s| s.apply(Event::IdentitySwitched)),
        ];
        for (how, end) in ends {
            let mut s = sharing();
            end(&mut s);
            assert!(s.video.sharing.is_none(), "{how}");
        }
        // Another server going away has nothing to do with it.
        let mut s = sharing();
        s.streams_disconnected(2);
        assert!(s.video.sharing.is_some());
    }

    /// The upload, with nobody at the other end.
    struct Nowhere;
    impl FrameSink for Nowhere {
        fn ready(&mut self) -> bool {
            true
        }
        fn send(&mut self, _: EncodedFrame) {}
    }

    #[test]
    fn a_running_share_moves_with_nobody_watching_and_keeps_its_shape() {
        for (size, want) in [((1600, 400), (640, 160)), ((400, 800), (180, 360))] {
            let (share, command) = MyShare::start(1, source(11, "One"), 30, Resolution::P720, false);
            let Command::StartVideo { preview: Some(SelfView { output, .. }), .. } = command else {
                panic!("no preview asked for")
            };
            let limits = fireside_proto::video::Limits::default().screen;
            let config = ShareConfig { fps: 30, resolution: Resolution::P720, limits };
            let sharer = Sharer::test_pattern(SCREEN_STREAM, size.0, size.1, config, Nowhere, |_| {});
            sharer.set_share_preview(Some(SharePreview::new(move |p| (output.0)(p))));

            let mut pictures: Vec<Vec<u8>> = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(20);
            while pictures.len() < 4 {
                assert!(Instant::now() < deadline, "only {} different pictures", pictures.len());
                let now = share.preview.rgba();
                if !now.is_empty() && pictures.last() != Some(&now) {
                    assert_eq!(share.preview.size(), want);
                    pictures.push(now);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // Nothing more once it has stopped.
            drop(sharer);
            let last = share.preview.rgba();
            std::thread::sleep(Duration::from_millis(150));
            assert!(share.preview.rgba() == last, "a picture after the share stopped");
        }
    }
}
