//! The program whose window and sound are shared: a small window that flashes, and beeps with
//! each flash, once a second on the second. Everything it plays is generated, and very quiet.
//!
//! It takes commands on stdin: `quit`, `device <n>` (play through the n-th output device),
//! `silent` / `loud`, and `start <program>` (which plays a tone of its own).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, GetDC, ReleaseDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, HWND_BOTTOM, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, WNDCLASSW, WS_CAPTION,
    WS_EX_NOACTIVATE,
};
use windows::core::w;

use super::now;

/// Always playing, and the beep, in Hz.
pub const HUM: f32 = 500.0;
pub const BEEP: f32 = 2000.0;
/// What a program started by this one plays.
pub const CHILD: f32 = 900.0;
/// Linear levels: -50 dBFS for the beep, the rest 10 dB below it.
pub const BEEP_LEVEL: f32 = 0.0032;
pub const HUM_LEVEL: f32 = 0.001;
/// How long each flash and beep lasts, from each whole second.
pub const LENGTH_US: i64 = 200_000;

/// Plays `sample(heard, played)`: when each is heard, in microseconds of the wall clock, and the
/// seconds played before it.
pub fn play(device: usize, sample: impl Fn(i64, f64) -> f32 + Send + 'static) -> cpal::Stream {
    let host = cpal::default_host();
    let device = match device {
        0 => host.default_output_device().expect("an output device"),
        n => host.output_devices().unwrap().nth(n - 1).expect("that output device"),
    };
    let config = device.default_output_config().unwrap();
    assert_eq!(config.sample_format(), cpal::SampleFormat::F32);
    let (rate, channels) = (f64::from(config.sample_rate()), config.channels() as usize);
    let mut played = 0u64;
    let stream = device.build_output_stream::<f32, _, _>(
        config.config(),
        move |data, info| {
            let time = info.timestamp();
            let at = now() + time.playback.duration_since(time.callback).as_micros() as i64;
            for (i, frame) in data.chunks_mut(channels).enumerate() {
                let t = played as f64 / rate;
                frame.fill(sample(at + (i as f64 * 1e6 / rate) as i64, t));
                played += 1;
            }
        },
        |e| eprintln!("tone: {e}"),
        None,
    );
    let stream = stream.unwrap();
    stream.play().unwrap();
    stream
}

pub fn sine(freq: f32, t: f64) -> f32 {
    (std::f64::consts::TAU * f64::from(freq) * t).sin() as f32
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the default for everything.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

/// A window behind all others that never takes the focus.
pub fn window() -> HWND {
    // SAFETY: plain window creation; the class name and procedure live for the program.
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let class = w!("fireside-stream-sound-test");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        });
        let title = w!("Stream sound test (made-up picture and sound)");
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE,
            class,
            title,
            WS_CAPTION,
            40,
            40,
            420,
            300,
            None,
            None,
            Some(instance),
            None,
        );
        let hwnd = hwnd.unwrap();
        SetWindowPos(hwnd, Some(HWND_BOTTOM), 40, 40, 420, 300, SWP_NOACTIVATE | SWP_SHOWWINDOW).unwrap();
        hwnd
    }
}

/// Handles waiting messages.
pub fn pump() {
    let mut msg = MSG::default();
    // SAFETY: this thread's own messages.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
        }
    }
}

fn paint(hwnd: HWND, white: bool) {
    // SAFETY: the device context and brush are released again.
    unsafe {
        let mut all = RECT::default();
        let _ = GetClientRect(hwnd, &mut all);
        let dc = GetDC(Some(hwnd));
        let brush = CreateSolidBrush(COLORREF(if white { 0xff_ffff } else { 0x30_2010 }));
        FillRect(dc, &all, brush);
        let _ = DeleteObject(brush.into());
        ReleaseDC(Some(hwnd), dc);
    }
}

fn flashing(at: i64) -> bool {
    at.rem_euclid(1_000_000) < LENGTH_US
}

/// Lines from stdin, ending with `quit` when it closes.
pub fn commands() -> std::sync::mpsc::Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
        let _ = tx.send("quit".into());
    });
    rx
}

pub fn run() {
    let hwnd = window();
    let loud = Arc::new(AtomicBool::new(true));
    let open = |device| {
        let loud = loud.clone();
        play(device, move |at, t| {
            if !loud.load(Ordering::Relaxed) {
                return 0.0;
            }
            HUM_LEVEL * sine(HUM, t) + if flashing(at) { BEEP_LEVEL * sine(BEEP, t) } else { 0.0 }
        })
    };
    let mut stream = Some(open(0));
    println!("window {}", hwnd.0 as usize);
    println!("devices {}", cpal::default_host().output_devices().map_or(0, Iterator::count));
    let commands = commands();
    let mut children = Vec::new();
    let mut white = None;
    'run: loop {
        pump();
        let flash = flashing(now());
        if white != Some(flash) {
            white = Some(flash);
            paint(hwnd, flash);
        }
        while let Ok(command) = commands.try_recv() {
            match command.split_once(' ').unwrap_or((&command, "")) {
                ("quit", _) => break 'run,
                ("silent", _) => loud.store(false, Ordering::Relaxed),
                ("loud", _) => loud.store(true, Ordering::Relaxed),
                ("device", n) => {
                    drop(stream.take());
                    stream = Some(open(n.parse().unwrap()));
                }
                ("start", program) => {
                    let child =
                        std::process::Command::new(program).arg("child").stdin(std::process::Stdio::piped()).spawn();
                    children.push(child.unwrap());
                }
                other => panic!("what's {other:?}?"),
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(stream);
    for mut child in children {
        drop(child.stdin.take());
        let _ = child.wait();
    }
    // SAFETY: our own window, on its thread.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// A program with no window that plays a tone until its input closes.
pub fn child() {
    let _stream = play(0, |_, t| HUM_LEVEL * sine(CHILD, t));
    while commands().recv().is_ok_and(|c| c != "quit") {}
}
