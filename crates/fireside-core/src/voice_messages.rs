//! Recording and playing voice messages. They're sent and fetched as files on messages, like any
//! other (see [`crate::files`]), so nothing here talks to a server: what's recorded comes back as an
//! event, and goes nowhere until it's sent as a file.

use std::sync::Arc;

use fireside_audio::voice_message::{End, Progress, Recording, VoiceMessage};
use fireside_audio::{Audio, AudioEvent};

use crate::Event;

/// Numbers a recording, or a time something was played, to tell news of an older one apart. The
/// UI picks it.
pub type RunId = u64;

#[derive(Debug, Clone)]
pub enum VoiceMessageCommand {
    /// Opens the microphone and records a file of at most `max_bytes`. From now until
    /// [`Self::Release`] nothing goes from the microphone to a call.
    Record {
        run: RunId,
        max_bytes: u64,
    },
    /// Answered with [`VoiceMessageEvent::Recorded`], unless the recording ended by itself.
    Finish,
    /// Keeps the microphone from a call, and closes it if nothing else needs it: a recording is
    /// played where it could hear it, or one ended by itself.
    Hold,
    /// Lets the microphone go to a call again, and drops what's being recorded.
    Release,
    /// Plays one, in place of any that's playing.
    Play {
        run: RunId,
        message: Arc<VoiceMessage>,
        from_ms: u32,
    },
    Stop,
}

#[derive(Debug, Clone)]
pub enum VoiceMessageEvent {
    /// About 16 times a second. A microphone that can't be used is an [`Event::MicError`].
    Recording(Progress),
    /// A recording ended, asked to or because there was no room for more.
    Recorded(Recording),
    /// About 10 times a second. Speakers that can't be used are an [`Event::AudioError`].
    Playing { run: RunId, ms: u32 },
    /// One stopped playing by itself.
    Ended { run: RunId, end: End },
}

pub(crate) fn run(command: VoiceMessageCommand, audio: &Audio) {
    match command {
        VoiceMessageCommand::Record { run, max_bytes } => audio.start_recording(run, max_bytes),
        VoiceMessageCommand::Finish => audio.finish_recording(),
        VoiceMessageCommand::Hold => audio.hold_microphone(),
        VoiceMessageCommand::Release => audio.end_recording(),
        VoiceMessageCommand::Play { run, message, from_ms } => audio.play_message(run, message, from_ms),
        VoiceMessageCommand::Stop => audio.stop_message(),
    }
}

/// What the audio engine says about voice messages, or anything else it says.
pub(crate) fn event(event: AudioEvent) -> Result<Event, AudioEvent> {
    Ok(Event::VoiceMessage(match event {
        AudioEvent::Recording(progress) => VoiceMessageEvent::Recording(progress),
        AudioEvent::Recorded(recording) => VoiceMessageEvent::Recorded(recording),
        AudioEvent::MessagePlaying { run, ms } => VoiceMessageEvent::Playing { run, ms },
        AudioEvent::MessageEnded { run, end } => VoiceMessageEvent::Ended { run, end },
        other => return Err(other),
    }))
}
