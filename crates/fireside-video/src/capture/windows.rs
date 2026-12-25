//! Windows.Graphics.Capture for frames, GDI for picker thumbnails.

use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{GraphicsCaptureAccess, GraphicsCaptureAccessKind};
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::System::{DispatcherQueue, DispatcherQueueTimer};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GetDC, GetMonitorInfoW, HALFTONE, HBITMAP, HDC, HMONITOR, MONITORINFO, ReleaseDC, SRCCOPY, SelectObject,
    SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, GetWindowThreadProcessId, IsIconic};
use windows::core::IInspectable;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::d3d11::StagingTexture;
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use super::{CaptureSource, CapturedFrame, FrameSlot, SourceId, Thumbnail, now_us};
use crate::convert;

/// `PW_RENDERFULLCONTENT`: lets PrintWindow see DirectComposition and GPU-rendered content.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
/// Windows bigger than this aren't thumbnailed (the full-size bitmap would be huge).
const MAX_THUMBNAIL_SOURCE: i32 = 8192;

fn supported() -> bool {
    GraphicsCaptureApi::is_supported().unwrap_or(false)
}

pub fn list_sources() -> Result<Vec<CaptureSource>, String> {
    if !supported() {
        return Err("this version of Windows can't capture the screen (needs Windows 10 1903 or later)".into());
    }
    let mut sources = Vec::new();
    let monitors = Monitor::enumerate().map_err(|e| format!("couldn't list monitors: {e}"))?;
    for (i, monitor) in monitors.iter().enumerate() {
        let (Ok(width), Ok(height)) = (monitor.width(), monitor.height()) else { continue };
        let name = monitor.name().ok().filter(|n| !n.trim().is_empty());
        sources.push(CaptureSource {
            id: SourceId::Monitor(monitor.as_raw_hmonitor() as usize),
            name: format!("Screen {}", i + 1),
            detail: name.unwrap_or_default(),
            width,
            height,
        });
    }
    let own_pid = unsafe { GetCurrentProcessId() };
    for window in Window::enumerate().map_err(|e| format!("couldn't list windows: {e}"))? {
        let hwnd = HWND(window.as_raw_hwnd());
        let Ok(title) = window.title() else { continue };
        if title.trim().is_empty() || cloaked(hwnd) || process_id(hwnd) == own_pid {
            continue;
        }
        let (Ok(width), Ok(height)) = (window.width(), window.height()) else { continue };
        if width <= 0 || height <= 0 {
            continue;
        }
        sources.push(CaptureSource {
            id: SourceId::Window(window.as_raw_hwnd() as usize),
            name: title,
            detail: window.process_name().unwrap_or_default(),
            width: width as u32,
            height: height as u32,
        });
    }
    Ok(sources)
}

/// Hidden UWP and virtual-desktop windows are "cloaked": visible to EnumWindows, but not on
/// screen.
fn cloaked(hwnd: HWND) -> bool {
    let mut value = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut value).cast(), std::mem::size_of::<u32>() as u32)
    };
    ok.is_ok() && value != 0
}

fn process_id(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    pid
}

pub fn thumbnail(source: &CaptureSource, max_w: u32, max_h: u32) -> Option<Thumbnail> {
    match source.id {
        SourceId::Monitor(handle) => {
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !unsafe { GetMonitorInfoW(HMONITOR(handle as *mut c_void), &raw mut info) }.as_bool() {
                return None;
            }
            let r = info.rcMonitor;
            let screen = unsafe { GetDC(None) };
            let thumb = grab(screen, r, max_w, max_h);
            unsafe { ReleaseDC(None, screen) };
            thumb
        }
        SourceId::Window(handle) => {
            let hwnd = HWND(handle as *mut c_void);
            if unsafe { IsIconic(hwnd) }.as_bool() {
                return None;
            }
            let mut r = RECT::default();
            unsafe { GetWindowRect(hwnd, &raw mut r) }.ok()?;
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            if w <= 0 || h <= 0 || w > MAX_THUMBNAIL_SOURCE || h > MAX_THUMBNAIL_SOURCE {
                return None;
            }
            // Render the whole window at full size, then scale it down ourselves.
            let dib = Dib::new(w, h)?;
            let printed = unsafe { PrintWindow(hwnd, dib.dc, PW_RENDERFULLCONTENT) }.as_bool();
            if !printed {
                return None;
            }
            let (tw, th) = fireside_proto::video::fit_within(w as u32, h as u32, max_w, max_h);
            let mut rgba = Vec::new();
            convert::scale(dib.pixels(), w as u32, h as u32, tw, th, &mut rgba);
            convert::bgra_to_rgba(&mut rgba);
            Some(Thumbnail { width: tw, height: th, rgba })
        }
    }
}

/// Copies `rect` of `src` into a `max_w` x `max_h` box with GDI's halftone scaling.
fn grab(src: HDC, rect: RECT, max_w: u32, max_h: u32) -> Option<Thumbnail> {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if w <= 0 || h <= 0 {
        return None;
    }
    let (tw, th) = fireside_proto::video::fit_within(w as u32, h as u32, max_w, max_h);
    let dib = Dib::new(tw as i32, th as i32)?;
    let copied = unsafe {
        SetStretchBltMode(dib.dc, HALFTONE);
        StretchBlt(dib.dc, 0, 0, tw as i32, th as i32, Some(src), rect.left, rect.top, w, h, SRCCOPY)
    };
    if !copied.as_bool() {
        return None;
    }
    let mut rgba = dib.pixels().to_vec();
    convert::bgra_to_rgba(&mut rgba);
    Some(Thumbnail { width: tw, height: th, rgba })
}

/// A top-down 32-bit DIB selected into its own memory DC.
struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut c_void,
    len: usize,
}

impl Dib {
    fn new(w: i32, h: i32) -> Option<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // Negative height: rows top first.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &raw const info, DIB_RGB_COLORS, &raw mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(dc);
                return None;
            }
            SelectObject(dc, bitmap.into());
            Some(Self { dc, bitmap, bits, len: w as usize * h as usize * 4 })
        }
    }

    fn pixels(&self) -> &[u8] {
        // SAFETY: the DIB section owns `len` bytes at `bits` until `drop`, and GDI has finished
        // drawing (every GDI call above is synchronous).
        unsafe { std::slice::from_raw_parts(self.bits as *const u8, self.len) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Capture

struct Handler {
    slot: Arc<FrameSlot>,
    output: Arc<Mutex<Output>>,
    interval: Duration,
    /// Goes off a frame interval after an early frame, on the thread that frames arrive on.
    timer: DispatcherQueueTimer,
}

/// Reads frames back from the graphics card into the slot.
struct Output {
    slot: Arc<FrameSlot>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// What frames are read back through.
    staging: Option<StagingTexture>,
    /// The last early frame and its size. It stays on the graphics card, as most are never read
    /// back, and the screen may change far more often than frames are wanted.
    kept: Option<(ID3D11Texture2D, (u32, u32))>,
    /// When a frame last went to the slot.
    last: Option<Instant>,
    /// The newest frame came too soon after that one and hasn't gone yet. This is when it was
    /// captured.
    early: Option<u64>,
}

impl Output {
    /// Keeps a copy of an early `frame`.
    fn keep(&mut self, frame: &Frame, captured_us: u64) -> windows::core::Result<()> {
        let size = (frame.width(), frame.height());
        if self.kept.as_ref().is_none_or(|(_, kept)| *kept != size) {
            let desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                ..*frame.desc()
            };
            let mut texture = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            self.kept = Some((texture.ok_or_else(windows::core::Error::empty)?, size));
        }
        let (texture, _) = self.kept.as_ref().expect("made above");
        unsafe { self.context.CopyResource(texture, frame.as_raw_texture()) };
        self.early = Some(captured_us);
        Ok(())
    }

    /// Reads `texture` back and puts it in the slot.
    fn hand_over(&mut self, texture: &ID3D11Texture2D, captured_us: u64) -> Result<(), String> {
        (self.last, self.early) = (Some(Instant::now()), None);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let fits = |s: &StagingTexture| (s.desc().Width, s.desc().Height) == (desc.Width, desc.Height);
        if !self.staging.as_ref().is_some_and(fits) {
            let made = StagingTexture::new(&self.device, desc.Width, desc.Height, desc.Format);
            self.staging = Some(made.map_err(|e| format!("couldn't copy a captured frame: {e}"))?);
        }
        let staging = self.staging.as_ref().expect("made above");
        unsafe { self.context.CopyResource(staging.texture(), texture) };
        let (w, h) = (desc.Width as usize, desc.Height as usize);
        let mut bgra = self.slot.buffer();
        bgra.resize(w * h * 4, 0);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(staging.texture(), 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .map_err(|e| format!("couldn't read a captured frame: {e}"))?;
        let pitch = mapped.RowPitch as usize;
        // SAFETY: the texture is mapped as `h` rows, `pitch` bytes apart, until it's unmapped below.
        let raw = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * h) };
        for (y, row) in bgra.chunks_exact_mut(w * 4).enumerate() {
            row.copy_from_slice(&raw[y * pitch..y * pitch + w * 4]);
        }
        unsafe { self.context.Unmap(staging.texture(), 0) };
        self.slot.put(CapturedFrame { width: w as u32, height: h as u32, stride: w * 4, bgra, captured_us });
        Ok(())
    }
}

/// A timer that hands over the early frame, if there still is one, `interval` after it's started.
fn early_frame_timer(interval: Duration, output: Arc<Mutex<Output>>) -> windows::core::Result<DispatcherQueueTimer> {
    let timer = DispatcherQueue::GetForCurrentThread()?.CreateTimer()?;
    timer.SetInterval(interval.into())?;
    timer.SetIsRepeating(false)?;
    timer.Tick(&TypedEventHandler::<DispatcherQueueTimer, IInspectable>::new(move |_, _| {
        let mut output = output.lock().unwrap();
        if let (Some(captured_us), Some((texture, _))) = (output.early, output.kept.clone())
            && output.hand_over(&texture, captured_us).is_err()
        {
            output.slot.close();
        }
        Ok(())
    }))?;
    Ok(timer)
}

impl Handler {
    fn take(&self, frame: &Frame) -> Result<(), String> {
        let captured_us = now_us();
        let mut output = self.output.lock().unwrap();
        // A little under the frame interval, so jitter doesn't make us skip every other frame.
        if output.last.is_some_and(|t| t.elapsed() < self.interval.mul_f64(0.85)) {
            // If the screen now stays still, no other frame comes, and this is its final picture.
            // While it keeps changing, the next frame that isn't early always beats the timer.
            let kept = output.keep(frame, captured_us);
            let restarted = kept.and_then(|()| self.timer.Stop()).and_then(|()| self.timer.Start());
            return restarted.map_err(|e| format!("couldn't keep a captured frame: {e}"));
        }
        output.hand_over(frame.as_raw_texture(), captured_us)
    }
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = (Arc<FrameSlot>, u32);
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let (slot, fps) = ctx.flags;
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        let output = Output {
            slot: slot.clone(),
            device: ctx.device,
            context: ctx.device_context,
            staging: None,
            kept: None,
            last: None,
            early: None,
        };
        let output = Arc::new(Mutex::new(output));
        let timer = early_frame_timer(interval, output.clone()).map_err(|e| format!("couldn't create a timer: {e}"))?;
        Ok(Self { slot, output, interval, timer })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _: InternalCaptureControl) -> Result<(), Self::Error> {
        self.take(frame).inspect_err(|_| self.slot.close())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.slot.close();
        Ok(())
    }
}

pub fn start(source: SourceId, max_fps: u32, slot: Arc<FrameSlot>) -> Result<Box<dyn FnOnce() + Send>, String> {
    let interval = if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(0.9 / max_fps.max(1) as f64))
    } else {
        MinimumUpdateIntervalSettings::Default
    };
    // Fireside says it's sharing in its own window. Should Windows refuse, a border beats no share.
    let borderless = may_leave_out_border();
    let control = match start_with(source, max_fps, &slot, interval, borderless) {
        Err(e) if borderless => {
            tracing::warn!("couldn't capture without a border: {e}");
            start_with(source, max_fps, &slot, interval, false)
        }
        started => started,
    }?;
    Ok(Box::new(move || {
        let _ = control.stop();
        slot.close();
    }))
}

/// Asks Windows whether we may capture without the border it draws around what's captured, which
/// Windows 11 allows unless its privacy settings say otherwise. Refused, it would still take
/// `WithoutBorder` and then draw the border anyway, so its answer is the only way to tell.
fn may_leave_out_border() -> bool {
    if !GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
        return false;
    }
    // On a thread of its own, since the wait mustn't block one that has windows. If the answer takes
    // too long, the share starts with a border.
    let (tx, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let asked = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless);
        let _ = tx.send(asked.and_then(|answer| answer.join()));
    });
    let answer = answer.recv_timeout(Duration::from_secs(2));
    let allowed = matches!(answer, Ok(Ok(AppCapabilityAccessStatus::Allowed)));
    if !allowed {
        tracing::info!("Windows keeps the border around what's shared: {answer:?}");
    }
    allowed
}

fn start_with(
    source: SourceId,
    max_fps: u32,
    slot: &Arc<FrameSlot>,
    interval: MinimumUpdateIntervalSettings,
    borderless: bool,
) -> Result<CaptureControl<Handler, String>, String> {
    let border = if borderless { DrawBorderSettings::WithoutBorder } else { DrawBorderSettings::Default };
    let flags = (slot.clone(), max_fps);
    macro_rules! settings {
        ($item:expr) => {
            Settings::new(
                $item,
                CursorCaptureSettings::WithCursor,
                border,
                SecondaryWindowSettings::Default,
                interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                flags,
            )
        };
    }
    match source {
        SourceId::Monitor(handle) => {
            Handler::start_free_threaded(settings!(Monitor::from_raw_hmonitor(handle as *mut c_void)))
        }
        SourceId::Window(handle) => {
            let window = Window::from_raw_hwnd(handle as *mut c_void);
            if !window.is_valid() {
                return Err("that window has closed".into());
            }
            Handler::start_free_threaded(settings!(window))
        }
    }
    .map_err(|e| format!("couldn't start capturing: {e}"))
}
