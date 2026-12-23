//! WASAPI process loopback. Windows mixes what one program and the programs it started play into
//! a stream of its own, whichever devices it goes to, before the device's volume. Microsoft
//! documents it from build 20348, but it works from 19041 on, which is what other recorders rely
//! on too.
//!
//! "And the programs it started" is why [`Target::find`] is careful: File Explorer starts most
//! of what runs on a desktop, and a terminal may have started Fireside. On build 26300 only what
//! the program started itself is captured, not what those started in turn. Microsoft promises
//! nothing about that, so all of them count here.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
    IAudioClient, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, OpenProcess, PROCESS_SYNCHRONIZE, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetWindowThreadProcessId};
use windows::core::{BOOL, Interface, Ref, implement};

use super::{Pipe, RECHECK};
use crate::SAMPLE_RATE;

/// Windows 10 version 2004.
const FIRST_BUILD: u32 = 19041;
/// What `mmreg.h` calls 32-bit float samples.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// How much Windows may hold for us, in 100 ns units: 200 ms, so a busy computer loses nothing.
const BUFFER: i64 = 2_000_000;
/// Wake up this often even if nothing plays, to notice being stopped or no longer wanted.
const WAKE_MS: u32 = 40;
/// Wait this long before starting an interrupted capture again.
const RETRY: Duration = Duration::from_millis(500);
/// Give up if it never started after this many tries.
const TRIES: u32 = 4;

/// Without a packet for this long, capture is opened again, and then after twice as long each time.
/// Windows sends none while the program has nothing open to play with, but now and then it never
/// starts sending at all, whatever the program plays.
const STALLED: Duration = Duration::from_secs(1);
const STALLED_MAX: Duration = Duration::from_secs(8);

const TOO_OLD: &str = "sharing an application's sound needs Windows 10 version 2004 or later";

pub fn supported() -> Result<(), &'static str> {
    let mut version = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: a struct of the size it says it is. (GetVersionEx would lie without a manifest.)
    let known = unsafe { RtlGetVersion(&mut version) }.is_ok();
    if known && version.dwBuildNumber >= FIRST_BUILD { Ok(()) } else { Err(TOO_OLD) }
}

pub fn check(window: usize) -> Result<(), String> {
    Target::find(window).map(drop)
}

/// Captures while anyone could hear it, until told to stop. An error is final: the application
/// closed, or its sound can't be had.
pub fn capture(window: usize, stop: &AtomicBool, pipe: &mut Pipe) -> Result<(), String> {
    let _com = Com::init();
    supported()?;
    let target = Target::find(window)?;
    // SAFETY: a pseudo-handle for this thread. A game keeping every core busy mustn't starve it.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    let (mut tries, mut patience) = (0, STALLED);
    while pipe.wait(stop, || target.check())? {
        let (ran, error) = match Session::open(target.program.pid, stop) {
            Ok(session) => {
                pipe.running();
                match session.run(&target, stop, pipe, &mut patience) {
                    Ok(()) => return Ok(()),
                    Err(End::Final(why)) => return Err(why),
                    Err(End::Unwanted) => {
                        (tries, patience) = (0, STALLED);
                        continue;
                    }
                    Err(End::Stalled) => {
                        pipe.end();
                        tries = 0;
                        target.check()?;
                        continue;
                    }
                    Err(End::Interrupted(e)) => (true, e),
                }
            }
            Err(e) => (false, e),
        };
        tracing::debug!("application sound interrupted: {error}");
        tries = if ran { 0 } else { tries + 1 };
        if tries >= TRIES {
            return Err(format!("Windows didn't give the application's sound: {error}"));
        }
        pipe.interrupted();
        let again = Instant::now() + RETRY;
        while Instant::now() < again {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        target.check()?;
    }
    Ok(())
}

struct Com(bool);

impl Com {
    fn init() -> Self {
        // SAFETY: balanced by the drop, on this same thread.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: see `init`.
            unsafe { CoUninitialize() };
        }
    }
}

/// A handle that's closed when dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: only made from handles we own.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// ---------------------------------------------------------------------------------------------
// Which program

#[derive(PartialEq)]
struct Process {
    pid: u32,
    parent: u32,
    exe: String,
}

/// Everything running, or an error if Windows won't say.
fn processes() -> Result<Vec<Process>, String> {
    let mut found = Vec::new();
    // SAFETY: the snapshot is closed when dropped, and the entry says its size.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).map_err(|e| e.to_string())?;
        let snapshot = Owned(snapshot);
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot.0, &mut entry);
        while more.is_ok() {
            let name = &entry.szExeFile;
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let exe = String::from_utf16_lossy(&name[..len]).to_lowercase();
            found.push(Process { pid: entry.th32ProcessID, parent: entry.th32ParentProcessID, exe });
            more = Process32NextW(snapshot.0, &mut entry);
        }
    }
    Ok(found)
}

/// Why `pid`'s sound can't be shared, if it can't: it's Fireside, or Fireside may be among the
/// programs it started, whose sound comes with it. `own` is this process and the name it runs
/// under.
fn refused(processes: &[Process], pid: u32, own: (u32, &str)) -> Option<&'static str> {
    let is_fireside = |p: &Process| p.pid == own.0 || p.exe == own.1 || p.exe == "fireside.exe";
    let target = processes.iter().find(|p| p.pid == pid)?;
    if is_fireside(target) {
        return Some("Fireside's own sound can't be shared: people would hear themselves");
    }
    if target.exe == "explorer.exe" {
        return Some("File Explorer's sound can't be shared: it includes every program opened from the desktop");
    }
    let mut tree = vec![pid];
    let mut at = 0;
    while let Some(&parent) = tree.get(at) {
        at += 1;
        for p in processes.iter().filter(|p| p.parent == parent) {
            if is_fireside(p) {
                return Some(
                    "Fireside was started from that application, so its sound would include Fireside's: people \
                     would hear themselves",
                );
            }
            if !tree.contains(&p.pid) {
                tree.push(p.pid);
            }
        }
    }
    None
}

struct Target {
    program: Process,
    /// Kept open so its id can't come to mean another program. `None` if Windows won't let us
    /// (a program running as administrator may refuse).
    open: Option<Owned>,
}

impl Target {
    fn find(window: usize) -> Result<Self, String> {
        let hwnd = HWND(window as *mut c_void);
        let gone = || "the window has closed".to_owned();
        let owner = window_process(hwnd).ok_or_else(gone)?;
        let hosted = processes()?.iter().any(|p| p.pid == owner && p.exe == "applicationframehost.exe");
        // Store apps' windows belong to a host they share; the app's own window is inside.
        let find = || if hosted { hosted_process(hwnd, owner) } else { window_process(hwnd) };
        let pid = find().ok_or("that application isn't running right now (is it minimised?)")?;
        // SAFETY: plain calls; the handle is closed when dropped.
        let open = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok().map(Owned);
        // It might have closed before it was opened, and its id gone to another program.
        let program = processes()?.into_iter().find(|p| p.pid == pid).filter(|_| find() == Some(pid));
        let target = Self { program: program.ok_or_else(gone)?, open };
        target.check()?;
        Ok(target)
    }

    /// Whether it's still there, and still doesn't include Fireside.
    fn check(&self) -> Result<(), String> {
        if self.exited() {
            return Err("the application closed".into());
        }
        let own = std::env::current_exe().ok();
        let own = own.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_lowercase());
        let own = (std::process::id(), own.as_deref().unwrap_or("fireside.exe"));
        let running = processes()?;
        // For one that isn't open: its id may be another program's by now.
        if !running.contains(&self.program) {
            return Err("the application closed".into());
        }
        refused(&running, self.program.pid, own).map_or(Ok(()), |why| Err(why.into()))
    }

    fn exited(&self) -> bool {
        // SAFETY: our own handle.
        self.open.as_ref().is_some_and(|p| unsafe { WaitForSingleObject(p.0, 0) } == WAIT_OBJECT_0)
    }
}

fn window_process(hwnd: HWND) -> Option<u32> {
    let mut pid = 0;
    // SAFETY: takes any value for a window, and gives 0 for one that's gone.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid != 0).then_some(pid)
}

/// The process of the first window inside `hwnd` that isn't its `host`'s.
fn hosted_process(hwnd: HWND, host: u32) -> Option<u32> {
    unsafe extern "system" fn look(child: HWND, found: LPARAM) -> BOOL {
        // SAFETY: the pair below, which outlives the enumeration.
        let found = unsafe { &mut *(found.0 as *mut (u32, Option<u32>)) };
        found.1 = window_process(child).filter(|&pid| pid != found.0);
        found.1.is_none().into()
    }
    let mut found = (host, None);
    // SAFETY: `look` is only called during this call.
    let _ = unsafe { EnumChildWindows(Some(hwnd), Some(look), LPARAM(&raw mut found as isize)) };
    found.1
}

// ---------------------------------------------------------------------------------------------
// Capture

enum End {
    /// The stream broke, as when the audio service restarts. It can be opened again.
    Interrupted(String),
    /// Nobody could hear it any more.
    Unwanted,
    /// Nothing came for a while (see [`STALLED`]).
    Stalled,
    Final(String),
}

/// Tells the thread that asked that activation has finished.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

struct Session {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Set when there's something to read. Last, so it's closed after the client.
    ready: Owned,
}

impl Session {
    fn open(pid: u32, stop: &AtomicBool) -> Result<Self, String> {
        // Made first, so it's closed last, whatever fails: Windows uses it for as long as there's a client.
        // SAFETY: a plain call; the handle is closed when dropped.
        let ready = Owned(unsafe { CreateEventW(None, false, false, None) }.map_err(|e| e.to_string())?);
        let client = activate(pid, stop)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: 2,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags =
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        // SAFETY: COM calls on interfaces we hold, with a format and an event that outlive them.
        let opened = unsafe {
            (|| {
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER, 0, &format, None)?;
                client.SetEventHandle(ready.0)?;
                let capture = client.GetService::<IAudioCaptureClient>()?;
                client.Start()?;
                windows::core::Result::Ok(capture)
            })()
        };
        let capture = opened.map_err(|e| e.to_string())?;
        Ok(Self { client, capture, ready })
    }

    fn run(&self, target: &Target, stop: &AtomicBool, pipe: &mut Pipe, patience: &mut Duration) -> Result<(), End> {
        let (mut checked, mut heard) = (Instant::now(), Instant::now());
        while !stop.load(Ordering::Relaxed) {
            // SAFETY: our own event.
            unsafe { WaitForSingleObject(self.ready.0, WAKE_MS) };
            if !pipe.wanted() {
                return Err(End::Unwanted);
            }
            // What it played before it closed still counts.
            if self.read(pipe).map_err(|e| End::Interrupted(e.to_string()))? {
                heard = Instant::now();
                *patience = STALLED;
            }
            if target.exited() || checked.elapsed() >= RECHECK {
                checked = Instant::now();
                target.check().map_err(End::Final)?;
            }
            if heard.elapsed() >= *patience {
                *patience = (*patience * 2).min(STALLED_MAX);
                return Err(End::Stalled);
            }
        }
        Ok(())
    }

    /// Passes on what there is. Returns whether there was anything.
    fn read(&self, pipe: &mut Pipe) -> windows::core::Result<bool> {
        let mut any = false;
        loop {
            let (mut data, mut frames, mut flags, mut at) = (std::ptr::null_mut(), 0, 0, 0);
            // SAFETY: between GetBuffer and ReleaseBuffer the data is ours to read: `frames`
            // frames in the format we asked for.
            unsafe {
                if self.capture.GetNextPacketSize()? == 0 {
                    return Ok(any);
                }
                any = true;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut at))?;
                if frames > 0 {
                    let timed = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0;
                    let captured = wall_clock(timed.then_some(at), frames);
                    let samples = frames as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        pipe.push(&vec![0.0; samples], captured);
                    } else {
                        pipe.push(std::slice::from_raw_parts(data.cast::<f32>(), samples), captured);
                    }
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: a COM call on an interface we hold.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Gets the audio client that captures `pid` and what it started. Gives up on `stop`: whoever is
/// ending the share waits for this thread.
fn activate(pid: u32, stop: &AtomicBool) -> Result<IAudioClient, String> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let blob = BLOB { cbSize: size_of_val(&params) as u32, pBlobData: (&raw mut params).cast() };
    // Never dropped: that would free the blob, which is on our stack.
    let variant = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 { blob },
                ..Default::default()
            }),
        },
    });
    let (done, wait) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
    // SAFETY: the parameters stay where they are until activation has finished or been given up
    // on, and Windows copies them before this returns.
    unsafe {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant as *const PROPVARIANT),
            &handler,
        )
        .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while wait.recv_timeout(Duration::from_millis(20)).is_err() {
            if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Err("Windows didn't answer".into());
            }
        }
        let (mut result, mut client) = (Default::default(), None);
        operation.GetActivateResult(&mut result, &mut client).map_err(|e| e.to_string())?;
        result.ok().map_err(|e| e.to_string())?;
        client.ok_or("Windows gave no audio client")?.cast().map_err(|e| e.to_string())
    }
}

/// When a packet's first frame was captured, in microseconds since the Unix epoch: from its
/// performance counter time in 100 ns units if that makes sense, else from its length.
fn wall_clock(at: Option<u64>, frames: u32) -> i64 {
    let now = crate::stream_sound::now_us();
    let (mut count, mut frequency) = (0, 1);
    // SAFETY: plain calls that fill in a number each.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    let counter_us = (i128::from(count) * 1_000_000 / i128::from(frequency.max(1))) as i64;
    let length = i64::from(frames) * 1_000_000 / i64::from(SAMPLE_RATE);
    let age = at.map(|at| counter_us - (at / 10) as i64).filter(|age| (0..1_000_000).contains(age));
    now - age.unwrap_or(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: u32, exe: &str) -> Process {
        Process { pid, parent, exe: exe.into() }
    }

    #[test]
    fn an_application_that_started_fireside_is_refused() {
        let mut running = vec![
            process(4, 0, "system"),
            process(10, 4, "explorer.exe"),
            process(20, 10, "game.exe"),
            process(21, 20, "helper.exe"),
            process(30, 10, "terminal.exe"),
            process(31, 30, "shell.exe"),
            process(32, 31, "client-under-test.exe"),
            process(40, 10, "fireside.exe"),
            // Started by a program whose id was used again since: a loop.
            process(50, 51, "a.exe"),
            process(51, 50, "b.exe"),
        ];
        let own = (32, "client-under-test.exe");
        let refused = |running: &[Process], pid| refused(running, pid, own);
        assert_eq!(refused(&running, 20), None);
        assert_eq!(refused(&running, 50), None);
        for (pid, why) in
            [(32, "own sound"), (40, "own sound"), (10, "File Explorer"), (30, "started from"), (31, "started from")]
        {
            assert!(refused(&running, pid).unwrap().contains(why), "{pid}: {:?}", refused(&running, pid));
        }
        // Another client, started from the game later on.
        running.push(process(60, 21, "client-under-test.exe"));
        assert!(refused(&running, 20).unwrap().contains("started from"));
    }

    #[test]
    fn a_window_that_isnt_there_is_refused() {
        assert!(check(0xdead_beef_usize).unwrap_err().contains("closed"));
    }
}
