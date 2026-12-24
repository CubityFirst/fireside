//! Media Foundation, which cameras and hardware video go through on Windows.

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup, MFT_ENUM_FLAG,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};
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

/// The transforms (encoders, decoders) that take `input` and make `output`.
pub(crate) fn transforms(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: Option<&MFT_REGISTER_TYPE_INFO>,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
) -> windows::core::Result<Vec<IMFActivate>> {
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    let pointer = |kind: Option<&MFT_REGISTER_TYPE_INFO>| kind.map(std::ptr::from_ref);
    unsafe {
        MFTEnumEx(category, flags, pointer(input), pointer(output), &mut list, &mut count)?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        // Taken, so each is released once it isn't needed.
        let found = std::slice::from_raw_parts_mut(list, count as usize).iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}
