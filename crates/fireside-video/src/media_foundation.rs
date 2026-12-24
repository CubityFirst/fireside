//! Media Foundation, which cameras and hardware encoders go through on Windows.

use windows::Win32::Media::MediaFoundation::{IMFAttributes, MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::core::{GUID, PWSTR};

/// COM and Media Foundation for the current thread, for as long as this lives.
pub(crate) struct Mf {
    uninit_com: bool,
}

impl Mf {
    pub(crate) fn start() -> Result<Self, String> {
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

/// A text attribute.
pub(crate) fn string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut len = 0u32;
    unsafe {
        attrs.GetAllocatedString(key, &mut value, &mut len).ok()?;
        let s = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as *const _));
        s
    }
}
