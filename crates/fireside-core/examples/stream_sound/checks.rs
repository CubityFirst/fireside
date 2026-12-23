//! The sharer, an administrator, and what's checked.

use std::io::{BufRead, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use fireside_audio::app_sound::{self, AppSound, AppSoundSource};
use fireside_audio::codec::Decoder;
use fireside_core::video::{Resolution, RunId, ShareSound, SharingStatus, SourceId, VideoTarget, check_sound};
use fireside_core::{Command, CoreHandle, Event, ServerEvent};
use fireside_proto::video::SCREEN_STREAM;
use fireside_proto::{
    AdminAction, ChannelId, ChannelKind, ClientMsg, EVERYONE_ROLE, Permissions, ServerMsg, SessionId,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};

use super::tone::{self, BEEP, BEEP_LEVEL, CHILD, HUM, HUM_LEVEL};
use super::{client, now};

/// What this process, the sharer's, plays itself.
const OWN: f32 = 3000.0;
/// Clients play at half volume (see [`client`]).
const VIEWER_DB: f32 = -6.0;
const SECOND: i64 = 1_000_000;

fn db(level: f32) -> f32 {
    20.0 * level.max(1e-6).log10()
}

// ---------------------------------------------------------------------------------------------
// Processes

/// A copy of this program, under another name, doing something else.
struct Program {
    process: Child,
    input: ChildStdin,
    lines: Arc<Mutex<Vec<(i64, String)>>>,
    window: usize,
}

impl Program {
    fn start(scratch: &Path, name: &str, args: &[&str]) -> anyhow::Result<Self> {
        let path = copy(scratch, name)?;
        let mut process =
            std::process::Command::new(path).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let (input, output) = (process.stdin.take().unwrap(), process.stdout.take().unwrap());
        let lines: Arc<Mutex<Vec<(i64, String)>>> = Arc::default();
        let sink = lines.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(output).lines().map_while(Result::ok) {
                sink.lock().unwrap().push((now(), line));
            }
        });
        let mut program = Self { process, input, lines, window: 0 };
        program.window = program.wait(0, "window ")?.parse()?;
        Ok(program)
    }

    fn say(&self, command: &str) {
        let _ = writeln!(&self.input, "{command}");
    }

    /// The rest of the first line starting with `prefix` said after `since`.
    fn wait(&self, since: i64, prefix: &str) -> anyhow::Result<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found = self.said(since, i64::MAX, prefix);
            if let Some((_, line)) = found.into_iter().next() {
                return Ok(line);
            }
            ensure!(Instant::now() < deadline, "never said {prefix:?}: {:?}", self.lines.lock().unwrap());
            pause(10);
        }
    }

    fn said(&self, from: i64, to: i64, prefix: &str) -> Vec<(i64, String)> {
        let lines = self.lines.lock().unwrap();
        let lines = lines.iter().filter(|(at, _)| (from..to).contains(at));
        lines.filter_map(|(at, l)| Some((*at, l.strip_prefix(prefix)?.to_owned()))).collect()
    }

    fn quit(mut self) {
        self.say("quit");
        let _ = self.process.wait();
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn copy(scratch: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let path = scratch.join(name);
    std::fs::copy(std::env::current_exe()?, &path).with_context(|| format!("copying to {}", path.display()))?;
    Ok(path)
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Threads in this process.
fn threads() -> usize {
    // SAFETY: the entry says its size; the snapshot is only leaked, in a test.
    unsafe {
        let all = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).unwrap();
        let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut more = Thread32First(all, &mut entry);
        let mut count = 0;
        while more.is_ok() {
            count += usize::from(entry.th32OwnerProcessID == std::process::id());
            more = Thread32Next(all, &mut entry);
        }
        let _ = windows::Win32::Foundation::CloseHandle(all);
        count
    }
}

/// Threads in this process once there are no more than `most`, or after 15 seconds.
fn settled(most: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(15);
    while threads() > most && Instant::now() < deadline {
        pause(50);
    }
    threads()
}

// ---------------------------------------------------------------------------------------------
// Listening

/// Each packet's capture time and samples.
type Heard = Arc<Mutex<Vec<(i64, Vec<f32>)>>>;

/// Records what a program plays.
struct Recorder {
    _sound: AppSound,
    heard: Heard,
}

impl Recorder {
    fn new(window: usize) -> Self {
        let heard = Heard::default();
        let sink = heard.clone();
        let mut decoder = Decoder::new();
        let sound = AppSound::start(
            AppSoundSource::Window(window),
            256_000,
            || true,
            move |_, at, opus| {
                if !opus.is_empty() {
                    let left = decoder.decode(opus).iter().step_by(2).copied().collect();
                    // Opus gives back what went in 6.5 ms before.
                    sink.lock().unwrap().push((at as i64 - 6_500, left));
                }
            },
        );
        Self { _sound: sound, heard }
    }

    /// Samples captured between two times. Anything missing is silence.
    fn samples(&self, from: i64, to: i64) -> Vec<f32> {
        let mut out = vec![0.0; ((to - from) * 48 / 1000) as usize];
        for (at, block) in self.heard.lock().unwrap().iter() {
            let start = (at - from) * 48 / 1000;
            for (i, s) in block.iter().enumerate() {
                if let Some(slot) = usize::try_from(start + i as i64).ok().and_then(|i| out.get_mut(i)) {
                    *slot = *s;
                }
            }
        }
        out
    }

    /// Levels of one frequency in each 50 ms, quietest first. Over much longer, a tone cancels
    /// itself out while it's played up to 1% faster or slower to get back in step.
    fn levels(&self, freq: f32, from: i64, to: i64) -> Vec<f32> {
        let mut levels: Vec<f32> = self.samples(from, to).chunks(2400).map(|c| amplitude(c, freq)).collect();
        levels.sort_by(f32::total_cmp);
        levels
    }

    /// Usual level of one frequency, in dBFS.
    fn level(&self, freq: f32, from: i64, to: i64) -> f32 {
        let levels = self.levels(freq, from, to);
        db(levels[levels.len() / 2])
    }

    /// The loudest it got, in dBFS.
    fn loudest(&self, freq: f32, from: i64, to: i64) -> f32 {
        db(self.levels(freq, from, to).last().copied().unwrap_or(0.0))
    }

    /// When each beep between two times started.
    fn beeps(&self, from: i64, to: i64, level: f32) -> Vec<i64> {
        let samples = self.samples(from, to);
        let mut found = Vec::new();
        let mut on = true;
        for (i, chunk) in samples.windows(96).enumerate().step_by(24) {
            let loud = amplitude(chunk, BEEP) > level / 2.0;
            if loud && !on {
                found.push(from + (i as i64 + 48) * 1000 / 48);
            }
            // A beep lasts 200 ms, so look for its end only once it's well under way.
            on = loud || (on && found.last().is_some_and(|&at| from + i as i64 * 1000 / 48 < at + 100_000));
        }
        found
    }
}

fn amplitude(samples: &[f32], freq: f32) -> f32 {
    let step = std::f64::consts::TAU * f64::from(freq) / 48_000.0;
    let (mut re, mut im) = (0.0f64, 0.0f64);
    for (i, s) in samples.iter().enumerate() {
        re += f64::from(*s) * (step * i as f64).cos();
        im += f64::from(*s) * (step * i as f64).sin();
    }
    (2.0 * (re * re + im * im).sqrt() / samples.len().max(1) as f64) as f32
}

/// Middle, least and most, in ms.
fn spread(mut us: Vec<i64>) -> anyhow::Result<(f32, f32, f32)> {
    ensure!(!us.is_empty(), "nothing to compare");
    us.sort_unstable();
    let ms = |v: i64| v as f32 / 1000.0;
    Ok((ms(us[us.len() / 2]), ms(us[0]), ms(us[us.len() - 1])))
}

// ---------------------------------------------------------------------------------------------
// Network

/// Passes QUIC packets on to the server, losing one in `lose` of those coming back (0 for none).
fn lossy(server: &str, lose: Arc<AtomicU32>) -> anyhow::Result<u16> {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0")?);
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0")?);
    back.connect(server)?;
    let port = front.local_addr()?.port();
    let client = Arc::new(Mutex::new(None));
    std::thread::spawn({
        let (front, back, client) = (front.clone(), back.clone(), client.clone());
        move || {
            let mut packet = [0; 65536];
            while let Ok((n, from)) = front.recv_from(&mut packet) {
                *client.lock().unwrap() = Some(from);
                let _ = back.send(&packet[..n]);
            }
        }
    });
    std::thread::spawn(move || {
        let mut packet = [0; 65536];
        let mut count = 0u32;
        loop {
            let Ok(n) = back.recv(&mut packet) else { continue };
            count = count.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let one_in = lose.load(Ordering::Relaxed);
            if one_in > 0 && (count >> 16).is_multiple_of(one_in) {
                continue;
            }
            if let Some(to) = *client.lock().unwrap() {
                let _ = front.send_to(&packet[..n], to);
            }
        }
    });
    Ok(port)
}

// ---------------------------------------------------------------------------------------------
// The sharer

struct Sharer {
    core: CoreHandle,
    session: SessionId,
    status: Arc<Mutex<Option<SharingStatus>>>,
    ended: Arc<Mutex<Vec<String>>>,
    window: usize,
    voice: ChannelId,
}

/// Connects someone and waits until they are.
fn connect(
    link: &str,
    home: &Path,
    key: Option<String>,
) -> anyhow::Result<(CoreHandle, mpsc::Receiver<Event>, SessionId, ChannelId)> {
    let (core, events) = client(link, home.to_str().unwrap(), key)?;
    loop {
        if let Event::Server { event: ServerEvent::Connected { session, channels, .. }, .. } =
            events.recv_timeout(Duration::from_secs(20)).context("connecting")?
        {
            let voice = channels.iter().find(|c| c.kind == ChannelKind::Voice).context("no voice channel")?.id;
            return Ok((core, events, session, voice));
        }
    }
}

impl Sharer {
    fn connect(link: &str, home: &Path, window: usize) -> anyhow::Result<Self> {
        let (core, events, session, voice) = connect(link, home, None)?;
        core.send(Command::Send { server: 1, msg: ClientMsg::JoinVoice { channel: voice } });
        let status = Arc::new(Mutex::new(None::<SharingStatus>));
        let ended = Arc::new(Mutex::new(Vec::<String>::new()));
        let (joined, wait) = mpsc::channel();
        std::thread::spawn({
            let (status, ended) = (status.clone(), ended.clone());
            move || {
                for event in events {
                    match event {
                        Event::Sharing(s) => *status.lock().unwrap() = Some(s),
                        Event::VideoEnded { reason, .. } => {
                            *status.lock().unwrap() = None;
                            ended.lock().unwrap().push(reason.unwrap_or_default());
                        }
                        Event::Server { event: ServerEvent::Message(ServerMsg::UserUpdated(u)), .. }
                            if u.session == session && u.voice_channel.is_some() =>
                        {
                            let _ = joined.send(());
                        }
                        _ => {}
                    }
                }
            }
        });
        wait.recv_timeout(Duration::from_secs(10))?;
        Ok(Self { core, session, status, ended, window, voice })
    }

    fn share(&self, sound: bool) {
        self.core.send(Command::StartVideo {
            run: RunId::new(),
            server: 1,
            stream: SCREEN_STREAM,
            target: VideoTarget::Screen { source: SourceId::Window(self.window), size: (420, 300) },
            fps: 60,
            resolution: Resolution::Source,
            preview: None,
            sound,
        });
    }

    /// Waits for the share to end, and gives the reason.
    fn wait_ended(&self) -> anyhow::Result<String> {
        // (Closing a window's capture can take seconds on a busy machine.)
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.status.lock().unwrap().is_some() {
            ensure!(Instant::now() < deadline, "still sharing");
            pause(20);
        }
        self.ended.lock().unwrap().last().cloned().context("no reason")
    }

    /// Waits for the sound to be as `wanted` says. The status comes once a second.
    fn wait_sound(&self, what: &str, wanted: impl Fn(&ShareSound) -> bool) -> anyhow::Result<ShareSound> {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let sound = self.status.lock().unwrap().as_ref().map(|s| s.sound.clone());
            if let Some(sound) = sound.clone().filter(|s| wanted(s)) {
                return Ok(sound);
            }
            ensure!(Instant::now() < deadline, "{what}: still {sound:?}, ended {:?}", self.ended.lock().unwrap());
            pause(20);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Checks

/// Waits for `seconds` of sound and gives the time they cover, leaving it time to be recorded.
fn listen(seconds: i64) -> (i64, i64) {
    let from = now();
    pause(seconds as u64 * 1000 + 100);
    (from, from + seconds * SECOND)
}

fn near(what: &str, got: f32, wanted: f32) -> anyhow::Result<()> {
    println!("    {what}: {got:.1} dBFS (expected about {wanted:.1})");
    ensure!((got - wanted).abs() < 3.0, "{what} is {got} dBFS, not {wanted}");
    Ok(())
}

fn silent(what: &str, recorder: &Recorder, (from, to): (i64, i64)) -> anyhow::Result<()> {
    let level = recorder.loudest(HUM, from, to).max(recorder.loudest(BEEP, from, to));
    println!("    {what}: {level:.1} dBFS");
    ensure!(level < -100.0, "{what} hears it: {level} dBFS");
    Ok(())
}

/// How long after a whole second something was.
fn since(at: &i64) -> i64 {
    (at + 100_000).rem_euclid(SECOND) - 100_000
}

/// How far the beeps a viewer plays are behind the flashes it shows.
fn in_step(what: &str, viewer: &Program, recorder: &Recorder, seconds: i64) -> anyhow::Result<()> {
    let (from, to) = listen(seconds);
    let beeps = recorder.beeps(from, to, BEEP_LEVEL / 2.0);
    let flashes: Vec<i64> = viewer.said(from, to, "flash ").iter().map(|(_, at)| at.parse().unwrap()).collect();
    let nearest = |at: i64| flashes.iter().map(|f| at - f).min_by_key(|d| d.abs()).filter(|d| d.abs() < 400_000);
    let (middle, least, most) = spread(beeps.iter().filter_map(|&b| nearest(b)).collect())?;
    let (sound, ..) = spread(beeps.iter().map(since).collect())?;
    let (picture, ..) = spread(flashes.iter().map(since).collect())?;
    println!(
        "    {what}: heard {sound:.1} ms and seen {picture:.1} ms after it happened; sound behind picture by \
         {middle:.1} ms ({least:.1} to {most:.1}) over {} beeps",
        beeps.len()
    );
    if let Some((_, stats)) = viewer.said(from, to, "stats ").last() {
        println!("    {what} says: {stats}");
    }
    ensure!(beeps.len() as i64 >= seconds - 1, "{what} heard {} beeps in {seconds} s", beeps.len());
    // (A lost packet can delay one picture or hide one beep, so not the least and most.)
    ensure!((-20.0..70.0).contains(&middle), "{what} is out of step");
    Ok(())
}

/// Shares the test program's window and sound for a while.
pub fn share(link: &str, scratch: &Path, secs: u64) -> anyhow::Result<()> {
    std::fs::create_dir_all(scratch)?;
    let program = Program::start(scratch, "tone.exe", &["tone"])?;
    let sharer = Sharer::connect(link, &scratch.join("sharer"), program.window)?;
    sharer.share(true);
    sharer.wait_sound("sharing", |s| matches!(s, ShareSound::Waiting | ShareSound::On { .. }))?;
    pause(secs * 1000);
    sharer.core.send(Command::Disconnect { server: 1 });
    pause(300);
    program.quit();
    Ok(())
}

pub fn run(link: &str, key: &str, scratch: &Path) -> anyhow::Result<()> {
    let _ = std::fs::remove_dir_all(scratch.join("homes"));
    let homes = scratch.join("homes");
    let home = |name: &str| homes.join(name);
    std::fs::create_dir_all(&homes)?;
    let tone = Program::start(scratch, "made-up-app.exe", &["tone"])?;
    let source = Recorder::new(tone.window);

    println!("refusals");
    ensure!(app_sound::check(tone.window).is_ok(), "{:?}", app_sound::check(tone.window));
    let own = tone::window();
    println!("    this program's own window: {}", check_sound(SourceId::Window(own.0 as usize)).unwrap_err());
    // SAFETY: our own window, on its thread.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyWindow(own) };
    println!("    a whole screen: {}", check_sound(SourceId::Monitor(1)).unwrap_err());

    let (admin, admin_events, _, voice) = connect(link, &home("admin"), Some(key.to_owned()))?;
    std::thread::spawn(move || admin_events.iter().for_each(drop));
    let sharer = Sharer::connect(link, &home("sharer"), tone.window)?;
    // The sharer's own client playing something: it must never come back.
    let _own = tone::play(0, |_, t| HUM_LEVEL * tone::sine(OWN, t));
    let a = Program::start(scratch, "viewer-a.exe", &["viewer", link, home("a").to_str().unwrap()])?;
    let lose = Arc::new(AtomicU32::new(0));
    let invite = fireside_core::invite::parse(link).map_err(anyhow::Error::msg)?;
    let port = lossy(&invite.address.replace("localhost", "127.0.0.1"), lose.clone())?;
    let through = format!("fireside://127.0.0.1:{port}?fp={}", invite.fingerprint.context("the link needs ?fp=")?);
    let b = Program::start(scratch, "viewer-b.exe", &["viewer", &through, home("b").to_str().unwrap()])?;
    a.wait(0, "joined ")?;
    b.wait(0, "joined ")?;
    let (hears_a, hears_b) = (Recorder::new(a.window), Recorder::new(b.window));
    // Let the joining chimes end.
    pause(2000);
    let before = threads();

    println!("off unless asked for");
    let mark = now();
    sharer.share(false);
    ensure!(a.wait(mark, "streams 1 ")?.ends_with("sound false"), "announced with sound");
    a.say("watch");
    a.wait(mark, "flash ")?;
    ensure!(sharer.wait_sound("no sound", |_| true)? == ShareSound::Off);
    silent("a viewer of a share without sound", &hears_a, listen(2))?;
    a.say("unwatch");
    sharer.core.send(Command::StopVideo { stream: SCREEN_STREAM });
    a.wait(mark, "streams 0 ")?;

    println!("with sound, for those watching");
    let mark = now();
    sharer.share(true);
    ensure!(a.wait(mark, "streams 1 ")?.ends_with("sound true"), "announced without sound");
    sharer.wait_sound("before anyone watches", |s| *s == ShareSound::Waiting)?;
    let first = |what: &str| -> anyhow::Result<()> {
        let came = now();
        a.say("watch");
        sharer.wait_sound("starts", |s| *s == ShareSound::On { quiet: false })?;
        pause(1500);
        let heard = hears_a
            .heard
            .lock()
            .unwrap()
            .iter()
            .find(|(at, s)| *at >= came && db(amplitude(s, HUM)) > -80.0)
            .map(|h| h.0);
        println!("    {what} hears it {} ms after asking", (heard.context("heard nothing")? - came) / 1000);
        Ok(())
    };
    first("the first viewer")?;
    a.wait(mark, "flash ")?;
    a.say("unwatch");
    sharer.wait_sound("everyone left", |s| *s == ShareSound::Waiting)?;
    silent("after they left", &hears_a, listen(1))?;
    let waiting = threads();
    for _ in 0..12 {
        a.say("watch");
        pause(60);
        a.say("unwatch");
        pause(40);
    }
    sharer.wait_sound("after coming and going", |s| *s == ShareSound::Waiting)?;
    silent("after coming and going a dozen times", &hears_a, listen(1))?;
    let after = settled(waiting);
    println!("    threads after the first left {waiting}, and after all that {after}");
    ensure!(after <= waiting + 2, "threads pile up");
    first("the next viewer")?;
    pause(3000);
    in_step("viewer A", &a, &hears_a, 6)?;
    let recorded = source.beeps(now() - 4 * SECOND, now() - SECOND / 5, BEEP_LEVEL);
    let (late, ..) = spread(recorded.iter().map(since).collect())?;
    println!("    (recording itself puts sound {late:.1} ms late, at the sharer and in this measurement)");
    let (from, to) = (now() - 3 * SECOND, now() - SECOND / 5);
    near("shared program itself", source.level(HUM, from, to), db(HUM_LEVEL))?;
    near("viewer A", hears_a.level(HUM, from, to), db(HUM_LEVEL) + VIEWER_DB)?;
    silent("someone in the channel who isn't watching", &hears_b, (from, to))?;
    let own = hears_a.level(OWN, from, to);
    println!("    the sharer's own output, at the viewer: {own:.1} dBFS");
    ensure!(own < -95.0, "the sharer's own output came back");
    ensure!(a.said(0, now(), "speaking ").is_empty(), "sound was taken for speech");

    println!("volume, mute and deafen");
    a.say("volume 2");
    pause(400);
    let (from, to) = listen(1);
    near("at 200%", hears_a.level(HUM, from, to), db(HUM_LEVEL) + VIEWER_DB + 6.0)?;
    a.say("volume 0");
    pause(400);
    silent("muted", &hears_a, listen(1))?;
    a.say("volume 1");
    a.say("deafen on");
    pause(400);
    silent("deafened", &hears_a, listen(1))?;
    a.say("deafen off");
    pause(1000);
    let (from, to) = listen(1);
    near("undeafened", hears_a.level(HUM, from, to), db(HUM_LEVEL) + VIEWER_DB)?;

    println!("moderation");
    let mute = |on| {
        let action = AdminAction::SetUserVoice { session: sharer.session, server_mute: on, server_deaf: false };
        admin.send(Command::Send { server: 1, msg: ClientMsg::Admin(action) });
    };
    mute(true);
    pause(600);
    silent("while a moderator has muted the sharer", &hears_a, listen(1))?;
    mute(false);
    pause(800);
    let (from, to) = listen(1);
    near("unmuted", hears_a.level(HUM, from, to), db(HUM_LEVEL) + VIEWER_DB)?;
    let speak = |deny| {
        let action = AdminAction::SetChannelOverwrite {
            channel: sharer.voice,
            role: EVERYONE_ROLE,
            allow: Permissions::NONE,
            deny,
            change: Permissions::SPEAK,
        };
        admin.send(Command::Send { server: 1, msg: ClientMsg::Admin(action) });
    };
    speak(Permissions::SPEAK);
    pause(600);
    silent("while the sharer may not speak here", &hears_a, listen(1))?;
    speak(Permissions::NONE);
    pause(800);

    println!("joining late, over a connection that loses 1 packet in 20");
    lose.store(20, Ordering::Relaxed);
    b.say("watch");
    b.wait(mark, "flash ")?;
    pause(4000);
    in_step("viewer B", &b, &hears_b, 8)?;
    in_step("viewer A", &a, &hears_a, 2)?;
    lose.store(0, Ordering::Relaxed);

    println!("quiet, and other programs it starts");
    tone.say("silent");
    sharer.wait_sound("quiet", |s| *s == ShareSound::On { quiet: true })?;
    silent("while the program is quiet", &hears_a, listen(1))?;
    let child = copy(scratch, "made-up-helper.exe")?;
    tone.say(&format!("start {}", child.display()));
    sharer.wait_sound("a helper", |s| *s == ShareSound::On { quiet: false })?;
    pause(500);
    let (from, to) = listen(1);
    near("a program it started", hears_a.level(CHILD, from, to), db(HUM_LEVEL) + VIEWER_DB)?;
    tone.say("loud");

    let devices: usize = tone.wait(0, "devices ")?.parse()?;
    println!("another output device ({devices} here)");
    for n in 1..=devices.min(3) {
        tone.say(&format!("device {n}"));
        pause(1500);
        let (from, to) = listen(1);
        near(&format!("through device {n}"), hears_a.level(HUM, from, to), db(HUM_LEVEL) + VIEWER_DB)?;
    }
    tone.say("device 0");
    for n in [0, 1, 2, usize::MAX] {
        let mark = now();
        a.say(&format!("device {n}"));
        let known: usize = a.wait(mark, "devices ")?.parse()?;
        pause(4000);
        let (from, to) = listen(1);
        let what = if n < known { format!("the viewer's own device {n}") } else { "back to their usual one".into() };
        near(&what, hears_a.level(HUM, from, to), db(HUM_LEVEL) + VIEWER_DB)?;
    }
    in_step("viewer A, after that", &a, &hears_a, 2)?;

    println!("turning it off");
    let frames = now();
    sharer.core.send(Command::StopStreamSound { stream: SCREEN_STREAM });
    sharer.wait_sound("off", |s| *s == ShareSound::Off)?;
    ensure!(a.wait(frames, "streams 1 ")?.ends_with("sound false"));
    pause(500);
    let (from, to) = listen(3);
    silent("turned off", &hears_a, (from, to))?;
    ensure!(a.said(from, to, "flash ").len() >= 2, "the picture stopped too");

    println!("the program starts Fireside");
    let restart = now();
    sharer.share(true);
    a.wait(restart, "streams 1 ")?;
    a.say("watch");
    sharer.wait_sound("starts again", |s| *s == ShareSound::On { quiet: false })?;
    let fireside = std::env::current_exe()?;
    tone.say(&format!("start {}", fireside.display()));
    let ShareSound::Failed(why) = sharer.wait_sound("refused", |s| matches!(s, ShareSound::Failed(_)))? else {
        unreachable!()
    };
    println!("    {why}");
    pause(300);
    silent("since then", &hears_a, listen(1))?;
    ensure!(sharer.ended.lock().unwrap().iter().all(String::is_empty), "the picture ended with it");

    println!("the program exits");
    let mark = now();
    tone.quit();
    a.wait(mark, "streams 0 ")?;
    println!("    the share ended: {:?}", sharer.wait_ended()?);

    println!("nothing left behind");
    let tone = Program::start(scratch, "made-up-app.exe", &["tone"])?;
    let again = Sharer {
        window: tone.window,
        core: sharer.core,
        status: sharer.status,
        ended: sharer.ended,
        session: sharer.session,
        voice,
    };
    let shared = || {
        let mark = now();
        again.share(true);
        a.wait(mark, "streams 1 ")?;
        a.say("watch");
        again.wait_sound("starts", |s| *s == ShareSound::On { quiet: false })
    };
    let mut counts = Vec::new();
    for _ in 0..4 {
        shared()?;
        again.core.send(Command::StopVideo { stream: SCREEN_STREAM });
        again.wait_ended()?;
        counts.push(settled(before + 6));
    }
    println!("    threads before {before}, after each of four shares {counts:?}");
    ensure!(counts.iter().all(|&n| n <= before + 6), "threads pile up");
    again.share(true);
    again.wait_sound("waits", |s| *s == ShareSound::Waiting)?;
    again.core.send(Command::StopVideo { stream: SCREEN_STREAM });
    again.wait_ended()?;
    let left = settled(before + 6);
    println!("    stopped while it waited for someone: threads {left}");
    ensure!(left <= before + 6, "threads left behind");
    // Leaving the call ends it all.
    shared()?;
    again.core.send(Command::Send { server: 1, msg: ClientMsg::LeaveVoice });
    let why = again.wait_ended()?;
    let left = settled(before + 6);
    println!("    left the call: {why:?}, threads {left}");
    ensure!(left <= before + 6, "threads left behind");

    println!("reconnecting");
    let join = || again.core.send(Command::Send { server: 1, msg: ClientMsg::JoinVoice { channel: voice } });
    join();
    pause(500);
    shared()?;
    again.core.send(Command::Disconnect { server: 1 });
    println!("    disconnected: {:?}", again.wait_ended()?);
    let invite = fireside_core::invite::parse(link).map_err(anyhow::Error::msg)?;
    let (address, fingerprint) = (invite.address, invite.fingerprint);
    again.core.send(Command::Connect { server: 1, address, fingerprint, privilege_key: None });
    pause(2000);
    join();
    pause(500);
    ensure!(again.status.lock().unwrap().is_none(), "sharing again without being asked");
    shared().context("after reconnecting")?;
    let since = listen(2);
    let level = hears_a.level(HUM, since.0, since.1);
    println!("    shared again: watching hears it at {level:.0} dBFS");
    ensure!(level > db(HUM_LEVEL) - 12.0, "nothing after reconnecting");
    again.core.send(Command::StopVideo { stream: SCREEN_STREAM });
    pause(300);
    tone.say("quit");
    a.quit();
    b.quit();
    println!("all good");
    Ok(())
}
