//! Audio devices through cpal: listing, and opening capture and playback streams. Capture hands
//! over mono or stereo at the device rate; playback takes the mixer's 48 kHz stereo and converts
//! it to the device's rate and channel count.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, ErrorKind, FromSample, InputStreamTimestamp, SampleFormat, SizedSample, StreamConfig, StreamInstant,
    SupportedStreamConfig, SupportedStreamConfigRange,
};

use crate::mixer::{Mixer, TICK_LEN};
use crate::resample::Resampler;
use crate::{AudioDevice, MOST_LATE, SAMPLE_RATE, UNSAID};

/// The longest sound is believed to have been on its way, as the system can stall anywhere along it.
/// Beyond this the clock is nonsense.
const LONGEST_STALL: Duration = Duration::from_secs(60);
/// More than any stream's clock rounds off.
const ROUNDING: Duration = Duration::from_micros(1);
const BUILD_TIMEOUT: Option<Duration> = Some(Duration::from_secs(3));

/// Input and output devices, as accepted by [`crate::Audio::set_devices`].
pub fn list_devices() -> (Vec<AudioDevice>, Vec<AudioDevice>) {
    let host = cpal::default_host();
    let list = |devices: Result<Vec<Device>, cpal::Error>| -> Vec<AudioDevice> {
        let mut seen = HashSet::new();
        let devices = devices.unwrap_or_default();
        devices.iter().filter_map(describe).filter(|device| seen.insert(device.clone())).collect()
    };
    let inputs = list(host.input_devices().map(Iterator::collect));
    let outputs = list(host.output_devices().map(Iterator::collect));
    (inputs, outputs)
}

fn describe(device: &Device) -> Option<AudioDevice> {
    Some(AudioDevice { name: device_name(device)?, id: device.id().ok().map(|id| id.id().to_owned()) })
}

fn device_name(device: &Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_owned())
}

/// The chosen device, or the default one when `chosen` is `None`. A chosen device that's missing is
/// an error rather than a silent fallback, so the user hears about it.
fn find(input: bool, chosen: Option<&AudioDevice>) -> Result<Device, String> {
    let host = cpal::default_host();
    let kind = if input { "input" } else { "output" };
    match chosen {
        None => {
            let device = if input {
                host.default_input_device()
            } else {
                default_comms_output(&host).or_else(|| host.default_output_device())
            };
            device.ok_or_else(|| format!("no default audio {kind} device"))
        }
        Some(chosen) => {
            let devices = if input { host.input_devices() } else { host.output_devices() }
                .map_err(|e| format!("couldn't list audio {kind} devices: {e}"))?;
            chosen
                .find(devices.filter_map(|device| Some((describe(&device)?, device))))
                .ok_or_else(|| format!("audio {kind} device \"{}\" isn't available", chosen.name))
        }
    }
}

/// Windows' default communications device, which people point at their headset while music and
/// games go to the console default.
#[cfg(windows)]
fn default_comms_output(host: &cpal::Host) -> Option<Device> {
    use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eCommunications, eRender};
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    };

    // SAFETY: plain COM calls on this thread. CoInitializeEx may report the thread already
    // initialised in another mode, which is fine for these calls. The id string is freed once
    // copied.
    let id = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eCommunications).ok()?;
        let raw = device.GetId().ok()?;
        let id = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        id?
    };
    let id = cpal::DeviceId::new(cpal::HostId::Wasapi, id);
    let device = host.output_devices().ok()?.find(|d| d.id().ok().as_ref() == Some(&id));
    tracing::debug!("default communications output: {:?}", device.as_ref().and_then(device_name));
    device
}

#[cfg(not(windows))]
fn default_comms_output(_: &cpal::Host) -> Option<Device> {
    None
}

/// What to open a device with: 48 kHz as it is, or else see [`best_config`].
fn choose_config(device: &Device, label: &str, input: bool) -> Result<SupportedStreamConfig, String> {
    let default = if input { device.default_input_config() } else { device.default_output_config() }.map_err(|e| {
        let kind = if input { "microphone" } else { "speakers" };
        format!("couldn't open the {kind} ({label}): {e}")
    })?;
    if default.sample_rate() == SAMPLE_RATE && supported_format(default.sample_format()) {
        return Ok(default);
    }
    let ranges: Vec<_> = if input {
        device.supported_input_configs().map(Iterator::collect).unwrap_or_default()
    } else {
        device.supported_output_configs().map(Iterator::collect).unwrap_or_default()
    };
    Ok(best_config(default, &ranges))
}

/// Prefers 48 kHz (no resampling) in the device's default format and channel count, then 48 kHz
/// in the best format we handle, then the device default, then any other rate in a format we
/// handle: ALSA hardware can default to 24-bit samples, which we don't.
fn best_config(default: SupportedStreamConfig, ranges: &[SupportedStreamConfigRange]) -> SupportedStreamConfig {
    let handled = || ranges.iter().filter(|r| supported_format(r.sample_format()));
    let at_48k = || handled().filter(|r| r.contains_rate(SAMPLE_RATE));
    let same_shape =
        at_48k().find(|r| r.channels() == default.channels() && r.sample_format() == default.sample_format());
    if let Some(range) = same_shape.or_else(|| at_48k().max_by(|a, b| a.cmp_default_heuristics(b))) {
        return range.with_sample_rate(SAMPLE_RATE);
    }
    if supported_format(default.sample_format()) {
        return default;
    }
    handled()
        .max_by(|a, b| a.cmp_default_heuristics(b))
        .map_or(default, |r| r.try_with_standard_sample_rate().unwrap_or_else(|| r.with_max_sample_rate()))
}

fn supported_format(format: SampleFormat) -> bool {
    matches!(
        format,
        SampleFormat::F32
            | SampleFormat::F64
            | SampleFormat::I16
            | SampleFormat::I32
            | SampleFormat::U16
            | SampleFormat::I8
            | SampleFormat::U8
    )
}

/// Errors that leave the stream running.
pub fn is_recoverable(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied)
}

/// An open stream, which its own callback can read the clock of. Closes when dropped.
pub struct Open {
    stream: Shared,
    calls: Calls,
}

/// How often a stream's callback has run, which wraps around.
type Calls = Arc<AtomicU32>;

type Shared = Arc<Mutex<Option<cpal::Stream>>>;

impl Open {
    /// Changes for as long as the device takes or gives sound.
    pub fn calls(&self) -> u32 {
        self.calls.load(Ordering::Relaxed)
    }

    /// Stands in for a stream where there are no devices.
    #[cfg(test)]
    pub fn nothing() -> Self {
        Self { stream: Shared::default(), calls: Calls::default() }
    }

    /// As if its callback ran.
    #[cfg(test)]
    pub fn call(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // Taken out first: closing it waits for a callback that may want the lock.
        let stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(stream);
    }
}

/// Opens the microphone. `prepare(channels)` runs before anything arrives, on this thread, and
/// `on_audio((now, age), (rate, channels), samples)` gets each chunk on the device's callback
/// thread, with how long before `now` its first sample was captured (see [`captured_ago`]): mono
/// from a one-channel device, else interleaved stereo (see [`fold_to_stereo`]).
pub fn open_input(
    chosen: Option<&AudioDevice>,
    prepare: impl FnOnce(usize),
    on_audio: impl FnMut((Instant, Duration), (u32, usize), &[f32]) + Send + 'static,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<(Open, String), String> {
    let device = find(true, chosen)?;
    let label = device_name(&device).unwrap_or_else(|| "input".into());
    let supported = choose_config(&device, &label, true)?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.config();
    prepare(config.channels.clamp(1, 2) as usize);
    let open = Open { stream: Shared::default(), calls: Calls::default() };
    let own = (open.stream.clone(), open.calls.clone());
    let stream = match format {
        SampleFormat::F32 => build_input::<f32>(&device, config, own, on_audio, on_error),
        SampleFormat::F64 => build_input::<f64>(&device, config, own, on_audio, on_error),
        SampleFormat::I16 => build_input::<i16>(&device, config, own, on_audio, on_error),
        SampleFormat::I32 => build_input::<i32>(&device, config, own, on_audio, on_error),
        SampleFormat::U16 => build_input::<u16>(&device, config, own, on_audio, on_error),
        SampleFormat::I8 => build_input::<i8>(&device, config, own, on_audio, on_error),
        SampleFormat::U8 => build_input::<u8>(&device, config, own, on_audio, on_error),
        other => return Err(format!("{label}: unsupported sample format {other}")),
    }
    .map_err(|e| format!("{label}: {e}"))?;
    stream.play().map_err(|e| format!("{label}: {e}"))?;
    *open.stream.lock().unwrap() = Some(stream);
    Ok((open, label))
}

fn build_input<T>(
    device: &Device,
    config: StreamConfig,
    (clock, calls): (Shared, Calls),
    mut on_audio: impl FnMut((Instant, Duration), (u32, usize), &[f32]) + Send + 'static,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let rate = config.sample_rate;
    let mut converted = Vec::new();
    device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], info: &cpal::InputCallbackInfo| {
            calls.fetch_add(1, Ordering::Relaxed);
            // In this order: whatever happens in between makes the sound older, never newer.
            let now = Instant::now();
            // `None` for a moment while the stream opens or closes.
            let stream_now = clock.try_lock().ok().and_then(|stream| Some(stream.as_ref()?.now()));
            let captured = (now, captured_ago(info.timestamp(), stream_now, data.len() / channels, rate));
            converted.clear();
            if channels == 1 {
                converted.extend(data.iter().map(|s| s.to_sample::<f32>()));
                on_audio(captured, (rate, 1), &converted);
            } else {
                fold_to_stereo(data, channels, &mut converted);
                on_audio(captured, (rate, 2), &converted);
            }
        },
        on_error,
        BUILD_TIMEOUT,
    )
}

/// How long ago the first of `len` samples was captured, by the stream's own clock, which says
/// `now`: never less than it was, as sound taken for newer could be sent when it mustn't be.
/// `stamp.callback` is from before our callback ran, which can be a while.
///
/// A driver that claims less than the samples last doesn't know, and one that claims more than
/// [`LONGEST_STALL`] makes it up. Neither is silenced for good. One that's wrong by less can't be
/// told from a stall, so each press stays silent for as long as it claims.
pub fn captured_ago(stamp: InputStreamTimestamp, now: Option<StreamInstant>, len: usize, rate: u32) -> Duration {
    let Some(now) = now else { return Duration::MAX };
    let lasts = Duration::from_secs_f64(len as f64 / f64::from(rate.max(1)));
    // Linux reads the clock when the device last reported progress, up to a chunk ago.
    let progress = if cfg!(target_os = "linux") { lasts } else { Duration::ZERO };
    let waited = now.duration_since(stamp.callback);
    let claims = stamp.callback.duration_since(stamp.capture);
    let held = match claims {
        _ if waited > LONGEST_STALL => return lasts + MOST_LATE,
        _ if claims > LONGEST_STALL => lasts + MOST_LATE,
        _ if claims < lasts => lasts + UNSAID,
        _ => claims,
    };
    held + waited + progress + ROUNDING
}

/// Interleaved stereo from a device with `channels` (2 or more): even-numbered channels average
/// into the left, odd ones into the right. Two channels pass straight through.
fn fold_to_stereo<T>(data: &[T], channels: usize, out: &mut Vec<f32>)
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let left_scale = 1.0 / channels.div_ceil(2) as f32;
    let right_scale = 1.0 / (channels / 2) as f32;
    for frame in data.chunks_exact(channels) {
        let (mut left, mut right) = (0.0, 0.0);
        for (i, s) in frame.iter().enumerate() {
            if i % 2 == 0 {
                left += s.to_sample::<f32>();
            } else {
                right += s.to_sample::<f32>();
            }
        }
        out.extend([left * left_scale, right * right_scale]);
    }
}

/// Writes interleaved stereo `(left, right)` to one device frame of any width: averaged for
/// mono, left and right first with their average in any further channels (centre, surrounds),
/// which keeps voice audible on every speaker.
fn write_frame<T: SizedSample + FromSample<f32>>(frame: &mut [T], left: f32, right: f32) {
    match frame {
        [mono] => *mono = T::from_sample((left + right) * 0.5),
        [l, r, rest @ ..] => {
            *l = T::from_sample(left);
            *r = T::from_sample(right);
            rest.fill(T::from_sample((left + right) * 0.5));
        }
        [] => {}
    }
}

/// Opens the speakers, playing whatever `mixer` renders.
pub fn open_output(
    chosen: Option<&AudioDevice>,
    mixer: Arc<Mutex<Mixer>>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<(Open, String), String> {
    let device = find(false, chosen)?;
    let label = device_name(&device).unwrap_or_else(|| "output".into());
    let supported = choose_config(&device, &label, false)?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.config();
    let open = Open { stream: Shared::default(), calls: Calls::default() };
    let calls = open.calls.clone();
    let stream = match format {
        SampleFormat::F32 => build_output::<f32>(&device, config, calls, mixer, on_error),
        SampleFormat::F64 => build_output::<f64>(&device, config, calls, mixer, on_error),
        SampleFormat::I16 => build_output::<i16>(&device, config, calls, mixer, on_error),
        SampleFormat::I32 => build_output::<i32>(&device, config, calls, mixer, on_error),
        SampleFormat::U16 => build_output::<u16>(&device, config, calls, mixer, on_error),
        SampleFormat::I8 => build_output::<i8>(&device, config, calls, mixer, on_error),
        SampleFormat::U8 => build_output::<u8>(&device, config, calls, mixer, on_error),
        other => return Err(format!("{label}: unsupported sample format {other}")),
    }
    .map_err(|e| format!("{label}: {e}"))?;
    stream.play().map_err(|e| format!("{label}: {e}"))?;
    *open.stream.lock().unwrap() = Some(stream);
    Ok((open, label))
}

fn build_output<T>(
    device: &Device,
    config: StreamConfig,
    calls: Calls,
    mixer: Arc<Mutex<Mixer>>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels.max(1) as usize;
    let rate = config.sample_rate;
    let mut resampler = Resampler::with_channels(SAMPLE_RATE, rate, 2);
    // Interleaved stereo at the device rate.
    let mut pending: VecDeque<f32> = VecDeque::with_capacity(TICK_LEN * 4);
    let mut tick = vec![0.0f32; TICK_LEN];
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], info| {
            calls.fetch_add(1, Ordering::Relaxed);
            let needed = data.len() / channels * 2;
            if pending.len() < needed {
                // A poisoned lock means a panic elsewhere already; play silence rather than die.
                if let Ok(mut mixer) = mixer.lock() {
                    let time = info.timestamp();
                    let device = time.playback.checked_duration_since(time.callback).unwrap_or_default();
                    while pending.len() < needed {
                        let queued = Duration::from_secs_f64((pending.len() / 2) as f64 / f64::from(rate));
                        mixer.set_delay(device + queued);
                        mixer.render(&mut tick);
                        resampler.process(&tick, &mut pending);
                    }
                }
            }
            for frame in data.chunks_mut(channels) {
                let left = pending.pop_front().unwrap_or(0.0);
                let right = pending.pop_front().unwrap_or(0.0);
                write_frame(frame, left, right);
            }
        },
        on_error,
        BUILD_TIMEOUT,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20 ms at 48 kHz captured, stamped and taken by our callback at these times in ms.
    fn ago(capture: u64, callback: u64, now: u64) -> Duration {
        let at = StreamInstant::from_millis;
        let stamp = InputStreamTimestamp { capture: at(capture), callback: at(callback) };
        let ago = captured_ago(stamp, Some(at(now)), 960, 48_000);
        if cfg!(target_os = "linux") { ago - Duration::from_millis(20) } else { ago }
    }

    /// `ago` is barely more than `ms`.
    fn about(ago: Duration, ms: u64) -> bool {
        ago > Duration::from_millis(ms) && ago <= Duration::from_millis(ms) + ROUNDING
    }

    #[test]
    fn a_callback_that_starts_late_makes_the_sound_older() {
        // Captured from 0 to 20 ms, stamped at 20, and only taken at 50.
        assert!(about(ago(0, 20, 50), 50));
        assert!(about(ago(1000, 1035, 1035), 35));
        // Held up for long, after it was stamped or before.
        assert!(about(ago(1000, 1020, 6000), 5000));
        assert!(about(ago(0, 2500, 2500), 2500));
        // The driver doesn't say, or makes it up: that much later than what's assumed.
        assert!(about(ago(1000, 1000, 1030), 70));
        assert!(about(ago(0, 90_000, 92_500), 4520));
    }

    #[test]
    fn capture_times_are_believable() {
        assert!(about(ago(1000, 1600, 1600), 600));
        assert!(about(ago(1000, 1000, 1000), 40));
        assert!(about(ago(1000, 900, 1000), 140), "captured after it was handed over");
        // Clocks that stand still, or are something else altogether.
        assert!(about(ago(0, 1_000_000, 1_000_000), 2020));
        for capture in [0, 2_000_000] {
            let stamp =
                InputStreamTimestamp { capture: StreamInstant::from_millis(capture), callback: StreamInstant::ZERO };
            let now = Some(StreamInstant::from_millis(1_000_000));
            assert_eq!(captured_ago(stamp, now, 960, 48_000), Duration::from_millis(2020));
        }
        let stamp = InputStreamTimestamp { capture: StreamInstant::ZERO, callback: StreamInstant::ZERO };
        assert_eq!(captured_ago(stamp, None, 960, 48_000), Duration::MAX);
    }

    #[test]
    fn a_format_we_handle_is_picked_over_the_default() {
        let range = |channels, min, max, format| {
            SupportedStreamConfigRange::new(channels, min, max, cpal::SupportedBufferSize::Unknown, format)
        };
        let (short, long, float) = (SampleFormat::I16, SampleFormat::I24, SampleFormat::F32);
        let best = |default: SupportedStreamConfigRange, ranges: &[SupportedStreamConfigRange]| {
            let best = best_config(default.with_max_sample_rate(), ranges);
            (best.channels(), best.sample_rate(), best.sample_format())
        };
        // Hardware that also offers 16 bits, at 48 kHz or not.
        let hardware =
            [range(1, 48_000, 48_000, short), range(2, 48_000, 48_000, short), range(2, 48_000, 48_000, long)];
        assert_eq!(best(hardware[2], &hardware), (2, 48_000, short));
        let slow = [range(2, 44_100, 44_100, short), range(2, 44_100, 44_100, long)];
        assert_eq!(best(slow[1], &slow), (2, 44_100, short));
        // Nothing we handle: the error names what it wants.
        assert_eq!(best(slow[1], &slow[1..]), (2, 44_100, long));
        // The default's own format and channels at 48 kHz, or else the default.
        let default = range(1, 44_100, 44_100, short);
        let ranges = [default, range(2, 8_000, 96_000, float), range(1, 8_000, 96_000, short)];
        assert_eq!(best(default, &ranges), (1, 48_000, short));
        assert_eq!(best(default, &ranges[..1]), (1, 44_100, short));
    }

    #[test]
    fn folds_device_channels_to_stereo() {
        let mut out = Vec::new();
        fold_to_stereo(&[0.5f32, -0.5, 0.25, -0.25], 2, &mut out);
        assert_eq!(out, vec![0.5, -0.5, 0.25, -0.25]);
        out.clear();
        // Four channels: 0 and 2 go left, 1 and 3 right.
        fold_to_stereo(&[0.2f32, 0.4, 0.6, 0.8], 4, &mut out);
        assert!((out[0] - 0.4).abs() < 1e-6 && (out[1] - 0.6).abs() < 1e-6, "{out:?}");
        out.clear();
        fold_to_stereo(&[16384i16, -16384, 0], 3, &mut out);
        assert!((out[0] - 0.25).abs() < 1e-3 && (out[1] + 0.5).abs() < 1e-3, "{out:?}");
    }

    #[test]
    fn writes_stereo_to_any_device_width() {
        let mut mono = [0.0f32];
        write_frame(&mut mono, 0.5, 0.1);
        assert!((mono[0] - 0.3).abs() < 1e-6);
        let mut stereo = [0.0f32; 2];
        write_frame(&mut stereo, 0.5, 0.1);
        assert_eq!(stereo, [0.5, 0.1]);
        let mut surround = [0i16; 6];
        write_frame(&mut surround, 0.5, -0.5);
        assert_eq!(&surround[..2], &[16384, -16384]);
        assert!(surround[2..].iter().all(|&s| s == 0));
    }
}
