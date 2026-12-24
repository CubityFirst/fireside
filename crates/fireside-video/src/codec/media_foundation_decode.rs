//! One hardware decoder, through Media Foundation.
//!
//! Unlike encoders, these don't come with the graphics driver. Windows has decoders of its own (the
//! one for AV1 is an extension from the Store that most computers come with) that, given a Direct3D
//! device, leave the work to the graphics card behind it. The picture ends up in the card's memory
//! and is copied back from there.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSample, IMFTransform,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoArea,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::core::Interface;

use fireside_proto::video::Codec;

use super::media_foundation::{name, subtype};
use crate::media_foundation::{self, Mf};

/// What the decoder is told to expect. Streams of other sizes only make it adjust once more.
const USUAL_SIZE: u64 = (1920 << 32) | 1080;

pub struct Transform {
    transform: IMFTransform,
    device: Device,
    pub name: String,
    /// The part of each picture that's meant to be seen. The rest pads it to whole blocks.
    size: (u32, u32),
    /// Where pictures are copied for reading, and its size.
    copy: Option<(ID3D11Texture2D, (u32, u32))>,
    /// Frames so far, which serve as their times.
    count: i64,
}

struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
}

impl Transform {
    /// A decoder on the graphics card. Media Foundation has to stay started for as long as it
    /// lives.
    pub fn open(_: &Mf, codec: Codec) -> Result<Self, String> {
        let device = Device::open().map_err(|e| format!("this computer's graphics can't decode video: {e}"))?;
        let mut why = format!("Windows has no {} decoder", name(codec));
        for activate in decoders(codec).map_err(|e| format!("couldn't list decoders: {e}"))? {
            let name =
                media_foundation::string(&activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "decoder".into());
            match Self::activate(&activate, codec, &device) {
                Ok(transform) => return Ok(Self { transform, device, name, size: (0, 0), copy: None, count: 0 }),
                Err(e) => {
                    let _ = unsafe { activate.ShutdownObject() };
                    why = format!("{name} didn't start: {e}");
                    tracing::debug!("{why}");
                }
            }
        }
        Err(why)
    }

    fn activate(activate: &IMFActivate, codec: Codec, device: &Device) -> windows::core::Result<IMFTransform> {
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let attributes = transform.GetAttributes()?;
            // Without this one decodes on the processor, and OpenH264 can do that.
            attributes.GetUINT32(&MF_SA_D3D11_AWARE)?;
            // Gives each picture right after its frame.
            attributes.SetUINT32(&CODECAPI_AVLowLatencyMode, 1)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, device.manager.as_raw() as usize)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, USUAL_SIZE)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0)?;
            choose_output(&transform)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(transform)
        }
    }

    /// Decodes one frame and returns its picture's size, or `None` if it didn't give one. With
    /// `nv12`, also copies the picture there: brightness, then the two colours interleaved, without
    /// gaps. That can take forever if the driver hangs, so nothing else should depend on this
    /// thread.
    pub fn decode(&mut self, data: &[u8], mut nv12: Option<&mut Vec<u8>>) -> Result<Option<(u32, u32)>, String> {
        let time = self.count;
        self.count += 1;
        self.give(data, time).map_err(|e| e.to_string())?;
        let (mut seen, mut drained) = (None, false);
        loop {
            let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut 0) };
            let [output] = output;
            // Both are ours to release, also after an error.
            let sample: Option<IMFSample> = ManuallyDrop::into_inner(output.pSample);
            drop(ManuallyDrop::into_inner(output.pEvents));
            match (result, sample) {
                (Ok(()), Some(sample)) => {
                    // An older frame's picture is no use: this is live.
                    if unsafe { sample.GetSampleTime() }.is_ok_and(|t| t == time) {
                        if let Some(nv12) = nv12.as_deref_mut() {
                            self.read(&sample, nv12)?;
                        }
                        seen = Some(self.size);
                    }
                }
                (Ok(()), None) => return Err("no picture came with the answer".into()),
                (Err(e), _) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    if seen.is_some() || drained {
                        return Ok(seen);
                    }
                    // After a second or more without frames, the one for AV1 keeps the next picture
                    // until the frame after it, unless it's asked for what it has. On a still screen
                    // that could be a long time.
                    drained = true;
                    unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
                        .map_err(|e| e.to_string())?;
                }
                // Its first frame, or the stream changed size.
                (Err(e), _) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.size = choose_output(&self.transform).map_err(|e| e.to_string())?;
                }
                (Err(e), _) => return Err(e.to_string()),
            }
        }
    }

    fn give(&self, data: &[u8], time: i64) -> windows::core::Result<()> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut memory = std::ptr::null_mut();
            buffer.Lock(&mut memory, None, None)?;
            // SAFETY: the buffer was made this long, and is ours while it's locked.
            std::ptr::copy_nonoverlapping(data.as_ptr(), memory, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    fn read(&mut self, sample: &IMFSample, nv12: &mut Vec<u8>) -> Result<(), String> {
        let Ok(buffer) = unsafe { sample.GetBufferByIndex(0) }.and_then(|b| b.cast::<IMFDXGIBuffer>()) else {
            // Windows' decoder does it on the processor if the graphics card won't.
            return Err("the graphics card can't decode this".into());
        };
        self.read_from_card(&buffer, nv12).map_err(|e| e.to_string())
    }

    fn read_from_card(&mut self, buffer: &IMFDXGIBuffer, nv12: &mut Vec<u8>) -> windows::core::Result<()> {
        let context = &self.device.context;
        unsafe {
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            // SAFETY: it succeeded, so that's a texture, and this reference to it is ours.
            let texture = ID3D11Texture2D::from_raw(raw);
            let mut layout = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut layout);
            let full = (layout.Width, layout.Height);
            let copy = match &self.copy {
                Some((copy, size)) if *size == full => copy,
                _ => &self.copy.insert((self.device.readable(full)?, full)).0,
            };
            context.CopySubresourceRegion(copy, 0, 0, 0, 0, &texture, buffer.GetSubresourceIndex()?, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            // SAFETY: an NV12 texture is mapped as its rows of brightness, then half as many of
            // colour, all `RowPitch` apart, and stays readable until it's unmapped.
            let memory = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * full.1 as usize * 3 / 2);
            // Never more than there is, whatever the decoder says of its pictures' size.
            let (w, h) = (self.size.0.min(full.0) as usize, self.size.1.min(full.1) as usize);
            let (luma, colour) = memory.split_at(pitch * full.1 as usize);
            nv12.clear();
            nv12.reserve(w * h * 3 / 2);
            for row in luma.chunks(pitch).take(h).chain(colour.chunks(pitch).take(h / 2)) {
                nv12.extend_from_slice(&row[..w]);
            }
            context.Unmap(copy, 0);
        }
        Ok(())
    }
}

impl Device {
    /// On the graphics card Windows uses by default, normally the one the screen is on.
    fn open() -> windows::core::Result<Self> {
        let (mut device, mut context, mut manager, mut token) = (None, None, None, 0);
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let missing = windows::core::Error::empty;
            let device: ID3D11Device = device.ok_or_else(missing)?;
            // The decoder uses it from threads of its own.
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.ok_or_else(missing)?;
            manager.ResetDevice(&device, token)?;
            Ok(Self { device, context: context.ok_or_else(missing)?, manager })
        }
    }

    /// An NV12 texture that the processor can read.
    fn readable(&self, (width, height): (u32, u32)) -> windows::core::Result<ID3D11Texture2D> {
        let layout = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&layout, None, Some(&mut texture))? };
        texture.ok_or_else(windows::core::Error::empty)
    }
}

/// Windows' decoders, best first.
fn decoders(codec: Codec) -> windows::core::Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    media_foundation::transforms(MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input), None)
}

/// Picks NV12 from what the decoder offers, and returns the size of its pictures.
fn choose_output(transform: &IMFTransform) -> windows::core::Result<(u32, u32)> {
    for i in 0.. {
        // Ends with an error once there are no more.
        let offer = unsafe { transform.GetOutputAvailableType(0, i)? };
        unsafe {
            if offer.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                continue;
            }
            transform.SetOutputType(0, &offer, 0)?;
            // One that has to be given memory for its pictures isn't using the graphics card.
            let info = transform.GetOutputStreamInfo(0)?;
            if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_NOTIMPL,
                    "it would decode on the processor",
                ));
            }
            let full = offer.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let mut shown = MFVideoArea::default();
            // SAFETY: it's plain numbers, so any bytes will do.
            let bytes = std::slice::from_raw_parts_mut((&raw mut shown).cast::<u8>(), size_of::<MFVideoArea>());
            return Ok(match offer.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) {
                Ok(()) => (shown.Area.cx as u32, shown.Area.cy as u32),
                Err(_) => ((full >> 32) as u32, full as u32),
            });
        }
    }
    unreachable!()
}
