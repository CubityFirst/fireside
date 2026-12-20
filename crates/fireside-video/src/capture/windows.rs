//! Windows.Graphics.Capture for frames, GDI for picker thumbnails.

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GetDC, GetMonitorInfoW, HALFTONE, HBITMAP, HDC, HMONITOR, MONITORINFO, ReleaseDC, SRCCOPY, SelectObject,
    SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, GetWindowThreadProcessId, IsIconic};
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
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

pub fn supported() -> bool {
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
    min_interval: Duration,
    last: Option<Instant>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = (Arc<FrameSlot>, u32);
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let (slot, fps) = ctx.flags;
        // A little under the frame interval, so jitter doesn't make us skip every other frame.
        let min_interval = Duration::from_secs_f64(0.85 / fps.max(1) as f64);
        Ok(Self { slot, min_interval, last: None })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _: InternalCaptureControl) -> Result<(), Self::Error> {
        let now = Instant::now();
        if self.last.is_some_and(|t| now.duration_since(t) < self.min_interval) {
            return Ok(());
        }
        self.last = Some(now);
        let captured_us = now_us();
        let mut buffer = match frame.buffer() {
            Ok(buffer) => buffer,
            Err(e) => {
                self.slot.close();
                return Err(format!("couldn't read a captured frame: {e}"));
            }
        };
        let (w, h) = (buffer.width() as usize, buffer.height() as usize);
        let pitch = buffer.row_pitch() as usize;
        let raw = buffer.as_raw_buffer();
        let mut bgra = self.slot.buffer();
        bgra.resize(w * h * 4, 0);
        for (y, row) in bgra.chunks_exact_mut(w * 4).enumerate() {
            row.copy_from_slice(&raw[y * pitch..y * pitch + w * 4]);
        }
        self.slot.put(CapturedFrame { width: w as u32, height: h as u32, stride: w * 4, bgra, captured_us });
        Ok(())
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
    let flags = (slot.clone(), max_fps);
    macro_rules! settings {
        ($item:expr) => {
            Settings::new(
                $item,
                CursorCaptureSettings::WithCursor,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                flags,
            )
        };
    }
    let control = match source {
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
    .map_err(|e| format!("couldn't start capturing: {e}"))?;
    Ok(Box::new(move || {
        let _ = control.stop();
        slot.close();
    }))
}
