//! Audio devices through cpal: listing, and opening capture and playback streams that convert to
//! and from 48 kHz mono.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig, SupportedStreamConfig};

use crate::mixer::Mixer;
use crate::resample::Resampler;
use crate::{FRAME_SAMPLES, SAMPLE_RATE};

const BUILD_TIMEOUT: Option<Duration> = Some(Duration::from_secs(3));

/// Input and output device names, as accepted by [`crate::Audio::set_devices`].
pub fn list_devices() -> (Vec<String>, Vec<String>) {
    let host = cpal::default_host();
    let names = |devices: Result<Vec<Device>, cpal::Error>| -> Vec<String> {
        let mut names: Vec<String> = devices.unwrap_or_default().iter().filter_map(device_name).collect();
        names.dedup();
        names
    };
    let inputs = names(host.input_devices().map(Iterator::collect));
    let outputs = names(host.output_devices().map(Iterator::collect));
    (inputs, outputs)
}

fn device_name(device: &Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_owned())
}

/// The named device, or the default one when `name` is `None`. A named device that's missing is
/// an error rather than a silent fallback, so the user hears about it.
fn find(input: bool, name: Option<&str>) -> Result<Device, String> {
    let host = cpal::default_host();
    let kind = if input { "input" } else { "output" };
    match name {
        None => {
            let device = if input {
                host.default_input_device()
            } else {
                default_comms_output(&host).or_else(|| host.default_output_device())
            };
            device.ok_or_else(|| format!("no default audio {kind} device"))
        }
        Some(name) => {
            let devices = if input { host.input_devices() } else { host.output_devices() };
            devices
                .map_err(|e| format!("couldn't list audio {kind} devices: {e}"))?
                .find(|d| device_name(d).as_deref() == Some(name))
                .ok_or_else(|| format!("audio {kind} device \"{name}\" isn't available"))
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

/// Prefers 48 kHz (no resampling) in the device's default format and channel count, then 48 kHz
/// in any format we handle, then the device default.
fn choose_config(device: &Device, input: bool) -> Result<SupportedStreamConfig, String> {
    let default = if input { device.default_input_config() } else { device.default_output_config() }
        .map_err(|e| e.to_string())?;
    if default.sample_rate() == SAMPLE_RATE {
        return Ok(default);
    }
    let ranges: Vec<_> = if input {
        device.supported_input_configs().map(Iterator::collect).unwrap_or_default()
    } else {
        device.supported_output_configs().map(Iterator::collect).unwrap_or_default()
    };
    let fits =
        |r: &cpal::SupportedStreamConfigRange| r.min_sample_rate() <= SAMPLE_RATE && SAMPLE_RATE <= r.max_sample_rate();
    let same_shape = ranges
        .iter()
        .find(|r| fits(r) && r.channels() == default.channels() && r.sample_format() == default.sample_format());
    let any = || ranges.iter().find(|r| fits(r) && supported_format(r.sample_format()));
    Ok(match same_shape.or_else(any) {
        Some(range) => range.with_sample_rate(SAMPLE_RATE),
        None => default,
    })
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

/// Opens the microphone. `on_audio(rate, samples)` gets each chunk, downmixed to mono, on the
/// device's callback thread.
pub fn open_input(
    name: Option<&str>,
    on_audio: impl FnMut(u32, &[f32]) + Send + 'static,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<(cpal::Stream, String), String> {
    let device = find(true, name)?;
    let label = device_name(&device).unwrap_or_else(|| "input".into());
    let supported = choose_config(&device, true)?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.config();
    let stream = match format {
        SampleFormat::F32 => build_input::<f32>(&device, config, on_audio, on_error),
        SampleFormat::F64 => build_input::<f64>(&device, config, on_audio, on_error),
        SampleFormat::I16 => build_input::<i16>(&device, config, on_audio, on_error),
        SampleFormat::I32 => build_input::<i32>(&device, config, on_audio, on_error),
        SampleFormat::U16 => build_input::<u16>(&device, config, on_audio, on_error),
        SampleFormat::I8 => build_input::<i8>(&device, config, on_audio, on_error),
        SampleFormat::U8 => build_input::<u8>(&device, config, on_audio, on_error),
        other => return Err(format!("{label}: unsupported sample format {other}")),
    }
    .map_err(|e| format!("{label}: {e}"))?;
    stream.play().map_err(|e| format!("{label}: {e}"))?;
    Ok((stream, label))
}

fn build_input<T>(
    device: &Device,
    config: StreamConfig,
    mut on_audio: impl FnMut(u32, &[f32]) + Send + 'static,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let rate = config.sample_rate;
    let scale = 1.0 / channels as f32;
    let mut mono = Vec::new();
    device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            mono.clear();
            mono.extend(
                data.chunks(channels).map(|frame| frame.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() * scale),
            );
            on_audio(rate, &mono);
        },
        on_error,
        BUILD_TIMEOUT,
    )
}

/// Opens the speakers, playing whatever `mixer` renders.
pub fn open_output(
    name: Option<&str>,
    mixer: Arc<Mutex<Mixer>>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<(cpal::Stream, String), String> {
    let device = find(false, name)?;
    let label = device_name(&device).unwrap_or_else(|| "output".into());
    let supported = choose_config(&device, false)?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.config();
    let stream = match format {
        SampleFormat::F32 => build_output::<f32>(&device, config, mixer, on_error),
        SampleFormat::F64 => build_output::<f64>(&device, config, mixer, on_error),
        SampleFormat::I16 => build_output::<i16>(&device, config, mixer, on_error),
        SampleFormat::I32 => build_output::<i32>(&device, config, mixer, on_error),
        SampleFormat::U16 => build_output::<u16>(&device, config, mixer, on_error),
        SampleFormat::I8 => build_output::<i8>(&device, config, mixer, on_error),
        SampleFormat::U8 => build_output::<u8>(&device, config, mixer, on_error),
        other => return Err(format!("{label}: unsupported sample format {other}")),
    }
    .map_err(|e| format!("{label}: {e}"))?;
    stream.play().map_err(|e| format!("{label}: {e}"))?;
    Ok((stream, label))
}

fn build_output<T>(
    device: &Device,
    config: StreamConfig,
    mixer: Arc<Mutex<Mixer>>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels.max(1) as usize;
    let mut resampler = Resampler::new(SAMPLE_RATE, config.sample_rate);
    let mut pending: VecDeque<f32> = VecDeque::with_capacity(FRAME_SAMPLES * 4);
    let mut tick = vec![0.0f32; FRAME_SAMPLES];
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _| {
            let frames = data.len() / channels;
            if pending.len() < frames {
                // A poisoned lock means a panic elsewhere already; play silence rather than die.
                if let Ok(mut mixer) = mixer.lock() {
                    while pending.len() < frames {
                        mixer.render(&mut tick);
                        resampler.process(&tick, &mut pending);
                    }
                }
            }
            for frame in data.chunks_mut(channels) {
                let s = T::from_sample(pending.pop_front().unwrap_or(0.0));
                frame.fill(s);
            }
        },
        on_error,
        BUILD_TIMEOUT,
    )
}
