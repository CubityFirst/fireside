//! Someone in the call, in a process of their own, so what it plays can be told from what
//! everything else does. It reports on stdout, and takes commands on stdin.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use fireside_core::video::VideoOutput;
use fireside_core::{Command, Event, ServerEvent};
use fireside_proto::{ClientMsg, ServerMsg};

use super::{client, now, tone};

pub fn run(link: &str, home: &str) -> anyhow::Result<()> {
    let window = tone::window();
    println!("window {}", window.0 as usize);
    let (core, events) = client(link, home, None)?;
    let commands = tone::commands();
    let mut sharer = None;
    let (mut me, mut device) = (0, 0);
    loop {
        tone::pump();
        match events.recv_timeout(Duration::from_millis(5)) {
            Ok(Event::Server { event, .. }) => match event {
                ServerEvent::Connected { session, channels, .. } => {
                    me = session;
                    let voice = channels.iter().find(|c| c.kind == fireside_proto::ChannelKind::Voice).unwrap();
                    core.send(Command::Send { server: 1, msg: ClientMsg::JoinVoice { channel: voice.id } });
                }
                ServerEvent::Message(ServerMsg::UserUpdated(u)) if u.session == me && u.voice_channel.is_some() => {
                    println!("joined {me}");
                }
                ServerEvent::Message(ServerMsg::VideoStreams(streams)) => {
                    let share = streams.iter().find(|s| s.session != me);
                    sharer = share.map(|s| s.session);
                    println!("streams {} sound {}", streams.len(), share.is_some_and(|s| s.sound));
                }
                ServerEvent::Speaking { session, speaking: true } => println!("speaking {session}"),
                ServerEvent::Disconnected { .. } => println!("disconnected"),
                _ => {}
            },
            Ok(Event::WatchStats { stats, .. }) => {
                let sound = stats.sound.unwrap_or_default();
                println!(
                    "stats fps {:.0} picture {:.1} sound {:.1} behind {:.1} lost {} gaps {} playing {}",
                    stats.fps,
                    stats.latency_ms.unwrap_or(f32::NAN),
                    sound.latency_ms.unwrap_or(f32::NAN),
                    sound.behind_picture_ms.unwrap_or(f32::NAN),
                    sound.lost,
                    sound.gaps,
                    sound.playing
                );
            }
            Ok(Event::AudioDevices { outputs, .. }) => {
                println!("devices {}", outputs.len());
                let fireside_core::AudioConfig { mode, vad_threshold_db, input_device, .. } = Default::default();
                let output_device = outputs.into_iter().nth(device);
                core.send(Command::SetAudio { mode, vad_threshold_db, input_device, output_device });
            }
            Ok(Event::AudioError(e)) => println!("audio-error {e}"),
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Ok(()),
        }
        while let Ok(command) = commands.try_recv() {
            let mut words = command.split(' ');
            let stream = fireside_proto::video::SCREEN_STREAM;
            match (words.next().unwrap(), sharer) {
                ("quit", _) => return Ok(()),
                ("deafen", _) => {
                    let on = words.next() == Some("on");
                    core.send(Command::SetVoiceState { self_mute: true, self_deaf: on });
                }
                // Plays through the n-th output device, or the usual one if there's no such device.
                ("device", _) => {
                    device = words.next().unwrap().parse()?;
                    core.send(Command::ListAudioDevices);
                }
                ("watch", Some(session)) => {
                    let was = AtomicBool::new(true);
                    let output = VideoOutput(Arc::new(move |picture| {
                        // The middle: dark, then white.
                        let at = (picture.height / 2 * picture.width + picture.width / 2) as usize * 4;
                        let white = picture.rgba[at] > 150;
                        if white && !was.swap(white, Ordering::Relaxed) {
                            println!("flash {}", now());
                        }
                        was.store(white, Ordering::Relaxed);
                        Some(picture.rgba)
                    }));
                    let volume = Default::default();
                    core.send(Command::WatchVideo { server: 1, session, stream, output, volume });
                }
                ("unwatch", Some(session)) => core.send(Command::UnwatchVideo { server: 1, session, stream }),
                ("volume", Some(session)) => {
                    let volume: f32 = words.next().unwrap().parse()?;
                    let volume = fireside_core::store::LocalUser { muted: volume == 0.0, volume };
                    core.send(Command::SetStreamVolume { server: 1, session, stream, volume });
                }
                (_, None) => {} // The share has just ended.
                other => anyhow::bail!("what's {other:?}?"),
            }
        }
    }
}
