//! H.264 encoding and decoding with Media Foundation.
//!
//! Both directions use Media Foundation transforms, preferring GPU codecs
//! supplied by the graphics driver, with the Microsoft H.264 transforms as
//! fallback. The streams are configured for low latency without B-frames.
//!
//! * [`H264Encoder`] takes NV12 pictures and produces an Annex B byte stream
//!   (start codes; SPS and PPS precede every key frame).
//! * [`H264Decoder`] takes that stream and produces NV12 pictures.
//! * [`convert`] converts between BGRA / RGBA and NV12 and shrinks pictures.
//!
//! An encoder or decoder must be used on the thread that created it.
//!
//! Hardware transforms are tried first using their asynchronous event
//! contract. Missing or rejected hardware falls back to Windows software.

#[cfg(not(windows))]
compile_error!("TS Remote targets Windows 10/11 only");

pub mod aac;
pub mod convert;
mod hardware;
mod simd;

use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonBufferSize,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_LITE, MFStartup, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
    eAVEncH264VProfile_Base,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

/// Why encoding or decoding failed.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    /// Media Foundation or the H.264 codec is not available on this system
    /// (for example Windows "N" editions without the Media Feature Pack).
    #[error("the Windows H.264 codec is not available: {0}")]
    Unavailable(String),
    /// A parameter is outside what the codec supports.
    #[error("invalid codec parameter: {0}")]
    Invalid(String),
    /// A Media Foundation call failed.
    #[error("{context}: {source}")]
    MediaFoundation {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
}

fn mf(context: &'static str) -> impl FnOnce(windows::core::Error) -> CodecError {
    move |source| CodecError::MediaFoundation { context, source }
}

type Result<T> = std::result::Result<T, CodecError>;

/// Initialises COM for the calling thread and Media Foundation for the
/// process. Media Foundation stays initialised until the process exits.
fn startup() -> Result<()> {
    // SAFETY: no preconditions. A thread that already uses another COM
    // apartment keeps it; that is fine for these in-process transforms.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    STARTED
        // SAFETY: no preconditions.
        .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| e.to_string()))
        .clone()
        .map_err(CodecError::Unavailable)
}

fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn video_type(subtype: &GUID, width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    // SAFETY: plain COM calls; the GUID pointers refer to live constants.
    unsafe {
        let media_type = MFCreateMediaType().map_err(mf("MFCreateMediaType"))?;
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(mf("MF_MT_MAJOR_TYPE"))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(mf("MF_MT_SUBTYPE"))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))
            .map_err(mf("MF_MT_FRAME_SIZE"))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))
            .map_err(mf("MF_MT_FRAME_RATE"))?;
        media_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
            .map_err(mf("MF_MT_PIXEL_ASPECT_RATIO"))?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(mf("MF_MT_INTERLACE_MODE"))?;
        Ok(media_type)
    }
}

fn create_transform(clsid: &GUID, what: &str) -> Result<IMFTransform> {
    // SAFETY: plain COM activation of an in-process transform.
    unsafe { CoCreateInstance(clsid, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| CodecError::Unavailable(format!("{what}: {e}")))
}

/// Sets a codec property; codecs may reject optional properties.
fn set_property(api: &Option<ICodecAPI>, property: &GUID, value: VARIANT, name: &str) -> bool {
    if let Some(api) = api {
        // SAFETY: both pointers refer to live values for the call.
        if let Err(e) = unsafe { api.SetValue(property, &value) } {
            tracing::debug!(property = name, error = %e, "codec property not accepted");
            return false;
        }
        return true;
    }
    false
}

/// Wraps `data` in a media sample with the given time (100 ns units).
fn make_sample(data: &[u8], time_hns: i64, duration_hns: i64) -> Result<IMFSample> {
    let len =
        u32::try_from(data.len()).map_err(|_| CodecError::Invalid("picture too large".into()))?;
    // SAFETY: the buffer is locked before its memory is written and holds
    // at least `len` bytes.
    unsafe {
        let buffer = MFCreateMemoryBuffer(len).map_err(mf("MFCreateMemoryBuffer"))?;
        let mut ptr = std::ptr::null_mut();
        buffer
            .Lock(&mut ptr, None, None)
            .map_err(mf("IMFMediaBuffer::Lock"))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buffer.Unlock().map_err(mf("IMFMediaBuffer::Unlock"))?;
        buffer
            .SetCurrentLength(len)
            .map_err(mf("SetCurrentLength"))?;
        let sample = MFCreateSample().map_err(mf("MFCreateSample"))?;
        sample
            .AddBuffer(&buffer)
            .map_err(mf("IMFSample::AddBuffer"))?;
        sample
            .SetSampleTime(time_hns)
            .map_err(mf("SetSampleTime"))?;
        sample
            .SetSampleDuration(duration_hns)
            .map_err(mf("SetSampleDuration"))?;
        Ok(sample)
    }
}

/// Copies the bytes of a sample.
fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    // SAFETY: the buffer is locked while its memory is read; `len` bytes
    // are valid as reported by the lock.
    unsafe {
        let buffer: IMFMediaBuffer = sample
            .ConvertToContiguousBuffer()
            .map_err(mf("ConvertToContiguousBuffer"))?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer
            .Lock(&mut ptr, None, Some(&mut len))
            .map_err(mf("IMFMediaBuffer::Lock"))?;
        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock().map_err(mf("IMFMediaBuffer::Unlock"))?;
        Ok(data)
    }
}

enum Output {
    Sample(IMFSample),
    NeedMoreInput,
    StreamChange,
}

/// Pulls one output sample from a transform, reusing a cached sample/buffer
/// when the transform does not allocate its own output samples.
fn process_output_cached(
    transform: &IMFTransform,
    cache: &mut Option<(IMFSample, IMFMediaBuffer, u32)>,
) -> Result<Output> {
    // SAFETY: the output structure owns the sample for the duration of the
    // call and is taken apart again afterwards, whatever the result.
    unsafe {
        let info = transform
            .GetOutputStreamInfo(0)
            .map_err(mf("GetOutputStreamInfo"))?;
        let provides = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let sample = if provides {
            None
        } else {
            let needed = info.cbSize.max(64 * 1024);
            let can_reuse = cache.as_ref().is_some_and(|(_, _, cap)| *cap >= needed);
            if !can_reuse {
                let sample = MFCreateSample().map_err(mf("MFCreateSample"))?;
                let buffer = MFCreateMemoryBuffer(needed).map_err(mf("MFCreateMemoryBuffer"))?;
                sample
                    .AddBuffer(&buffer)
                    .map_err(mf("IMFSample::AddBuffer"))?;
                *cache = Some((sample, buffer, needed));
            }
            let (sample, buffer, _) = cache.as_ref().expect("cache populated");
            let _ = buffer.SetCurrentLength(0);
            Some(sample.clone())
        };
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let result = transform.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
        let sample = ManuallyDrop::take(&mut output.pSample);
        drop(ManuallyDrop::take(&mut output.pEvents));
        match result {
            Ok(()) => sample
                .map(Output::Sample)
                .ok_or_else(|| CodecError::Unavailable("the codec returned no sample".to_owned())),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::NeedMoreInput),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::StreamChange),
            Err(e) => Err(mf("IMFTransform::ProcessOutput")(e)),
        }
    }
}

/// Pulls one output sample from a transform.
fn process_output(transform: &IMFTransform) -> Result<Output> {
    let mut unused = None;
    process_output_cached(transform, &mut unused)
}

fn begin_streaming(transform: &IMFTransform) {
    // SAFETY: plain COM calls. Transforms may ignore these notifications.
    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }
}

/// Whether an Annex B stream contains an IDR picture (NAL unit type 5).
pub fn contains_keyframe(annex_b: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            if annex_b[i + 3] & 0x1f == 5 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// Parameters of an encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Picture size; both must be even and at least 64.
    pub width: u32,
    pub height: u32,
    /// Nominal frame rate.
    pub fps: u32,
    /// Target bit rate in bits per second.
    pub bitrate: u32,
}

fn encoder_buffer_bytes(config: EncoderConfig) -> u32 {
    // At low frame rates, use at most 100 ms rather than two whole frames.
    // Keep a small minimum for parameter sets and a useful initial IDR.
    (u64::from(config.bitrate) / 8 * 2 / u64::from(config.fps.max(20)))
        .clamp(64 * 1024, 4 * 1024 * 1024) as u32
}

/// One encoded picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// Annex B byte stream of this picture.
    pub data: Vec<u8>,
    /// The picture can be decoded without earlier pictures.
    pub keyframe: bool,
    /// Presentation time passed to [`H264Encoder::encode`], in microseconds.
    pub timestamp_us: u64,
}

/// Low-latency H.264 encoder, preferring available hardware transforms.
pub struct H264Encoder {
    transform: IMFTransform,
    api: Option<ICodecAPI>,
    config: EncoderConfig,
    asynchronous: Option<hardware::AsyncTransform>,
    activation: Option<hardware::Activation>,
    name: String,
    output_cache: Option<(IMFSample, IMFMediaBuffer, u32)>,
}

impl H264Encoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        if config.width < 64
            || config.height < 64
            || !config.width.is_multiple_of(2)
            || !config.height.is_multiple_of(2)
        {
            return Err(CodecError::Invalid(format!(
                "picture size {}x{} must be even and at least 64x64",
                config.width, config.height
            )));
        }
        if !(1..=144).contains(&config.fps) || config.bitrate < 50_000 {
            return Err(CodecError::Invalid(
                "frame rate or bit rate out of range".to_owned(),
            ));
        }
        startup()?;
        for candidate in hardware::candidates(true) {
            let name = candidate.name.clone();
            match Self::from_transform(
                config,
                candidate.transform,
                Some(candidate.activation),
                name.clone(),
            ) {
                Ok(encoder) => {
                    tracing::info!(encoder = %name, hardware = true, "H.264 encoder selected");
                    return Ok(encoder);
                }
                Err(error) => {
                    tracing::debug!(encoder = %name, %error, "hardware encoder rejected, trying fallback")
                }
            }
        }
        Self::software(config)
    }

    fn software(config: EncoderConfig) -> Result<Self> {
        let transform = create_transform(&CLSID_MSH264EncoderMFT, "H.264 encoder")?;
        let encoder = Self::from_transform(
            config,
            transform,
            None,
            "Microsoft H.264 software encoder".to_owned(),
        )?;
        tracing::info!(encoder = %encoder.name, hardware = false, "H.264 encoder selected");
        Ok(encoder)
    }

    fn from_transform(
        config: EncoderConfig,
        transform: IMFTransform,
        activation: Option<hardware::Activation>,
        name: String,
    ) -> Result<Self> {
        let asynchronous = if activation.is_some() {
            hardware::AsyncTransform::unlock(&transform)?
        } else {
            None
        };
        let api: Option<ICodecAPI> = transform.cast().ok();
        set_property(
            &api,
            &CODECAPI_AVLowLatencyMode,
            VARIANT::from(true),
            "low latency",
        );
        // The Microsoft encoder rejects LowDelayVBR, leaving its default
        // unconstrained VBR active. That creates large bursts even with an
        // otherwise idle network. CBR is supported by the software encoder
        // and certified hardware; the output media type supplies the target.
        let rate_ok = set_property(
            &api,
            &CODECAPI_AVEncCommonRateControlMode,
            VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            "rate control",
        ) || (activation.is_some()
            && set_property(
                &api,
                &CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32),
                "rate control (LowDelayVBR)",
            ));
        if !rate_ok {
            return Err(CodecError::Unavailable(
                "the encoder does not accept low-latency CBR".into(),
            ));
        }
        set_property(
            &api,
            &CODECAPI_AVEncCommonMeanBitRate,
            VARIANT::from(config.bitrate),
            "bit rate",
        );
        // Keep the rate-control reservoir to about two frames. The default
        // reservoir is intended for file/video playback and allows bursts
        // which spend much longer waiting in a remote-desktop transport.
        set_property(
            &api,
            &CODECAPI_AVEncCommonBufferSize,
            VARIANT::from(encoder_buffer_bytes(config)),
            "rate-control buffer",
        );
        set_property(
            &api,
            &CODECAPI_AVEncCommonQualityVsSpeed,
            VARIANT::from(15u32),
            "real-time encoding complexity",
        );
        set_property(
            &api,
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            VARIANT::from(0u32),
            "B-frame count",
        );
        // Key frames are produced on request; a long interval is the fallback.
        set_property(
            &api,
            &CODECAPI_AVEncMPVGOPSize,
            VARIANT::from(config.fps * 10),
            "GOP size",
        );

        let output = video_type(&MFVideoFormat_H264, config.width, config.height, config.fps)?;
        // SAFETY: plain COM calls on valid interfaces.
        unsafe {
            output
                .SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate)
                .map_err(mf("MF_MT_AVG_BITRATE"))?;
            output
                .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)
                .map_err(mf("MF_MT_MPEG2_PROFILE"))?;
            transform.SetOutputType(0, &output, 0).map_err(|e| {
                CodecError::Invalid(format!(
                    "the encoder does not accept {}x{} at {} fps: {e}",
                    config.width, config.height, config.fps
                ))
            })?;
            let input = video_type(&MFVideoFormat_NV12, config.width, config.height, config.fps)?;
            transform
                .SetInputType(0, &input, 0)
                .map_err(mf("encoder SetInputType"))?;
        }
        begin_streaming(&transform);
        Ok(Self {
            transform,
            api,
            config,
            asynchronous,
            activation,
            name,
            output_cache: None,
        })
    }

    pub fn config(&self) -> EncoderConfig {
        self.config
    }

    pub fn implementation(&self) -> &str {
        &self.name
    }
    pub fn is_hardware(&self) -> bool {
        self.activation.is_some()
    }

    /// Changes the target bit rate while encoding.
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        if bitrate < 50_000 {
            return Err(CodecError::Invalid("bit rate out of range".into()));
        }
        if !set_property(
            &self.api,
            &CODECAPI_AVEncCommonMeanBitRate,
            VARIANT::from(bitrate),
            "bit rate",
        ) {
            return Err(CodecError::Unavailable(
                "the encoder rejected the new bit rate".into(),
            ));
        }
        self.config.bitrate = bitrate;
        set_property(
            &self.api,
            &CODECAPI_AVEncCommonBufferSize,
            VARIANT::from(encoder_buffer_bytes(self.config)),
            "rate-control buffer",
        );
        Ok(())
    }

    /// Encodes one NV12 picture of the configured size.
    ///
    /// `force_keyframe` makes this picture decodable on its own (used when
    /// a viewer joins or reports a loss). Usually exactly one encoded frame
    /// is returned.
    pub fn encode(
        &mut self,
        nv12: &[u8],
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        match self.encode_inner(nv12, timestamp_us, force_keyframe) {
            Err(error) if self.is_hardware() => {
                tracing::warn!(encoder = %self.name, %error, "hardware encoding failed; continuing with software");
                *self = Self::software(self.config)?;
                self.encode_inner(nv12, timestamp_us, true)
            }
            result => result,
        }
    }

    fn encode_inner(
        &mut self,
        nv12: &[u8],
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        let expected = convert::nv12_len(self.config.width, self.config.height);
        if nv12.len() != expected {
            return Err(CodecError::Invalid(format!(
                "NV12 picture has {} bytes, expected {expected}",
                nv12.len()
            )));
        }
        if force_keyframe {
            set_property(
                &self.api,
                &CODECAPI_AVEncVideoForceKeyFrame,
                VARIANT::from(1u32),
                "force key frame",
            );
        }
        let duration = 10_000_000 / i64::from(self.config.fps);
        let sample = make_sample(nv12, (timestamp_us * 10) as i64, duration)?;
        if let Some(asynchronous) = &mut self.asynchronous {
            let mut output = Vec::new();
            asynchronous.submit(&self.transform, &sample, &mut output)?;
            let mut frames = Vec::new();
            for value in output {
                if let Output::Sample(sample) = value {
                    let data = sample_bytes(&sample)?;
                    // SAFETY: plain COM call on the returned live sample.
                    let time = unsafe { sample.GetSampleTime() }.unwrap_or(0);
                    frames.push(EncodedFrame {
                        keyframe: contains_keyframe(&data),
                        data,
                        timestamp_us: (time.max(0) / 10) as u64,
                    });
                } else if matches!(value, Output::StreamChange) {
                    return Err(CodecError::Unavailable(
                        "unexpected hardware encoder format change".into(),
                    ));
                }
            }
            return Ok(frames);
        }
        // SAFETY: plain COM call with a valid sample.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }
            .map_err(mf("encoder ProcessInput"))?;

        let mut frames = Vec::new();
        loop {
            match process_output_cached(&self.transform, &mut self.output_cache)? {
                Output::Sample(sample) => {
                    let data = sample_bytes(&sample)?;
                    // SAFETY: plain COM call.
                    let time = unsafe { sample.GetSampleTime() }.unwrap_or(0);
                    frames.push(EncodedFrame {
                        keyframe: contains_keyframe(&data),
                        data,
                        timestamp_us: (time.max(0) / 10) as u64,
                    });
                }
                Output::NeedMoreInput => break,
                // The encoder's output format is fixed by this type.
                Output::StreamChange => {
                    return Err(CodecError::Unavailable(
                        "unexpected encoder format change".into(),
                    ));
                }
            }
        }
        Ok(frames)
    }
}

/// One decoded picture in NV12.
pub struct DecodedFrame {
    /// Size of the coded picture, which may exceed the visible size (H.264
    /// codes multiples of 16). The visible picture is the top-left part.
    pub coded_width: u32,
    pub coded_height: u32,
    /// Length of one row in `data`.
    pub stride: usize,
    /// Luma plane (`stride * coded_height` bytes) followed by the UV plane.
    pub data: Vec<u8>,
    pub timestamp_us: u64,
}

impl DecodedFrame {
    /// Offset of the UV plane in `data`.
    pub fn uv_offset(&self) -> usize {
        self.stride * self.coded_height as usize
    }

    /// Converts the top-left `width` x `height` pixels to RGBA.
    pub fn to_rgba(&self, width: u32, height: u32, out: &mut Vec<u8>) {
        let width = width.min(self.coded_width);
        let height = height.min(self.coded_height);
        convert::nv12_to_rgba(
            &self.data,
            self.stride,
            self.uv_offset(),
            width,
            height,
            out,
        );
    }
}

/// Low-latency H.264 decoder, preferring available hardware transforms.
pub struct H264Decoder {
    transform: IMFTransform,
    coded_width: u32,
    coded_height: u32,
    stride: usize,
    asynchronous: Option<hardware::AsyncTransform>,
    activation: Option<hardware::Activation>,
    name: String,
    output_cache: Option<(IMFSample, IMFMediaBuffer, u32)>,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        startup()?;
        for candidate in hardware::candidates(false) {
            let name = candidate.name.clone();
            match Self::from_transform(
                candidate.transform,
                Some(candidate.activation),
                name.clone(),
            ) {
                Ok(decoder) => {
                    tracing::info!(decoder = %name, hardware = true, "H.264 decoder selected");
                    return Ok(decoder);
                }
                Err(error) => {
                    tracing::debug!(decoder = %name, %error, "hardware decoder rejected, trying fallback")
                }
            }
        }
        Self::software()
    }

    fn software() -> Result<Self> {
        let transform = create_transform(&CLSID_MSH264DecoderMFT, "H.264 decoder")?;
        let decoder = Self::from_transform(
            transform,
            None,
            "Microsoft H.264 software decoder".to_owned(),
        )?;
        tracing::info!(decoder = %decoder.name, hardware = false, "H.264 decoder selected");
        Ok(decoder)
    }

    fn from_transform(
        transform: IMFTransform,
        activation: Option<hardware::Activation>,
        name: String,
    ) -> Result<Self> {
        let asynchronous = if activation.is_some() {
            hardware::AsyncTransform::unlock(&transform)?
        } else {
            None
        };
        // SAFETY: plain COM calls on valid interfaces.
        unsafe {
            if let Ok(attributes) = transform.GetAttributes() {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let api: Option<ICodecAPI> = transform.cast().ok();
            // Unlike the encoder and the generic codec API, Microsoft's
            // H.264 decoder requires VT_UI4 here, not VARIANT_BOOL. Passing
            // true can be rejected and leave decoded pictures buffered.
            // Third-party hardware transforms may implement the generic
            // Boolean contract instead, so try that only if UI4 is rejected.
            if !set_property(
                &api,
                &CODECAPI_AVLowLatencyMode,
                VARIANT::from(1u32),
                "decoder low latency (UI4)",
            ) {
                set_property(
                    &api,
                    &CODECAPI_AVLowLatencyMode,
                    VARIANT::from(true),
                    "decoder low latency (BOOL)",
                );
            }

            let input = MFCreateMediaType().map_err(mf("MFCreateMediaType"))?;
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(mf("MF_MT_MAJOR_TYPE"))?;
            input
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(mf("MF_MT_SUBTYPE"))?;
            transform
                .SetInputType(0, &input, 0)
                .map_err(mf("decoder SetInputType"))?;
        }
        let mut decoder = Self {
            transform,
            coded_width: 0,
            coded_height: 0,
            stride: 0,
            asynchronous,
            activation,
            name,
            output_cache: None,
        };
        decoder.select_output_type()?;
        begin_streaming(&decoder.transform);
        Ok(decoder)
    }

    pub fn implementation(&self) -> &str {
        &self.name
    }
    pub fn is_hardware(&self) -> bool {
        self.activation.is_some()
    }

    /// Chooses NV12 among the output formats the decoder offers and records
    /// the picture geometry. Called again whenever the stream format changes.
    fn select_output_type(&mut self) -> Result<()> {
        // SAFETY: plain COM calls on valid interfaces.
        unsafe {
            for index in 0..64 {
                let Ok(candidate) = self.transform.GetOutputAvailableType(0, index) else {
                    break;
                };
                if candidate.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                    continue;
                }
                self.transform
                    .SetOutputType(0, &candidate, 0)
                    .map_err(mf("decoder SetOutputType"))?;
                if let Ok(size) = candidate.GetUINT64(&MF_MT_FRAME_SIZE) {
                    self.coded_width = (size >> 32) as u32;
                    self.coded_height = size as u32;
                }
                let stride = candidate
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .map(|s| s as i32)
                    .unwrap_or(0);
                self.stride = if stride > 0 {
                    stride as usize
                } else {
                    self.coded_width as usize
                };
                return Ok(());
            }
        }
        Err(CodecError::Unavailable(
            "the decoder offers no NV12 output".to_owned(),
        ))
    }

    /// Feeds one encoded picture (Annex B) and returns the pictures that
    /// became available. With a low-latency stream that is usually one.
    pub fn decode(&mut self, annex_b: &[u8], timestamp_us: u64) -> Result<Vec<DecodedFrame>> {
        match self.decode_inner(annex_b, timestamp_us) {
            Err(error) if self.is_hardware() => {
                tracing::warn!(decoder = %self.name, %error, "hardware decoding failed; continuing with software");
                *self = Self::software()?;
                self.decode_inner(annex_b, timestamp_us)
            }
            result => result,
        }
    }

    fn decode_inner(&mut self, annex_b: &[u8], timestamp_us: u64) -> Result<Vec<DecodedFrame>> {
        let sample = make_sample(annex_b, (timestamp_us * 10) as i64, 0)?;
        let mut frames = Vec::new();
        if let Some(asynchronous) = &mut self.asynchronous {
            let mut output = Vec::new();
            asynchronous.submit(&self.transform, &sample, &mut output)?;
            for value in output {
                self.take_output(value, &mut frames)?;
            }
            return Ok(frames);
        }
        // SAFETY: plain COM call with a valid sample.
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            // The decoder wants its output drained first; retry afterwards.
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain(&mut frames)?;
                // SAFETY: as above.
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .map_err(mf("decoder ProcessInput"))?;
            }
            Err(e) => return Err(mf("decoder ProcessInput")(e)),
        }
        self.drain(&mut frames)?;
        Ok(frames)
    }

    fn drain(&mut self, frames: &mut Vec<DecodedFrame>) -> Result<()> {
        loop {
            match process_output_cached(&self.transform, &mut self.output_cache)? {
                Output::NeedMoreInput => return Ok(()),
                value => self.take_output(value, frames)?,
            }
        }
    }

    fn take_output(&mut self, output: Output, frames: &mut Vec<DecodedFrame>) -> Result<()> {
        match output {
            Output::Sample(sample) => {
                let data = sample_bytes(&sample)?;
                let needed = self.stride * self.coded_height as usize * 3 / 2;
                if self.stride == 0 || data.len() < needed {
                    return Err(CodecError::Unavailable(format!(
                        "decoded picture has {} bytes, expected at least {needed}",
                        data.len()
                    )));
                }
                // SAFETY: plain COM call.
                let time = unsafe { sample.GetSampleTime() }.unwrap_or(0);
                frames.push(DecodedFrame {
                    coded_width: self.coded_width,
                    coded_height: self.coded_height,
                    stride: self.stride,
                    data,
                    timestamp_us: (time.max(0) / 10) as u64,
                });
            }
            Output::NeedMoreInput => {}
            Output::StreamChange => {
                self.select_output_type()?;
                if self.asynchronous.is_some() {
                    let output = process_output_cached(&self.transform, &mut self.output_cache)?;
                    self.take_output(output, frames)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod encoder_settings_tests {
    use super::*;

    #[test]
    fn software_decoder_enables_low_latency_and_releases_the_first_picture() {
        let config = EncoderConfig {
            width: 128,
            height: 96,
            fps: 60,
            bitrate: 1_000_000,
        };
        let pair = startup().and_then(|_| {
            H264Encoder::software(config)
                .and_then(|encoder| H264Decoder::software().map(|decoder| (encoder, decoder)))
        });
        let (mut encoder, mut decoder) = match pair {
            Ok(pair) => pair,
            Err(CodecError::Unavailable(reason))
                if std::env::var_os("TSREMOTE_REQUIRE_CODEC").is_none() =>
            {
                println!("skipped: {reason}");
                return;
            }
            Err(error) => panic!("the H.264 codec is required: {error}"),
        };
        let api: ICodecAPI = decoder.transform.cast().unwrap();
        // SAFETY: the live software transform belongs to this test thread.
        let latency = unsafe { api.GetValue(&CODECAPI_AVLowLatencyMode) }.unwrap();
        assert_eq!(u32::try_from(&latency).unwrap(), 1);

        // A static desktop must become visible without waiting for a second
        // input picture (or the next mouse movement) to drain the decoder.
        let picture = vec![128; convert::nv12_len(config.width, config.height)];
        let encoded = encoder.encode(&picture, 123_000, true).unwrap();
        assert_eq!(encoded.len(), 1);
        assert!(encoded[0].keyframe);
        let decoded = decoder
            .decode(&encoded[0].data, encoded[0].timestamp_us)
            .unwrap();
        assert_eq!(decoded.len(), 1, "the first IDR must not remain buffered");
        assert_eq!(decoded[0].timestamp_us, 123_000);
    }

    #[test]
    fn software_encoder_uses_cbr_with_a_small_rate_control_buffer() {
        let config = EncoderConfig {
            width: 640,
            height: 360,
            fps: 60,
            bitrate: 8_000_000,
        };
        let encoder = match startup().and_then(|_| H264Encoder::software(config)) {
            Ok(encoder) => encoder,
            Err(CodecError::Unavailable(reason))
                if std::env::var_os("TSREMOTE_REQUIRE_CODEC").is_none() =>
            {
                println!("skipped: {reason}");
                return;
            }
            Err(error) => panic!("the H.264 codec is required: {error}"),
        };
        let api = encoder.api.as_ref().unwrap();
        // SAFETY: reads scalar properties from this thread's live encoder.
        let rate = unsafe { api.GetValue(&CODECAPI_AVEncCommonRateControlMode) }.unwrap();
        assert_eq!(
            u32::try_from(&rate).unwrap(),
            eAVEncCommonRateControlMode_CBR.0 as u32
        );
        let buffer = unsafe { api.GetValue(&CODECAPI_AVEncCommonBufferSize) }.unwrap();
        assert_eq!(
            u32::try_from(&buffer).unwrap(),
            encoder_buffer_bytes(config)
        );
    }
}
