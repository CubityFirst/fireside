//! Manual test of the whole voice path on one machine: microphone → voice activity → Opus encode
//! → datagram → jitter buffer → decode → mix → speakers. Use headphones, or you'll hear feedback.
//!
//! ```text
//! cargo run -p fireside-audio --example loopback -- [seconds] [threshold-dB] [music] [kbps]
//! ```
//!
//! Defaults: 10 seconds, -50 dBFS, Opus Voice (or stereo Opus Music) at 64 kbps, the system
//! default devices
//! (`LOOPBACK_INPUT` / `LOOPBACK_OUTPUT` pick others by name). Speak and you should hear yourself about
//! 60-100 ms late. Prints the devices, the input level, talk bursts and packet counts.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use fireside_audio::{Audio, AudioEvent, AudioSettings, Source, TransmitMode};
use fireside_proto::{VoiceCodec, VoiceSettings, voice};

fn main() {
    let mut args = std::env::args().skip(1);
    let seconds: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10);
    let threshold: f32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(-50.0);
    let codec = if args.next().as_deref() == Some("music") { VoiceCodec::OpusMusic } else { VoiceCodec::OpusVoice };
    let kbps: u32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(64);
    let voice_settings = VoiceSettings { codec, bitrate: kbps * 1000 }.clamped();
    println!(
        "{} at {} kbps, {} ch, {} ms packets",
        codec.label(),
        voice_settings.bitrate / 1000,
        codec.channels(),
        voice_settings.frame_ms()
    );

    let (inputs, outputs) = fireside_audio::list_devices();
    println!("inputs:  {inputs:?}");
    println!("outputs: {outputs:?}");

    let audio: Arc<OnceLock<Audio>> = Arc::default();
    let packets = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let largest = Arc::new(AtomicU64::new(0));
    let settings = AudioSettings {
        mode: TransmitMode::VoiceActivity,
        vad_threshold_db: threshold,
        input_device: std::env::var("LOOPBACK_INPUT").ok(),
        output_device: std::env::var("LOOPBACK_OUTPUT").ok(),
        ..AudioSettings::default()
    };
    let started = Instant::now();
    let engine = Audio::start(
        settings,
        move |event| match event {
            AudioEvent::InputLevel(db) => {
                let bar = "#".repeat(((db + 80.0).max(0.0) / 2.0) as usize);
                println!("{:6.2}s level {db:6.1} dBFS {bar}", started.elapsed().as_secs_f32());
            }
            other => println!("{:6.2}s {other:?}", started.elapsed().as_secs_f32()),
        },
        {
            let (audio, packets, bytes, largest) = (audio.clone(), packets.clone(), bytes.clone(), largest.clone());
            // Pretend to be the server: relay our own packets straight back as session 1.
            move |datagram: Vec<u8>| {
                let Some((seq, opus)) = voice::decode_outgoing(&datagram) else { return };
                packets.fetch_add(1, Ordering::Relaxed);
                bytes.fetch_add(opus.len() as u64, Ordering::Relaxed);
                largest.fetch_max(opus.len() as u64, Ordering::Relaxed);
                if let Some(audio) = audio.get() {
                    audio.push(Source { server: 0, session: 1 }, seq, opus);
                }
            }
        },
    );
    engine.set_codec(voice_settings);
    engine.set_transmit(true);
    engine.set_playback(true);
    engine.set_monitor(true);
    let _ = audio.set(engine);

    std::thread::sleep(Duration::from_secs(seconds));
    let n = packets.load(Ordering::Relaxed);
    let b = bytes.load(Ordering::Relaxed);
    let per_second = 1000 / voice_settings.frame_ms() as u64;
    println!(
        "sent {n} packets, {b} bytes of Opus ({} kbps while talking, largest packet {} bytes)",
        (b * 8 * per_second).checked_div(n).unwrap_or(0) / 1000,
        largest.load(Ordering::Relaxed)
    );
}
