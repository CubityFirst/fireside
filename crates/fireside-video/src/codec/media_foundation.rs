//! One hardware encoder, through Media Foundation.
//!
//! Graphics drivers come with an encoder "transform" for each codec. They all work the same way:
//! set the output and input formats, then answer events, giving it a picture when it asks for one
//! and taking the encoded frame when it says there is one. How well they follow the settings
//! differs, so what's here sticks to what Chromium relies on for video calls
//! (`media_foundation_video_encode_accelerator_win.cc`).

use std::mem::ManuallyDrop;

use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoMinQP, CODECAPI_AVEncVideoTemporalLayerCount, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MF_EVENT_FLAG_NONE, MF_EVENT_TYPE, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_16_235, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoTransferMatrix_BT601,
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Error, GUID, Interface};

use super::{CAMERA_MIN_QP, Content, Format};
use crate::media_foundation::{self, Mf};

/// Media Foundation counts time in 100 ns steps.
const TICKS_PER_MS: i64 = 10_000;
const TICKS_PER_SECOND: i64 = 1000 * TICKS_PER_MS;

pub struct Transform {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    settings: ICodecAPI,
    pub name: String,
    format: Format,
    bitrate: u32,
    /// Set if it wants to be given the memory to write frames to: how much.
    output_size: Option<u32>,
    /// Pictures it has asked for, and frames it has ready.
    wants: u32,
    has: u32,
    last_time: i64,
}

impl Transform {
    /// The first hardware encoder on this computer that takes `format`, in Windows' order of
    /// preference. Media Foundation has to stay started for as long as it lives.
    pub fn open(_: &Mf, format: Format, bitrate: u32) -> Result<Self, String> {
        let mut why = "this computer has no H.264 encoder in hardware".to_owned();
        for activate in encoders().map_err(|e| format!("couldn't list hardware encoders: {e}"))? {
            let name = media_foundation::string(&activate, &MFT_FRIENDLY_NAME_Attribute)
                .unwrap_or_else(|| "hardware encoder".into());
            // Being listed doesn't mean it works: its graphics card may be turned off.
            match Self::activate(&activate, name.clone(), format, bitrate) {
                Ok(transform) => return Ok(transform),
                Err(e) => {
                    let _ = unsafe { activate.ShutdownObject() };
                    why = format!("{name} didn't start: {e}");
                    tracing::debug!("{why}");
                }
            }
        }
        Err(why)
    }

    fn activate(activate: &IMFActivate, name: String, format: Format, bitrate: u32) -> windows::core::Result<Self> {
        let vendor = media_foundation::string(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).unwrap_or_default();
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            transform.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let settings: ICodecAPI = transform.cast()?;
            let set = |key: &GUID, value: VARIANT| settings.SetValue(key, &value);
            // The only mode in which NVIDIA's follows a change of bitrate while running.
            set(&CODECAPI_AVEncCommonRateControlMode, (eAVEncCommonRateControlMode_CBR.0 as u32).into())?;
            set(&CODECAPI_AVEncCommonMeanBitRate, bitrate.into())?;
            // The rest is optional for drivers. A safety-net keyframe every 10 seconds, like
            // OpenH264's, and nothing that holds frames back.
            let _ = set(&CODECAPI_AVEncCommonMaxBitRate, bitrate.into());
            let _ = set(&CODECAPI_AVEncMPVGOPSize, (format.fps.max(1) * 10).into());
            let _ = set(&CODECAPI_AVLowLatencyMode, true.into());
            let _ = set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            if vendor.eq_ignore_ascii_case("VEN_8086") {
                // Intel's want to be told even that there's just one.
                let _ = set(&CODECAPI_AVEncVideoTemporalLayerCount, 1u32.into());
            }
            if format.content == Content::Camera {
                let _ = set(&CODECAPI_AVEncVideoMinQP, CAMERA_MIN_QP.into());
            }

            let output = video_type(&MFVideoFormat_H264, format)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            // A little more work to decode than OpenH264's Baseline, and clearly better looking.
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(0, &output, 0)?;
            let input = video_type(&MFVideoFormat_NV12, format)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, format.width)?;
            transform.SetInputType(0, &input, 0)?;

            let info = transform.GetOutputStreamInfo(0)?;
            let own_memory = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            let output_size = (info.dwFlags & own_memory as u32 == 0).then_some(info.cbSize);
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                events: transform.cast()?,
                transform,
                settings,
                name,
                format,
                bitrate,
                output_size,
                wants: 0,
                has: 0,
                last_time: -1,
            })
        }
    }

    /// Encodes one NV12 picture and waits for its frame. That can take forever if the driver
    /// hangs, so nothing else should depend on this thread.
    pub fn encode(&mut self, nv12: &[u8], keyframe: bool, at_ms: u64, bitrate: u32) -> windows::core::Result<Vec<u8>> {
        while self.wants == 0 {
            self.next_event()?;
        }
        unsafe {
            if bitrate != self.bitrate {
                let _ = self.settings.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &bitrate.into());
                self.settings.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate.into())?;
                self.bitrate = bitrate;
            }
            if keyframe {
                self.settings.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into())?;
            }
            let buffer = MFCreateMemoryBuffer(nv12.len() as u32)?;
            let mut memory = std::ptr::null_mut();
            buffer.Lock(&mut memory, None, None)?;
            // SAFETY: the buffer was made this long, and is ours while it's locked.
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), memory, nv12.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(nv12.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            // Times have to go up.
            self.last_time = (at_ms as i64 * TICKS_PER_MS).max(self.last_time + 1);
            sample.SetSampleTime(self.last_time)?;
            sample.SetSampleDuration(TICKS_PER_SECOND / i64::from(self.format.fps.max(1)))?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        self.wants -= 1;
        while self.has == 0 {
            self.next_event()?;
        }
        self.has -= 1;
        self.take_output()
    }

    fn next_event(&mut self) -> windows::core::Result<()> {
        const WANTS_INPUT: i32 = METransformNeedInput.0;
        const HAS_OUTPUT: i32 = METransformHaveOutput.0;
        unsafe {
            let event = self.events.GetEvent(MF_EVENT_FLAG_NONE)?;
            event.GetStatus()?.ok()?;
            match MF_EVENT_TYPE(event.GetType()? as i32).0 {
                WANTS_INPUT => self.wants += 1,
                HAS_OUTPUT => self.has += 1,
                _ => {}
            }
        }
        Ok(())
    }

    fn take_output(&mut self) -> windows::core::Result<Vec<u8>> {
        unsafe {
            let ours = match self.output_size {
                Some(size) => {
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
                    Some(sample)
                }
                None => None,
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(ours), ..Default::default() }];
            let result = self.transform.ProcessOutput(0, &mut output, &mut 0);
            let [output] = output;
            // Both are ours to release, also after an error.
            let sample: Option<IMFSample> = ManuallyDrop::into_inner(output.pSample);
            drop(ManuallyDrop::into_inner(output.pEvents));
            result?;
            let buffer = sample.ok_or_else(Error::empty)?.ConvertToContiguousBuffer()?;
            let (mut memory, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut memory, None, Some(&mut len))?;
            // SAFETY: that many bytes are readable until it's unlocked.
            let data = std::slice::from_raw_parts(memory, len as usize).to_vec();
            buffer.Unlock()?;
            Ok(data)
        }
    }
}

impl Drop for Transform {
    fn drop(&mut self) {
        if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
            let _ = unsafe { shutdown.Shutdown() };
        }
    }
}

fn encoders() -> windows::core::Result<Vec<IMFActivate>> {
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&output), &mut list, &mut count)?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        // Taken, so each is released once it isn't needed.
        let found = std::slice::from_raw_parts_mut(list, count as usize).iter_mut().filter_map(Option::take).collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}

/// What the encoder's input and output have in common.
fn video_type(subtype: &GUID, format: Format) -> windows::core::Result<IMFMediaType> {
    let pair = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT64(&MF_MT_FRAME_SIZE, pair(format.width, format.height))?;
        media.SetUINT64(&MF_MT_FRAME_RATE, pair(format.fps.max(1), 1))?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // As `convert::bgra_to_i420` makes them.
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(media)
    }
}
