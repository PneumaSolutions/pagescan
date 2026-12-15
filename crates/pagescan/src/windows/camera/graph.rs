//! The DirectShow calls: list cameras, start one in its best picture size, and read its newest frame.
//!
//! DirectShow, not Media Foundation: Media Foundation leaves out cameras that are only DirectShow filters, such as OBS's virtual camera, while DirectShow also lists every camera Media Foundation does, Freedom Scientific's PEARL bridge among them.
use std::{
    ffi::c_void,
    mem::{ManuallyDrop, replace},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use image::DynamicImage;
use windows::{
    Win32::{
        Graphics::Gdi::BITMAPINFOHEADER,
        Media::{
            DirectShow::*,
            KernelStreaming::IKsPropertySet,
            MediaFoundation::{
                AM_MEDIA_TYPE, AMPROPSETID_Pin, CLSID_FilterGraph, CLSID_SystemDeviceEnum,
                CLSID_VideoInputDeviceCategory, FORMAT_VideoInfo, FORMAT_VideoInfo2,
                PIN_CATEGORY_CAPTURE, VIDEOINFOHEADER,
            },
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IMoniker,
                StructuredStorage::IPropertyBag,
            },
            Variant::{VARIANT, VariantClear},
        },
    },
    core::{BOOL, BSTR, GUID, HRESULT, IUnknown, Interface, PCWSTR, Result, w},
};

use crate::common::rawvideo::{self, Layout};

const CLSID_SAMPLE_GRABBER: GUID = GUID::from_u128(0xc1f400a0_3f08_11d3_9f0b_006008039e37);
const CLSID_NULL_RENDERER: GUID = GUID::from_u128(0xc1f400a4_3f08_11d3_9f0b_006008039e37);
const VIDEO: GUID = GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
const RGB24: GUID = GUID::from_u128(0xe436eb7d_524f_11ce_9f53_0020af0ba770);
const RGB32: GUID = GUID::from_u128(0xe436eb7e_524f_11ce_9f53_0020af0ba770);
/// A FOURCC's GUID is this with the code in its first four bytes.
const FOURCC_TAIL: u128 = 0x0000_0010_8000_00aa_0038_9b71;
const VFW_E_WRONG_STATE: HRESULT = HRESULT(0x8004_0227_u32 as i32);

/// Left out of the Windows SDK's headers (it was in qedit.h), so out of the windows crate too. qedit.dll still comes with Windows.
#[windows_core::interface("6b652fff-11fe-4fce-92ad-0266b5d7c78f")]
unsafe trait ISampleGrabber: IUnknown {
    unsafe fn set_one_shot(&self, one_shot: BOOL) -> HRESULT;
    unsafe fn set_media_type(&self, media_type: *const AM_MEDIA_TYPE) -> HRESULT;
    unsafe fn get_connected_media_type(&self, media_type: *mut AM_MEDIA_TYPE) -> HRESULT;
    unsafe fn set_buffer_samples(&self, buffer: BOOL) -> HRESULT;
    unsafe fn get_current_buffer(&self, size: *mut i32, buffer: *mut i32) -> HRESULT;
    unsafe fn get_current_sample(&self, sample: *mut *mut c_void) -> HRESULT;
    unsafe fn set_callback(&self, callback: *mut c_void, which: i32) -> HRESULT;
}

#[windows_core::interface("0579154a-2b53-4994-b0d0-e773148eff85")]
unsafe trait ISampleGrabberCB: IUnknown {
    unsafe fn sample_cb(&self, time: f64, sample: *mut c_void) -> HRESULT;
    unsafe fn buffer_cb(&self, time: f64, buffer: *mut u8, length: i32) -> HRESULT;
}

/// Counts the frames that come in, for the debug log: a camera that sends black pictures is not one that stopped sending.
#[windows_core::implement(ISampleGrabberCB)]
struct Counter(Arc<AtomicU32>);

impl ISampleGrabberCB_Impl for Counter_Impl {
    unsafe fn sample_cb(&self, _: f64, _: *mut c_void) -> HRESULT {
        self.0.fetch_add(1, Ordering::Relaxed);
        HRESULT(0)
    }

    unsafe fn buffer_cb(&self, _: f64, _: *mut u8, _: i32) -> HRESULT {
        HRESULT(0)
    }
}

/// A media type DirectShow allocated, freed when dropped.
struct MediaType(*mut AM_MEDIA_TYPE);

impl MediaType {
    fn get(&self) -> &AM_MEDIA_TYPE {
        // SAFETY: only made from a non-null pointer a successful call gave.
        unsafe { &*self.0 }
    }
}

impl Drop for MediaType {
    fn drop(&mut self) {
        // SAFETY: the media type and its format block came from CoTaskMemAlloc.
        unsafe {
            free_contents(&mut *self.0);
            CoTaskMemFree(Some(self.0.cast()));
        }
    }
}

unsafe fn free_contents(media_type: &mut AM_MEDIA_TYPE) {
    unsafe {
        CoTaskMemFree(Some(media_type.pbFormat.cast()));
        ManuallyDrop::drop(&mut media_type.pUnk);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
    subtype: GUID,
    width: i32,
    height: i32,
}

impl Shape {
    fn area(&self) -> i64 {
        i64::from(self.width).abs() * i64::from(self.height).abs()
    }

    fn layout(&self) -> Option<Layout> {
        if self.subtype == RGB24 {
            return Some(Layout::Rgb24);
        }
        if self.subtype == RGB32 {
            return Some(Layout::Rgb32);
        }
        Some(match &fourcc(&self.subtype)? {
            b"YUY2" | b"YUYV" => Layout::Yuy2,
            b"UYVY" => Layout::Uyvy,
            b"NV12" => Layout::Nv12,
            b"I420" | b"IYUV" => Layout::I420,
            b"YV12" => Layout::Yv12,
            b"MJPG" => Layout::Jpeg,
            _ => return None,
        })
    }
}

impl std::fmt::Display for Shape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = if self.subtype == RGB24 {
            "RGB24".to_string()
        } else if self.subtype == RGB32 {
            "RGB32".to_string()
        } else {
            match fourcc(&self.subtype) {
                Some(code) if code.iter().all(u8::is_ascii_graphic) => {
                    String::from_utf8_lossy(&code).into_owned()
                }
                _ => format!("{:?}", self.subtype),
            }
        };
        write!(f, "{} x {} {kind}", self.width, self.height.abs())
    }
}

fn shape(media_type: &AM_MEDIA_TYPE) -> Option<Shape> {
    if media_type.majortype != VIDEO || media_type.pbFormat.is_null() {
        return None;
    }
    let size = media_type.cbFormat as usize;
    let block = media_type.pbFormat;
    // SAFETY: the format GUID says which header the block holds, and its size is checked. Read unaligned.
    let header = unsafe {
        if media_type.formattype == FORMAT_VideoInfo && size >= size_of::<VIDEOINFOHEADER>() {
            block.cast::<VIDEOINFOHEADER>().read_unaligned().bmiHeader
        } else if media_type.formattype == FORMAT_VideoInfo2 && size >= 112 {
            // VIDEOINFOHEADER2's bitmap header is at 72.
            block.add(72).cast::<BITMAPINFOHEADER>().read_unaligned()
        } else {
            return None;
        }
    };
    Some(Shape {
        subtype: media_type.subtype,
        width: header.biWidth,
        height: header.biHeight,
    })
}

fn fourcc(subtype: &GUID) -> Option<[u8; 4]> {
    let value = subtype.to_u128();
    (value & (u128::MAX >> 32) == FOURCC_TAIL).then(|| ((value >> 96) as u32).to_le_bytes())
}

pub(crate) struct Camera {
    pub(crate) name: String,
    /// The device's path, with its USB vendor and product IDs; empty for a camera that is only software.
    pub(crate) path: String,
    pub(crate) class: String,
    source: Source,
}

enum Source {
    Device(IMoniker),
    /// An AVI file read as a camera would send it, for the tests.
    #[cfg(test)]
    Video(std::path::PathBuf),
}

impl Camera {
    #[cfg(test)]
    pub(crate) fn video(path: std::path::PathBuf) -> Self {
        Self {
            name: path.display().to_string(),
            path: String::new(),
            class: String::new(),
            source: Source::Video(path),
        }
    }
}

/// Every camera DirectShow lists. COM must be initialized on this thread.
pub(crate) fn cameras() -> Result<Vec<Camera>> {
    let mut cameras = Vec::new();
    // SAFETY: every out pointer is a live local.
    unsafe {
        let devices: ICreateDevEnum =
            CoCreateInstance(&CLSID_SystemDeviceEnum, None, CLSCTX_INPROC_SERVER)?;
        let mut list = None;
        devices.CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut list, 0)?;
        // None (with S_FALSE) when there are no cameras at all.
        let Some(list) = list else {
            return Ok(cameras);
        };
        let mut next = [None];
        while list.Next(&mut next, None) == HRESULT(0) {
            let Some(moniker) = next[0].take() else {
                break;
            };
            let bag = moniker.BindToStorage::<_, _, IPropertyBag>(None, None).ok();
            let read = |name| {
                bag.as_ref()
                    .and_then(|bag| property(bag, name))
                    .unwrap_or_default()
            };
            cameras.push(Camera {
                name: read(w!("FriendlyName")),
                path: read(w!("DevicePath")),
                class: read(w!("CLSID")),
                source: Source::Device(moniker),
            });
        }
    }
    Ok(cameras)
}

unsafe fn property(bag: &IPropertyBag, name: PCWSTR) -> Option<String> {
    unsafe {
        let mut value = VARIANT::default();
        bag.Read(name, &mut value, None).ok()?;
        let text = BSTR::try_from(&value)
            .ok()
            .map(|text| String::from_utf16_lossy(&text));
        let _ = VariantClear(&mut value);
        text
    }
}

/// A camera running in a graph of its own, which keeps its newest frame.
pub(crate) struct Stream {
    graph: IGraphBuilder,
    grabber: ISampleGrabber,
    pub(crate) shape: Shape,
    frames: Arc<AtomicU32>,
}

impl Stream {
    /// Starts the camera in its largest picture size.
    pub(crate) fn start(camera: &Camera) -> Result<Self> {
        // SAFETY: plain COM calls on live objects; the media types outlive the calls they are passed to.
        unsafe {
            let graph: IGraphBuilder =
                CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER)?;
            let source: IBaseFilter = match &camera.source {
                Source::Device(moniker) => moniker.BindToObject(None, None)?,
                #[cfg(test)]
                Source::Video(_) => CoCreateInstance(
                    &GUID::from_u128(0x1b544c20_fd0b_11ce_8c63_00aa0044b51e),
                    None,
                    CLSCTX_INPROC_SERVER,
                )?,
            };
            graph.AddFilter(&source, w!("Camera"))?;
            #[cfg(test)]
            if let Source::Video(path) = &camera.source {
                let file = graph
                    .AddSourceFilter(&windows::core::HSTRING::from(path.as_path()), w!("File"))?;
                graph.ConnectDirect(
                    &first_pin(&file, PINDIR_OUTPUT)?,
                    &first_pin(&source, PINDIR_INPUT)?,
                    None,
                )?;
            }
            let (pin, formats) = output(&source)?;
            for (_, shape) in &formats {
                crate::debug(&format!("{}: offers {shape}", camera.name));
            }
            // The largest picture, in a pixel layout decoded here if there is one: Windows' own converter turns YUY2 upside down, and has none for NV12.
            let best = |decodable: bool| {
                formats
                    .iter()
                    .filter(|(_, shape)| shape.layout().is_some() == decodable)
                    .max_by_key(|(_, shape)| shape.area())
            };
            let (format, convert) = match (best(true), best(false)) {
                (Some(native), _) => (native, false),
                (None, Some(other)) => (other, true),
                (None, None) => return Err(error("The camera offers no picture sizes.")),
            };
            if let Ok(config) = pin.cast::<IAMStreamConfig>() {
                config.SetFormat(format.0.get())?;
            }
            let grabber_filter: IBaseFilter =
                CoCreateInstance(&CLSID_SAMPLE_GRABBER, None, CLSCTX_INPROC_SERVER)?;
            let grabber: ISampleGrabber = grabber_filter.cast()?;
            let accepted = AM_MEDIA_TYPE {
                majortype: VIDEO,
                subtype: if convert { RGB24 } else { format.1.subtype },
                ..Default::default()
            };
            grabber.set_media_type(&accepted).ok()?;
            grabber.set_one_shot(false.into()).ok()?;
            grabber.set_buffer_samples(true.into()).ok()?;
            let frames = Arc::new(AtomicU32::new(0));
            let counter: ISampleGrabberCB = Counter(Arc::clone(&frames)).into();
            // 0 asks for sample_cb. The grabber keeps its own reference.
            grabber.set_callback(counter.as_raw(), 0).ok()?;
            let sink: IBaseFilter =
                CoCreateInstance(&CLSID_NULL_RENDERER, None, CLSCTX_INPROC_SERVER)?;
            graph.AddFilter(&grabber_filter, w!("Grabber"))?;
            graph.AddFilter(&sink, w!("Sink"))?;
            let grabber_in = first_pin(&grabber_filter, PINDIR_INPUT)?;
            if convert {
                graph.Connect(&pin, &grabber_in)?;
            } else {
                graph.ConnectDirect(&pin, &grabber_in, Some(format.0.get()))?;
            }
            graph.Connect(
                &first_pin(&grabber_filter, PINDIR_OUTPUT)?,
                &first_pin(&sink, PINDIR_INPUT)?,
            )?;
            let mut connected = AM_MEDIA_TYPE::default();
            grabber.get_connected_media_type(&mut connected).ok()?;
            let shape = shape(&connected).unwrap_or(format.1);
            free_contents(&mut connected);
            // With the graph's own clock: without one, the PEARL's bridge sent the same frame 1,400 times a second.
            graph.cast::<IMediaControl>()?.Run()?;
            crate::debug(&format!("{}: started in {shape}", camera.name));
            Ok(Self {
                graph,
                grabber,
                shape,
                frames,
            })
        }
    }

    /// The newest frame, or None before the first one has come.
    pub(crate) fn frame(&self) -> Result<Option<Vec<u8>>> {
        // A JPEG frame that came in between the two calls may be larger; then the next call tries again.
        let mut size = 0;
        // SAFETY: without a buffer, the call gives only the size.
        let result = unsafe { self.grabber.get_current_buffer(&mut size, null_mut()) };
        if result == VFW_E_WRONG_STATE || (result.is_ok() && size <= 0) {
            return Ok(None);
        }
        result.ok()?;
        // Whole 32-bit units, since the buffer is declared as a pointer to them, with room for a larger frame.
        let room = size as usize + size as usize / 4;
        let mut buffer = vec![0_i32; room.div_ceil(4)];
        let mut got = (buffer.len() * 4) as i32;
        // SAFETY: the grabber writes at most `got` bytes, which the buffer has.
        let result = unsafe {
            self.grabber
                .get_current_buffer(&mut got, buffer.as_mut_ptr())
        };
        if result.is_err() || got <= 0 || got as usize > buffer.len() * 4 {
            return Ok(None);
        }
        let mut bytes: Vec<u8> = buffer.iter().flat_map(|v| v.to_ne_bytes()).collect();
        bytes.truncate(got as usize);
        Ok(Some(bytes))
    }

    pub(crate) fn decode(&self, frame: &[u8]) -> std::result::Result<DynamicImage, String> {
        let layout = self.shape.layout().ok_or_else(|| {
            format!(
                "The camera sends pictures in a form that can't be read ({}).",
                self.shape
            )
        })?;
        rawvideo::decode(layout, self.shape.width, self.shape.height, frame)
    }

    pub(crate) fn frames(&self) -> u32 {
        self.frames.load(Ordering::Relaxed)
    }

    /// Why the camera stopped, if the graph says it did.
    pub(crate) fn problem(&self) -> Option<String> {
        let mut problem = None;
        // SAFETY: the parameters are freed as the API asks.
        unsafe {
            let events = self.graph.cast::<IMediaEvent>().ok()?;
            let (mut code, mut first, mut second) = (0, 0, 0);
            while events
                .GetEvent(&mut code, &mut first, &mut second, 0)
                .is_ok()
            {
                match code {
                    // EC_DEVICE_LOST
                    0x1F => problem = Some("The camera was unplugged.".to_string()),
                    // EC_ERRORABORT, EC_STREAM_ERROR_STOPPED
                    0x03 | 0x06 => {
                        problem = Some(format!(
                            "The camera stopped with error {:#010x}.",
                            first as u32
                        ));
                    }
                    _ => {}
                }
                let _ = events.FreeEventParams(code, first, second);
            }
        }
        problem
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: a plain COM call; the graph and its filters go when the last reference does.
        unsafe {
            if let Ok(control) = self.graph.cast::<IMediaControl>() {
                let _ = control.Stop();
            }
        }
    }
}

fn error(message: &str) -> windows::core::Error {
    super::super::error(message)
}

unsafe fn each_pin(filter: &IBaseFilter) -> Result<Vec<IPin>> {
    let mut pins = Vec::new();
    unsafe {
        let list = filter.EnumPins()?;
        let mut next = [None];
        while list.Next(&mut next, None) == HRESULT(0) {
            pins.extend(next[0].take());
        }
    }
    Ok(pins)
}

unsafe fn first_pin(filter: &IBaseFilter, direction: PIN_DIRECTION) -> Result<IPin> {
    unsafe {
        each_pin(filter)?
            .into_iter()
            .find(|pin| pin.QueryDirection() == Ok(direction))
            .ok_or_else(|| error("A filter has no pin."))
    }
}

/// The camera's video output, and the formats it offers: its capture output if it says which that is.
unsafe fn output(filter: &IBaseFilter) -> Result<(IPin, Vec<(MediaType, Shape)>)> {
    let mut found = Vec::new();
    unsafe {
        for pin in each_pin(filter)? {
            if pin.QueryDirection()? != PINDIR_OUTPUT {
                continue;
            }
            let formats = formats(&pin);
            if !formats.is_empty() {
                found.push((is_capture(&pin), pin, formats));
            }
        }
    }
    let index = found.iter().position(|(capture, ..)| *capture).unwrap_or(0);
    if found.is_empty() {
        return Err(error("The camera offers no picture sizes."));
    }
    let (_, pin, formats) = found.swap_remove(index);
    Ok((pin, formats))
}

unsafe fn is_capture(pin: &IPin) -> bool {
    /// AMPROPERTY_PIN_CATEGORY
    const CATEGORY: u32 = 0;
    let mut category = GUID::zeroed();
    let mut returned = 0;
    let size = size_of::<GUID>() as u32;
    // SAFETY: the property is a GUID, which `category` has room for.
    let read = unsafe {
        pin.cast::<IKsPropertySet>().and_then(|set| {
            let value = (&raw mut category).cast();
            set.Get(
                &AMPROPSETID_Pin,
                CATEGORY,
                null(),
                0,
                value,
                size,
                &mut returned,
            )
        })
    };
    read.is_ok() && category == PIN_CATEGORY_CAPTURE
}

/// From the pin's capabilities, or else its current format, or the types it offers to connect with.
unsafe fn formats(pin: &IPin) -> Vec<(MediaType, Shape)> {
    let mut formats = Vec::new();
    unsafe {
        let config = pin.cast::<IAMStreamConfig>().ok();
        if let Some(config) = &config {
            let (mut count, mut size) = (0, 0);
            if config
                .GetNumberOfCapabilities(&mut count, &mut size)
                .is_ok()
            {
                // As large as the driver says it writes, and aligned for the 64-bit fields in it.
                let room = (size.max(0) as usize).max(size_of::<VIDEO_STREAM_CONFIG_CAPS>());
                let mut caps = vec![0_u64; room.div_ceil(8)];
                for index in 0..count {
                    let mut media_type = null_mut();
                    if config
                        .GetStreamCaps(index, &mut media_type, caps.as_mut_ptr().cast())
                        .is_ok()
                    {
                        add_format(&mut formats, media_type);
                    }
                }
            }
        }
        if formats.is_empty()
            && let Some(Ok(media_type)) = config.map(|config| config.GetFormat())
        {
            add_format(&mut formats, media_type);
        }
        if formats.is_empty()
            && let Ok(list) = pin.EnumMediaTypes()
        {
            let mut next = [null_mut()];
            while list.Next(&mut next, None) == HRESULT(0) {
                add_format(&mut formats, replace(&mut next[0], null_mut()));
            }
        }
    }
    formats
}

/// Takes over `media_type`, and drops it when it isn't video.
fn add_format(formats: &mut Vec<(MediaType, Shape)>, media_type: *mut AM_MEDIA_TYPE) {
    if media_type.is_null() {
        return;
    }
    let media_type = MediaType(media_type);
    if let Some(shape) = shape(media_type.get()) {
        formats.push((media_type, shape));
    }
}
