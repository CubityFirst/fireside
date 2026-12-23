//! End-to-end test of sound with screen shares, on Windows, against a running test server.
//!
//! ```text
//! cargo run -p fireside-core --example stream_sound -- "fireside://localhost:7799?fp=..." \
//!     <admin privilege key> <scratch dir>
//! ```
//!
//! It shares a window of a small program of its own ([`tone`]) that flashes and beeps every
//! second, watches it from other processes ([`viewer`]), and records what each of those really
//! plays, the way it records the shared program: with [`fireside_audio::app_sound`]. All sound is
//! generated and close to inaudible (-50 dBFS), apart from the app's own chimes. Nobody's
//! microphone opens: everyone is muted.
//!
//! It checks, in order: refusals, that sound is off unless asked for, who receives it, that it's
//! in step with the picture, volume, mute and deafen, that the sharer's own output and other
//! programs stay out of it, moderation, late joiners, packet loss, quiet, another output device,
//! turning it off, the program starting Fireside, the program exiting, and that nothing is left
//! running.
//!
//! `stream_sound share <invite link> <scratch dir> <seconds>` only shares that window, to watch it
//! from something else, like a browser.

#[cfg(windows)]
mod checks;
#[cfg(windows)]
mod tone;
#[cfg(windows)]
mod viewer;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["tone"] => tone::run(),
        ["child"] => tone::child(),
        ["viewer", link, home] => return viewer::run(link, home),
        ["share", link, scratch, secs] => return checks::share(link, std::path::Path::new(scratch), secs.parse()?),
        [link, key, scratch] => return checks::run(link, key, std::path::Path::new(scratch)),
        _ => anyhow::bail!("usage: stream_sound <invite link> <admin privilege key> <scratch dir>"),
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    println!("only Windows can capture an application's sound");
}

/// Microseconds since the Unix epoch.
#[cfg(windows)]
fn now() -> i64 {
    fireside_audio::stream_sound::now_us()
}

/// A muted client with its files in `home`, connecting to `link`.
#[cfg(windows)]
fn client(
    link: &str,
    home: &str,
    privilege_key: Option<String>,
) -> anyhow::Result<(fireside_core::CoreHandle, std::sync::mpsc::Receiver<fireside_core::Event>)> {
    use fireside_core::store;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .try_init();
    let invite = fireside_core::invite::parse(link).map_err(anyhow::Error::msg)?;
    let paths = store::Paths { dir: home.into() };
    std::fs::create_dir_all(home)?;
    let identity = store::load_or_create_identity(&paths.identity())?;
    let (tx, events) = std::sync::mpsc::channel();
    let config = fireside_core::CoreConfig {
        identity,
        paths,
        auto_update_check: false,
        self_mute: true,
        self_deaf: false,
        audio: fireside_core::AudioConfig { output_volume: 0.5, ..Default::default() },
    };
    let core = fireside_core::start(config, move |e| drop(tx.send(e)));
    let (address, fingerprint) = (invite.address, invite.fingerprint);
    core.send(fireside_core::Command::Connect { server: 1, address, fingerprint, privilege_key });
    Ok((core, events))
}
