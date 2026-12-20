//! Audio devices through cpal: listing, and opening capture and playback streams. Capture hands
//! over mono or stereo at the device rate; playback takes the mixer's 48 kHz stereo and converts
//! it to the device's rate and channel count.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig, SupportedStreamConfig};

use crate::SAMPLE_RATE;
use crate::mixer::{Mixer, TICK_LEN};
use crate::resample::Resampler;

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

/// Opens the microphone. `on_audio(rate, channels, samples)` gets each chunk on the device's
/// callback thread: mono from a one-channel device, else interleaved stereo (see
/// [`fold_to_stereo`]).
pub fn open_input(
    name: Option<&str>,
    on_audio: impl FnMut(u32, usize, &[f32]) + Send + 'static,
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
    mut on_audio: impl FnMut(u32, usize, &[f32]) + Send + 'static,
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
        move |data: &[T], _| {
            converted.clear();
            if channels == 1 {
                converted.extend(data.iter().map(|s| s.to_sample::<f32>()));
                on_audio(rate, 1, &converted);
            } else {
                fold_to_stereo(data, channels, &mut converted);
                on_audio(rate, 2, &converted);
            }
        },
        on_error,
        BUILD_TIMEOUT,
    )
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
/// which keeps voice audible on every speaker as before stereo.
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
    let mut resampler = Resampler::with_channels(SAMPLE_RATE, config.sample_rate, 2);
    // Interleaved stereo at the device rate.
    let mut pending: VecDeque<f32> = VecDeque::with_capacity(TICK_LEN * 4);
    let mut tick = vec![0.0f32; TICK_LEN];
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _| {
            let needed = data.len() / channels * 2;
            if pending.len() < needed {
                // A poisoned lock means a panic elsewhere already; play silence rather than die.
                if let Ok(mut mixer) = mixer.lock() {
                    while pending.len() < needed {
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
