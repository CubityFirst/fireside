//! Cameras through Media Foundation's source reader.
//!
//! The reader runs on a thread of its own, in synchronous mode: `ReadSample` blocks until the
//! camera delivers the next frame. We pick one of the camera's native formats (see
//! [`super::choose`]), then ask for RGB32 output; the reader loads an MJPEG decoder and a colour
//! converter as needed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaType, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_HW_MFT_FAILED_START_STREAMING,
    MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED, MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_VERSION,
    MFCreateAttributes, MFCreateDeviceSource, MFCreateMediaType, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup, MFVideoFormat_I420,
    MFVideoFormat_IYUV, MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoFormat_YUY2,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::core::{GUID, HSTRING, Interface, PWSTR};

use super::{CameraDevice, CameraId, Format, choose};
use crate::capture::{CapturedFrame, FrameSlot, now_us};

/// Longest to wait for a camera to open before giving up on it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest to wait for the capture thread to let go of the camera when turning it off.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// `MF_SOURCE_READER_FIRST_VIDEO_STREAM` as the `u32` the reader's methods take.
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

pub fn supported() -> bool {
    true
}

/// COM and Media Foundation for the current thread, for as long as this lives.
struct Mf {
    uninit_com: bool,
}

impl Mf {
    fn start() -> Result<Self, String> {
        // S_FALSE (already initialised) also needs a matching CoUninitialize; a thread that's
        // already single-threaded (RPC_E_CHANGED_MODE) works too, but mustn't be uninitialised.
        let uninit_com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if uninit_com {
                unsafe { CoUninitialize() };
            }
            return Err(format!("couldn't start Media Foundation: {e}"));
        }
        Ok(Self { uninit_com })
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.uninit_com {
                CoUninitialize();
            }
        }
    }
}

fn attributes(size: u32) -> windows::core::Result<IMFAttributes> {
    let mut attrs = None;
    unsafe { MFCreateAttributes(&mut attrs, size)? };
    attrs.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))
}

fn string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut len = 0u32;
    unsafe {
        attrs.GetAllocatedString(key, &mut value, &mut len).ok()?;
        let s = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as *const _));
        s
    }
}

pub fn list() -> Result<Vec<CameraDevice>, String> {
    let _mf = Mf::start()?;
    let attrs = attributes(1).map_err(|e| format!("couldn't list cameras: {e}"))?;
    let mut devices: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        attrs
            .SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
            .map_err(|e| format!("couldn't list cameras: {e}"))?;
        MFEnumDeviceSources(&attrs, &mut devices, &mut count).map_err(|e| format!("couldn't list cameras: {e}"))?;
    }
    let mut cameras = Vec::new();
    if !devices.is_null() {
        let slots = unsafe { std::slice::from_raw_parts_mut(devices, count as usize) };
        for slot in slots {
            // Taken, so each activation object is released as it goes out of scope.
            let Some(device) = slot.take() else { continue };
            let Some(link) = string(&device, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK) else {
                continue;
            };
            let name = string(&device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_else(|| "Camera".to_owned());
            cameras.push(CameraDevice { id: CameraId(link), name });
        }
        unsafe { CoTaskMemFree(Some(devices as *const _)) };
    }
    Ok(cameras)
}

pub fn start(
    camera: &CameraId,
    want: (u32, u32),
    fps: u32,
    slot: Arc<FrameSlot>,
) -> Result<Box<dyn FnOnce() + Send>, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (opened_tx, opened_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    // Dropped when the thread ends, which is how `stop` knows the camera is free again.
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let link = camera.0.clone();
    std::thread::Builder::new()
        .name("fireside-camera".into())
        .spawn({
            let (stop, slot) = (stop.clone(), slot.clone());
            move || {
                let _done = done_tx;
                let opened = Mf::start().and_then(|mf| open(&link, want, fps).map(|reader| (mf, reader)));
                let (_mf, reader) = match opened {
                    Ok(ok) => ok,
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                        return;
                    }
                };
                let _ = opened_tx.send(Ok(()));
                if let Err(e) = run(&reader, &stop, &slot) {
                    tracing::warn!("camera stopped: {e}");
                }
                slot.close();
            }
        })
        .map_err(|e| format!("couldn't start the camera thread: {e}"))?;
    match opened_rx.recv_timeout(OPEN_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            return Err("the camera didn't start in time".into());
        }
    }
    Ok(Box::new(move || {
        stop.store(true, Ordering::Relaxed);
        slot.close();
        // A camera delivers a frame every few dozen milliseconds, so the thread notices soon.
        // Waiting means turning the same camera straight back on finds it free.
        let _ = done_rx.recv_timeout(CLOSE_TIMEOUT);
    }))
}

/// Explains the errors people can do something about.
fn describe(e: &windows::core::Error) -> String {
    match e.code() {
        E_ACCESSDENIED => "Windows is blocking camera access. Allow desktop apps to use the camera in Settings > \
                           Privacy & security > Camera."
            .to_owned(),
        MF_E_HW_MFT_FAILED_START_STREAMING | MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED => {
            "the camera is in use by another app".to_owned()
        }
        MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED => "the camera was unplugged".to_owned(),
        _ => format!("couldn't open the camera: {e}"),
    }
}

/// Opens the camera, picks its format and asks for RGB32.
fn open(link: &str, want: (u32, u32), fps: u32) -> Result<IMFSourceReader, String> {
    let fail = |e: windows::core::Error| describe(&e);
    unsafe {
        let attrs = attributes(2).map_err(fail)?;
        attrs
            .SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
            .map_err(fail)?;
        attrs
            .SetString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, &HSTRING::from(link))
            .map_err(fail)?;
        let source = MFCreateDeviceSource(&attrs).map_err(fail)?;

        let options = attributes(2).map_err(fail)?;
        options.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1).map_err(fail)?;
        options.SetUINT32(&MF_LOW_LATENCY, 1).map_err(fail)?;
        let reader = MFCreateSourceReaderFromMediaSource(&source, &options).map_err(fail)?;

        let mut native = Vec::new();
        let mut formats = Vec::new();
        while let Ok(media_type) = reader.GetNativeMediaType(VIDEO, native.len() as u32) {
            let (width, height) = split(media_type.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
            let (num, den) = split(media_type.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0));
            let cost = media_type.GetGUID(&MF_MT_SUBTYPE).map_or(9, |subtype| cost(&subtype));
            let fps = (u64::from(num) + u64::from(den) / 2).checked_div(u64::from(den)).unwrap_or(0);
            formats.push(Format { width, height, fps: fps as u32, cost });
            native.push(media_type);
        }
        let chosen = choose(&formats, want, fps).ok_or("the camera didn't offer any video formats")?;
        let format = formats[chosen];
        tracing::info!(
            "camera format {}x{} at {} fps (asked for {}x{} at {fps})",
            format.width,
            format.height,
            format.fps,
            want.0,
            want.1
        );
        reader.SetCurrentMediaType(VIDEO, None, &native[chosen]).map_err(fail)?;

        let output: IMFMediaType = MFCreateMediaType().map_err(fail)?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(fail)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(fail)?;
        output.SetUINT64(&MF_MT_FRAME_SIZE, join(format.width, format.height)).map_err(fail)?;
        reader.SetCurrentMediaType(VIDEO, None, &output).map_err(fail)?;
        Ok(reader)
    }
}

/// Formats the reader turns into RGB32 with a colour converter alone are cheapest; compressed
/// ones need a decoder too.
fn cost(subtype: &GUID) -> u8 {
    match *subtype {
        s if s == MFVideoFormat_NV12 || s == MFVideoFormat_YUY2 => 0,
        s if s == MFVideoFormat_I420 || s == MFVideoFormat_IYUV || s == MFVideoFormat_RGB32 => 1,
        s if s == MFVideoFormat_MJPG => 2,
        _ => 5,
    }
}

fn split(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn join(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// The output size and stride (negative for bottom-up rows) the reader settled on.
fn output_layout(reader: &IMFSourceReader) -> windows::core::Result<(u32, u32, i32)> {
    unsafe {
        let current = reader.GetCurrentMediaType(VIDEO)?;
        let (width, height) = split(current.GetUINT64(&MF_MT_FRAME_SIZE)?);
        let stride = current.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(width as i32 * 4, |s| s as i32);
        Ok((width, height, stride))
    }
}

/// Reads frames until told to stop or the camera goes away.
fn run(reader: &IMFSourceReader, stop: &AtomicBool, slot: &FrameSlot) -> windows::core::Result<()> {
    let (mut width, mut height, mut stride) = output_layout(reader)?;
    while !stop.load(Ordering::Relaxed) {
        let mut flags = 0u32;
        let mut sample = None;
        unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))? };
        let flags = flags as i32;
        if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) != 0 {
            break;
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 {
            (width, height, stride) = output_layout(reader)?;
        }
        // No sample: a gap in the stream (a "stream tick").
        let Some(sample) = sample else { continue };
        let row = width as usize * 4;
        let mut bgra = slot.buffer();
        bgra.resize(row * height as usize, 0);
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut scan0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            // A 2D buffer knows its own row order and padding; a plain one uses the media type's.
            let locked_2d = buffer.cast::<IMF2DBuffer>().ok().filter(|b| b.Lock2D(&mut scan0, &mut pitch).is_ok());
            if locked_2d.is_none() {
                let mut len = 0u32;
                buffer.Lock(&mut scan0, None, Some(&mut len))?;
                if (len as usize) < stride.unsigned_abs() as usize * height as usize {
                    let _ = buffer.Unlock();
                    continue;
                }
                pitch = stride;
                if stride < 0 {
                    // Bottom-up: the first row in memory is the last on screen.
                    scan0 = scan0.add(stride.unsigned_abs() as usize * (height as usize - 1));
                }
            }
            for y in 0..height as usize {
                let src = scan0.offset(y as isize * pitch as isize);
                std::ptr::copy_nonoverlapping(src, bgra.as_mut_ptr().add(y * row), row);
            }
            match &locked_2d {
                Some(b) => {
                    let _ = b.Unlock2D();
                }
                None => {
                    let _ = buffer.Unlock();
                }
            }
        }
        slot.put(CapturedFrame { width, height, stride: row, bgra, captured_us: now_us() });
    }
    Ok(())
}
