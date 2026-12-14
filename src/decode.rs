//! JXL decoding and probing via jxl-rs.

use alloc::vec;
use alloc::vec::Vec;
#[cfg(feature = "zencodec")]
use core::num::NonZeroU64;

use zenpixels::{
    AlphaMode, ByteStorageMut, ChannelOrder, Cicp, ColorOrigin, ColorSpace, CustomPrimaries, Gamma,
    HdrMetadata, PixelBuf, PixelFormat, PixelStorage, Primaries, RenderingIntent, SampleLayout,
    SampleType, SignalRange, Transfer,
};

use alloc::string::{String, ToString};

use enough::Stop as _;
use jxl::api::{
    ExtraChannel, GainMapBundle, JxlBitDepth, JxlCodestreamLevel, JxlColorEncoding,
    JxlColorProfile, JxlColorType, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer, JxlPixelFormat,
    ProcessingResult, states::WithImageInfo,
};
use zencodec::{Orientation, OrientationHint, ResourceLimits};

use crate::error::JxlError;

type At<E> = whereat::At<E>;

/// Semantic type of a JXL extra channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum JxlExtraChannelType {
    /// Alpha / transparency channel.
    Alpha,
    /// Depth map.
    Depth,
    /// Spot color (CMYK-style or custom ink).
    SpotColor,
    /// Selection mask for compositing.
    SelectionMask,
    /// Key (black) channel, typically for CMYK.
    Black,
    /// Color filter array (Bayer pattern for raw sensors).
    Cfa,
    /// Thermal / infrared data.
    Thermal,
    /// Optional channel (decoder may ignore).
    Optional,
    /// Unrecognized or reserved channel type.
    Unknown(u32),
}

impl JxlExtraChannelType {
    fn from_jxl(ec: &ExtraChannel) -> Self {
        match ec {
            ExtraChannel::Alpha => Self::Alpha,
            ExtraChannel::Depth => Self::Depth,
            ExtraChannel::SpotColor => Self::SpotColor,
            ExtraChannel::SelectionMask => Self::SelectionMask,
            ExtraChannel::Black => Self::Black,
            ExtraChannel::CFA => Self::Cfa,
            ExtraChannel::Thermal => Self::Thermal,
            ExtraChannel::Optional => Self::Optional,
            ExtraChannel::Unknown => Self::Unknown(15),
            // Reserved variants map to Unknown with their discriminant
            ExtraChannel::Reserved0 => Self::Unknown(7),
            ExtraChannel::Reserved1 => Self::Unknown(8),
            ExtraChannel::Reserved2 => Self::Unknown(9),
            ExtraChannel::Reserved3 => Self::Unknown(10),
            ExtraChannel::Reserved4 => Self::Unknown(11),
            ExtraChannel::Reserved5 => Self::Unknown(12),
            ExtraChannel::Reserved6 => Self::Unknown(13),
            ExtraChannel::Reserved7 => Self::Unknown(14),
        }
    }
}

/// Metadata for a single JXL extra channel.
#[derive(Clone, Debug)]
pub struct JxlExtraChannelInfo {
    /// Semantic type of this channel.
    pub channel_type: JxlExtraChannelType,
    /// Bits per sample for this channel.
    pub bits_per_sample: u8,
    /// Channel name, if the encoder provided one. `None` when unnamed.
    pub name: Option<String>,
    /// Whether alpha is premultiplied (only meaningful for Alpha channels).
    pub alpha_associated: bool,
    /// Dimensional shift (0 = full resolution, 1 = half, 2 = quarter, 3 = eighth).
    pub dim_shift: u8,
}

/// JXL image metadata from probing.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct JxlInfo {
    /// Emitted image width in pixels — the buffer the decoder will produce.
    ///
    /// In the default (orientation-adjusting) decode this is the *display*
    /// width; when orientation adjustment is disabled this equals
    /// [`coded_width`](Self::coded_width). Allocate output buffers against this.
    pub width: u32,
    /// Emitted image height in pixels — see [`width`](Self::width).
    pub height: u32,
    /// Stored (coded) width as written in the codestream, before any
    /// orientation is applied. Unaffected by orientation adjustment; differs
    /// from [`width`](Self::width) for axis-swapping orientations.
    pub coded_width: u32,
    /// Stored (coded) height — see [`coded_width`](Self::coded_width).
    pub coded_height: u32,
    /// Whether the image has an alpha channel.
    pub has_alpha: bool,
    /// Whether the image contains animation.
    pub has_animation: bool,
    /// Bits per sample (e.g. 8, 16, 32).
    pub bit_depth: Option<u8>,
    /// Embedded ICC color profile.
    pub icc_profile: Option<Vec<u8>>,
    /// Residual EXIF orientation (1-8) of the *emitted* pixels — the transform
    /// a caller must still apply to display the image upright. 1 = Normal.
    ///
    /// In the default (orientation-adjusting) decode the stored orientation is
    /// already baked into the pixels, so this is `1` (Identity). When
    /// orientation adjustment is disabled this equals
    /// [`intrinsic_orientation`](Self::intrinsic_orientation).
    pub orientation: u8,
    /// The image's intrinsic (stored) EXIF orientation (1-8) as written in the
    /// codestream, regardless of whether orientation was adjusted during decode.
    ///
    /// Use this to bake the stored orientation later (Preserve mode) or to
    /// re-tag re-encoded output. In the default decode the pixels are already
    /// upright even though this may report a non-Identity value.
    pub intrinsic_orientation: u8,
    /// CICP color description `(color_primaries, transfer_characteristics, matrix_coefficients, full_range)`.
    ///
    /// Derived from JXL's structured color encoding when the image does not use
    /// an ICC profile. `None` for ICC-profiled images or custom color spaces.
    pub cicp: Option<(u8, u8, u8, bool)>,
    /// Whether the image's color encoding is grayscale.
    pub is_gray: bool,
    /// Raw EXIF data from the `Exif` container box (TIFF header offset stripped).
    /// `None` for bare codestreams or files without an `Exif` box.
    pub exif: Option<Vec<u8>>,
    /// Raw XMP data from the `xml ` container box.
    /// `None` for bare codestreams or files without an `xml ` box.
    pub xmp: Option<Vec<u8>>,
    /// Extra channels beyond the color channels (alpha, depth, spot color, etc.).
    pub extra_channels: Vec<JxlExtraChannelInfo>,
    /// Preview image dimensions `(width, height)`, if the file contains a preview frame.
    ///
    /// JXL files can embed a small preview image for quick thumbnailing.
    /// `None` when no preview is present.
    pub preview_size: Option<(u32, u32)>,
    /// Whether the image uses XYB color space transform (VarDCT lossy encoding).
    ///
    /// When `false` (`uses_original_profile` in the spec), the image uses the
    /// modular pathway, which is the lossless encoding mode in JPEG XL.
    /// This is exposed as `!basic_info.uses_original_profile` from jxl-rs.
    pub xyb_encoded: bool,
    /// Peak display luminance the content was mastered for, in nits (cd/m²).
    ///
    /// Default is 255.0 (SDR). Higher values (e.g. 4000, 10000) indicate HDR content.
    /// From the JXL codestream `ToneMapping.intensity_target`.
    pub intensity_target: f32,
    #[cfg_attr(not(feature = "zencodec"), allow(dead_code))]
    pub(crate) hdr: HdrMetadata,
    /// Minimum display luminance in nits. Default is 0.0.
    ///
    /// From the JXL codestream `ToneMapping.min_nits`.
    pub min_nits: f32,
    /// Whether `linear_below` is relative to `intensity_target` (true) or absolute nits (false).
    ///
    /// From the JXL codestream `ToneMapping.relative_to_max_display`.
    pub relative_to_max_display: bool,
    /// Below this value, the transfer function is linear rather than the signaled TF.
    ///
    /// Interpretation depends on `relative_to_max_display`. Default is 0.0.
    /// From the JXL codestream `ToneMapping.linear_below`.
    pub linear_below: f32,
    /// Intrinsic display size `(width, height)`, if different from coded dimensions.
    ///
    /// When present, the image should be rendered at this size rather than
    /// `(width, height)`. `None` when the coded size is the intended display size.
    pub intrinsic_size: Option<(u32, u32)>,
}

impl zencodec::decode::SourceEncodingDetails for JxlInfo {
    fn source_generic_quality(&self) -> Option<f32> {
        // JXL headers don't expose the encoding quality/distance.
        None
    }

    fn is_lossless(&self) -> bool {
        // JXL lossless images use the modular pathway (original color profile,
        // no XYB transform). `!xyb_encoded` is equivalent to
        // `uses_original_profile` in the spec. All lossless JXL images have
        // this flag; VarDCT (lossy) always uses XYB. Modular lossy exists but
        // is extremely rare in practice, so this is the best header-level signal.
        !self.xyb_encoded
    }
}

/// JXL decode output.
#[derive(Debug)]
pub struct JxlDecodeOutput {
    /// Decoded pixel data.
    pub pixels: PixelBuf,
    /// Image metadata.
    pub info: JxlInfo,
    /// HDR gain map bundle from `jhgm` container box (ISO 21496-1).
    ///
    /// Present when the JXL file contains a gain map for HDR/SDR adaptation.
    /// ISO 21496-1 metadata determines whether the base is SDR or HDR.
    pub gain_map: Option<GainMapBundle>,
}

/// Decode limits for JXL operations.
#[derive(Clone, Debug, Default)]
pub struct JxlLimits {
    /// Maximum total pixels (width * height).
    pub max_pixels: Option<u64>,
    /// Maximum memory allocation in bytes.
    pub max_memory_bytes: Option<u64>,
}

impl JxlLimits {
    fn validate(&self, width: u32, height: u32, bytes_per_pixel: u32) -> Result<(), JxlError> {
        if let Some(max_px) = self.max_pixels {
            let pixels = width as u64 * height as u64;
            if pixels > max_px {
                return Err(JxlError::LimitExceeded(
                    "pixel count exceeds limit".into(),
                    zencodec::errors::LimitKind::Pixels,
                ));
            }
        }
        if let Some(max_mem) = self.max_memory_bytes {
            let estimated = width as u64 * height as u64 * bytes_per_pixel as u64;
            if estimated > max_mem {
                return Err(JxlError::LimitExceeded(
                    "estimated memory exceeds limit".into(),
                    zencodec::errors::LimitKind::Memory,
                ));
            }
        }
        Ok(())
    }
}

use jxl::api::{JxlPrimaries, JxlTransferFunction, JxlWhitePoint};

pub(crate) fn map_err(e: jxl::api::Error) -> JxlError {
    // Surface a policy rejection as a dedicated variant so callers can match on
    // it without string-matching the decoder error. The decoder raises this when
    // `reject_progressive` is set and a progressive frame header is seen.
    if matches!(e, jxl::api::Error::ProgressiveRejected) {
        return JxlError::ProgressiveRejected;
    }
    if let Some(reason) = e.stop_reason() {
        return JxlError::Cancelled(reason);
    }
    JxlError::Decode(e)
}

struct SharedCms(alloc::sync::Arc<dyn jxl::api::JxlCms + Sync>);

impl jxl::api::JxlCms for SharedCms {
    fn initialize_transforms(
        &self,
        n: usize,
        max_pixels_per_transform: usize,
        input: JxlColorProfile,
        output: JxlColorProfile,
        intensity_target: f32,
    ) -> jxl::api::Result<(
        usize,
        Vec<alloc::boxed::Box<dyn jxl::api::JxlCmsTransformer + Send + Sync>>,
    )> {
        self.0
            .initialize_transforms(n, max_pixels_per_transform, input, output, intensity_target)
    }
}

/// Color-management backend choice for coalesced decode operations.
///
/// Raw uncoalesced layer decoding (`collection/layers.rs`) intentionally leaves
/// `options.cms = None` per the native decoder's uncoalesced contract.
#[derive(Clone, Default)]
pub(crate) enum CmsProvider {
    /// Use the bundled pure-Rust Little CMS (`Lcms`) backend when the `cms`
    /// feature is enabled, or no CMS when disabled.
    #[default]
    Default,
    /// Explicitly disable CMS transforms.
    #[cfg_attr(not(feature = "zencodec"), allow(dead_code))]
    Disabled,
    /// Caller-supplied shared CMS backend.
    #[cfg_attr(not(feature = "zencodec"), allow(dead_code))]
    Custom(alloc::sync::Arc<dyn jxl::api::JxlCms + Sync>),
}

impl core::fmt::Debug for CmsProvider {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Default => f.write_str(if cfg!(feature = "cms") {
                "CmsProvider::Default(Lcms)"
            } else {
                "CmsProvider::Default(None)"
            }),
            Self::Disabled => f.write_str("CmsProvider::Disabled"),
            Self::Custom(_) => f.write_str("CmsProvider::Custom(..)"),
        }
    }
}

impl CmsProvider {
    pub(crate) fn apply(&self, options: &mut JxlDecoderOptions) {
        options.set_cms(match self {
            #[cfg(feature = "cms")]
            Self::Default => Some(alloc::boxed::Box::new(jxl::api::Lcms::new())),
            #[cfg(not(feature = "cms"))]
            Self::Default => None,
            Self::Disabled => None,
            Self::Custom(cms) => Some(alloc::boxed::Box::new(SharedCms(alloc::sync::Arc::clone(
                cms,
            )))),
        });
    }

    pub(crate) fn has_cms(&self) -> bool {
        match self {
            Self::Default => cfg!(feature = "cms"),
            Self::Disabled => false,
            Self::Custom(_) => true,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CodestreamAdmission {
    Still(JxlCodestreamLevel),
    #[cfg(feature = "zencodec")]
    Animation(Option<NonZeroU64>),
}

impl CodestreamAdmission {
    fn level(self) -> JxlCodestreamLevel {
        match self {
            Self::Still(level) => level,
            #[cfg(feature = "zencodec")]
            Self::Animation(Some(_)) => JxlCodestreamLevel::Level10,
            #[cfg(feature = "zencodec")]
            Self::Animation(None) => JxlCodestreamLevel::Level5,
        }
    }

    fn is_animation(self) -> bool {
        match self {
            Self::Still(_) => false,
            #[cfg(feature = "zencodec")]
            Self::Animation(_) => true,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct HeaderAdmission<'a> {
    pub(crate) mode: CodestreamAdmission,
    pub(crate) limits: Option<&'a ResourceLimits>,
    pub(crate) orientation: OrientationHint,
}

/// Resolve the transform from the stored canvas to the requested output.
pub(crate) fn still_output_orientation(hint: OrientationHint, intrinsic: u8) -> Orientation {
    let intrinsic = Orientation::from_exif(intrinsic).unwrap_or_default();
    match hint {
        OrientationHint::Preserve => Orientation::Identity,
        OrientationHint::Correct => intrinsic,
        OrientationHint::ExactTransform(transform) => transform,
        OrientationHint::CorrectAndTransform(transform) => intrinsic.then(transform),
        _ => Orientation::Identity,
    }
}

impl HeaderAdmission<'_> {
    #[cfg(all(test, feature = "zencodec"))]
    pub(crate) fn configure(
        self,
        options: &mut JxlDecoderOptions,
        input_len: usize,
    ) -> Result<(), At<JxlError>> {
        self.configure_stream(options, Some(input_len as u64), None)
    }

    pub(crate) fn configure_stream(
        self,
        options: &mut JxlDecoderOptions,
        known_input_len: Option<u64>,
        step_stop: Option<&dyn enough::Stop>,
    ) -> Result<(), At<JxlError>> {
        let lim = options.limits_mut();
        lim.set_max_codestream_level(self.mode.level());
        #[cfg(feature = "zencodec")]
        if let CodestreamAdmission::Animation(Some(headers)) = self.mode {
            let headers = headers.get();
            lim.set_max_frame_headers(Some(
                lim.max_frame_headers().unwrap_or(headers).min(headers),
            ));
        }
        if lim.max_codestream_level() == JxlCodestreamLevel::Level10 {
            let max_pixels = 1 << 28;
            lim.set_max_pixels(Some(lim.max_pixels().unwrap_or(max_pixels).min(max_pixels)));
            lim.set_max_extra_channels(Some(lim.max_extra_channels().unwrap_or(4).min(4)));
            let max_icc = 1 << 22;
            lim.set_max_icc_size(Some(lim.max_icc_size().unwrap_or(max_icc).min(max_icc)));
        }
        if let Some(limits) = self.limits {
            if let Some(len) = known_input_len {
                limits.check_input_size(len).map_err(limit_error)?;
            }
            if let Some(max) = limits.max_pixels {
                let max = usize::try_from(max).unwrap_or(usize::MAX);
                lim.set_max_pixels(Some(lim.max_pixels().unwrap_or(max).min(max)));
            }
            if let Some(max) = limits.max_memory_bytes {
                lim.set_max_memory_bytes(Some(lim.max_memory_bytes().unwrap_or(max).min(max)));
            }
        }
        options
            .pulse()
            .check()
            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
        if let Some(stop) = step_stop {
            stop.check()
                .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
        }
        Ok(())
    }

    pub(crate) fn check_geometry(self, info: &jxl::api::JxlBasicInfo) -> Result<(), At<JxlError>> {
        // At WithImageInfo the native decoder has parsed headers and ICC. It
        // has yet to read the preview or first frame and allocate image planes.
        let hard = ResourceLimits::none()
            .with_max_width(1 << 18)
            .with_max_height(1 << 18);
        let output = still_output_orientation(self.orientation, info.intrinsic_orientation as u8);
        // The caller's canvas limits describe the returned raster, even if the
        // native decoder must work in stored order to register a gain map.
        // Preview limits still describe the separately stored preview.
        for (size, orientation) in [
            (Some(info.coded_size), output),
            (info.preview_size, Orientation::Identity),
        ] {
            let Some((width, height)) = size else {
                continue;
            };
            let width = dim_to_u32(width, "width").map_err(|e| whereat::at!(e))?;
            let height = dim_to_u32(height, "height").map_err(|e| whereat::at!(e))?;
            hard.check_dimensions(width, height).map_err(limit_error)?;
            if let Some(limits) = self.limits {
                let (width, height) = orientation.output_dimensions(width, height);
                limits
                    .check_dimensions(width, height)
                    .map_err(limit_error)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn limit_error(error: zencodec::LimitExceeded) -> At<JxlError> {
    whereat::at!(JxlError::LimitExceeded(error.to_string(), error.kind()))
}

fn read_native_header_with_stop(
    input: &mut &[u8],
    options: JxlDecoderOptions,
    step_stop: Option<&dyn enough::Stop>,
) -> Result<JxlDecoder<WithImageInfo>, At<JxlError>> {
    let decoder = JxlDecoder::new(options);
    let result = match step_stop {
        Some(stop) => decoder.process_with_pulse(input, &jxl::api::StopOnly::borrowed(stop)),
        None => decoder.process(input),
    }
    .map_err(|error| error.map_error(map_err))?;
    match result {
        ProcessingResult::Complete { result } => Ok(result),
        ProcessingResult::NeedsMoreInput { .. } => Err(whereat::at!(JxlError::UnexpectedEof(
            "JXL: insufficient data for header".into(),
        ))),
    }
}

#[cfg(test)]
fn read_native_header(
    input: &mut &[u8],
    options: JxlDecoderOptions,
) -> Result<JxlDecoder<WithImageInfo>, At<JxlError>> {
    read_native_header_with_stop(input, options, None)
}

pub(crate) fn read_header(
    input: &mut &[u8],
    make_options: impl Fn() -> JxlDecoderOptions,
    admission: Option<HeaderAdmission<'_>>,
) -> Result<JxlDecoder<WithImageInfo>, At<JxlError>> {
    read_header_with_stop(input, make_options, admission, None)
}

pub(crate) fn read_header_with_stop(
    input: &mut &[u8],
    make_options: impl Fn() -> JxlDecoderOptions,
    admission: Option<HeaderAdmission<'_>>,
    step_stop: Option<&dyn enough::Stop>,
) -> Result<JxlDecoder<WithImageInfo>, At<JxlError>> {
    let mut options = make_options();
    let Some(rule) = admission else {
        return read_native_header_with_stop(input, options, step_stop);
    };
    rule.configure_stream(&mut options, Some(input.len() as u64), step_stop)?;
    let stop = options.pulse().clone();
    let decoder = if rule.mode.level() == JxlCodestreamLevel::Level10 {
        let original = *input;
        let max_frame_headers = options.limits().max_frame_headers();
        let decoder = read_native_header_with_stop(input, options, step_stop)?;
        if decoder.basic_info().animation.is_some() != rule.mode.is_animation() {
            drop(decoder);
            *input = original;
            let mut strict = make_options();
            // Both attempts stop at image-info, before parsing any frame header.
            // Keep the handle's effective header ceiling when tightening conformance.
            strict.limits_mut().set_max_frame_headers(max_frame_headers);
            HeaderAdmission {
                mode: CodestreamAdmission::Still(JxlCodestreamLevel::Level5),
                ..rule
            }
            .configure_stream(&mut strict, Some(input.len() as u64), step_stop)?;
            read_native_header_with_stop(input, strict, step_stop)?
        } else {
            decoder
        }
    } else {
        read_native_header_with_stop(input, options, step_stop)?
    };
    stop.check()
        .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
    if let Some(step) = step_stop {
        step.check()
            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
    }
    rule.check_geometry(decoder.basic_info())?;
    Ok(decoder)
}

/// Convert a header-reported dimension (`usize`) to `u32` with a checked cast.
///
/// JXL dimensions max out at 2^30 per spec, so a header value that does not
/// fit in `u32` is malformed input — the value came from decoding the
/// bitstream, not from a caller-supplied parameter, so a failure here is
/// image-bytes-origin ([`JxlError::MalformedImage`], not
/// [`JxlError::InvalidInput`]). On 32-bit targets the conversion is always a
/// no-op; on 64-bit targets it catches header forgeries.
pub(crate) fn dim_to_u32(value: usize, label: &'static str) -> Result<u32, JxlError> {
    u32::try_from(value).map_err(|_| {
        JxlError::MalformedImage(alloc::format!("JXL: {label} dimension {value} exceeds u32"))
    })
}

/// Compute a `usize` buffer size as `width * channels * bytes_per_sample * height`
/// using checked multiplication, returning an `OutOfMemory` error on overflow
/// (a size computation overflowing is not a caller-configured limit).
///
/// Used in the decoder to size the per-frame pixel buffer; a wraparound here
/// would silently allocate a too-small buffer.
pub(crate) fn checked_buf_size(
    width: usize,
    height: usize,
    channels: usize,
    bytes_per_sample: usize,
) -> Result<(usize, usize), JxlError> {
    let bytes_per_row = width
        .checked_mul(channels)
        .and_then(|v| v.checked_mul(bytes_per_sample))
        .ok_or_else(|| JxlError::OutOfMemory("bytes_per_row overflow".into()))?;
    let buf_size = bytes_per_row
        .checked_mul(height)
        .ok_or_else(|| JxlError::OutOfMemory("frame buffer size overflow".into()))?;
    Ok((bytes_per_row, buf_size))
}

/// Extract ICC profile and CICP from JXL color profile.
#[allow(clippy::type_complexity)]
pub(crate) fn extract_color_info(
    profile: &JxlColorProfile,
) -> (Option<Vec<u8>>, Option<(u8, u8, u8, bool)>) {
    match profile {
        JxlColorProfile::Icc(icc_bytes) => (Some(icc_bytes.clone()), None),
        JxlColorProfile::Simple(encoding) => {
            let cicp = jxl_encoding_to_cicp(encoding);
            // Try to synthesize an ICC profile from the structured encoding
            let icc = profile.try_as_icc().map(|cow| cow.into_owned());
            (icc, cicp)
        }
    }
}

/// Map JXL structured color encoding to CICP code points.
fn jxl_encoding_to_cicp(encoding: &JxlColorEncoding) -> Option<(u8, u8, u8, bool)> {
    match encoding {
        JxlColorEncoding::RgbColorSpace {
            primaries,
            transfer_function,
            white_point,
            ..
        } => {
            let cp = match (primaries, white_point) {
                (JxlPrimaries::SRGB, JxlWhitePoint::D65) => 1,
                (JxlPrimaries::BT2100, JxlWhitePoint::D65) => 9,
                (JxlPrimaries::P3, JxlWhitePoint::DCI) => 11,
                (JxlPrimaries::P3, JxlWhitePoint::D65) => 12,
                _ => return None,
            };
            let tc = transfer_to_cicp(transfer_function)?;
            // JXL is always full range RGB, matrix = Identity (0)
            Some((cp, tc, 0, true))
        }
        JxlColorEncoding::GrayscaleColorSpace {
            transfer_function, ..
        } => {
            let tc = transfer_to_cicp(transfer_function)?;
            // Grayscale: BT.709 primaries, Identity matrix
            Some((1, tc, 0, true))
        }
        JxlColorEncoding::XYB { .. } => None,
    }
}

fn transfer_to_cicp(tf: &JxlTransferFunction) -> Option<u8> {
    Some(match tf {
        JxlTransferFunction::BT709 => 1,
        JxlTransferFunction::SRGB => 13,
        JxlTransferFunction::Linear => 8,
        JxlTransferFunction::PQ => 16,
        JxlTransferFunction::HLG => 18,
        JxlTransferFunction::DCI => 17,
        JxlTransferFunction::Gamma(_) => return None,
    })
}

/// Returns true if CICP indicates HDR transfer (PQ/HLG) or wide gamut primaries
/// (BT.2020/P3). These signals mean values outside [0, 1] may be intentional.
pub(crate) fn is_hdr_or_wide_gamut(cicp: Option<(u8, u8, u8, bool)>) -> bool {
    let Some((cp, tc, _, _)) = cicp else {
        return false;
    };
    // PQ = 16, HLG = 18
    let hdr_transfer = matches!(tc, 16 | 18);
    // BT.2020 = 9, P3 = 11 | 12
    let wide_gamut = matches!(cp, 9 | 11 | 12);
    hdr_transfer || wide_gamut
}

/// Clamp all f32 values in a tightly packed byte buffer to [0.0, 1.0].
pub(crate) fn clamp_f32_buf(buf: &mut [u8]) {
    for chunk in buf.as_chunks_mut::<4>().0.iter_mut() {
        let v = f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let clamped = v.clamp(0.0, 1.0);
        if v != clamped {
            chunk.copy_from_slice(&clamped.to_ne_bytes());
        }
    }
}

/// Clamp active f32 samples in a strided output buffer to [0.0, 1.0] without
/// touching inter-row padding bytes.
#[cfg_attr(not(feature = "zencodec"), allow(dead_code))]
pub(crate) fn clamp_f32_strided(
    buf: &mut [u8],
    height: usize,
    bytes_per_row: usize,
    stride: usize,
) {
    if height == 0 || bytes_per_row == 0 {
        return;
    }
    if stride == bytes_per_row {
        clamp_f32_buf(&mut buf[..height * bytes_per_row]);
        return;
    }
    for y in 0..height {
        let start = y * stride;
        clamp_f32_buf(&mut buf[start..start + bytes_per_row]);
    }
}

/// Returns true if a caller-owned single-slab strided byte slice satisfies all
/// alignment, bounds, and stride invariants required by
/// [`JxlOutputBuffer::new_with_stride`].
#[cfg_attr(not(feature = "zencodec"), allow(dead_code))]
pub(crate) fn direct_output_buffer_compatible(
    slab: &[u8],
    stride: usize,
    height: usize,
    bytes_per_row: usize,
    sample: SampleType,
) -> bool {
    if height == 0 {
        return true;
    }
    if bytes_per_row == 0 || stride < bytes_per_row {
        return false;
    }
    let Some(required_len) = stride
        .checked_mul(height - 1)
        .and_then(|v| v.checked_add(bytes_per_row))
    else {
        return false;
    };
    if required_len > isize::MAX as usize || slab.len() < required_len {
        return false;
    }
    let align = sample.min_alignment();
    (slab.as_ptr() as usize).is_multiple_of(align)
        && bytes_per_row.is_multiple_of(align)
        && (height <= 1 || stride.is_multiple_of(align))
}

/// Check if a JXL color profile indicates grayscale.
pub(crate) fn profile_is_grayscale(profile: &JxlColorProfile) -> bool {
    matches!(
        profile,
        JxlColorProfile::Simple(JxlColorEncoding::GrayscaleColorSpace { .. })
    )
}

/// Chosen output format for the JXL decoder.
#[derive(Clone, Debug)]
pub(crate) struct ChosenFormat {
    /// The JXL pixel format to request from the decoder.
    pub(crate) pixel_format: JxlPixelFormat,
    /// The color type we requested (for buffer interpretation).
    pub(crate) color_type: JxlColorType,
    /// The channel type we're decoding into.
    pub(crate) channel_type: SampleType,
}

/// Choose the output pixel format based on the image's native properties and
/// the caller's preference list, additionally admitting explicit
/// [`ChannelOrder::CmykInverted`] requests when the source carries native
/// non-XYB CMYK channels with a Black extra channel and a CMS-capable decoder
/// can preserve the embedded CMYK ICC profile.
pub(crate) fn choose_pixel_format_with_cmyk(
    bit_depth: &JxlBitDepth,
    has_alpha: bool,
    is_gray: bool,
    num_extra: usize,
    preferred: &[PixelFormat],
    can_output_cmyk: bool,
) -> ChosenFormat {
    let is_float = matches!(bit_depth, JxlBitDepth::Float { .. });
    let bps = bit_depth.bits_per_sample();

    // Determine native channel type (what we can produce losslessly)
    let native_channel_type = if is_float || bps > 16 {
        SampleType::F32
    } else if bps > 8 {
        SampleType::U16
    } else {
        SampleType::U8
    };

    // Determine native channel layout
    let native_layout = match (is_gray, has_alpha) {
        (true, false) => ChannelOrder::Gray,
        (true, true) => ChannelOrder::GrayAlpha,
        (false, false) => ChannelOrder::Rgb,
        (false, true) => ChannelOrder::Rgba,
    };

    // If preferred list is non-empty, find the first we can produce losslessly.
    // "Losslessly" means: we don't drop precision (channel_type >= native)
    // and we don't discard channels the caller wants.
    if !preferred.is_empty() {
        for desc in preferred {
            // Can we produce this channel type without precision loss?
            if !desc.layout().packing().is_full() {
                continue;
            }
            let ct = desc.layout().sample();
            if !can_produce_losslessly(native_channel_type, ct) {
                continue;
            }
            let order = desc.layout().order();
            if order == ChannelOrder::CmykInverted {
                if can_output_cmyk {
                    return build_chosen(ct, order, has_alpha, num_extra);
                }
                continue;
            }
            // Can we produce this layout from the native data?
            if !layout_compatible(native_layout, order) {
                continue;
            }
            // Only allow grayscale output when the source is actually grayscale.
            // XYB-encoded JXL files have 3 color channels internally even if
            // the color profile says "gray", and jxl-rs rejects grayscale output
            // for 3-channel images.
            if (order == ChannelOrder::Gray || order == ChannelOrder::GrayAlpha) && !is_gray {
                continue;
            }
            return build_chosen(ct, order, has_alpha, num_extra);
        }
    }

    // Default: native precision, but always use RGB/RGBA layout.
    // JXL's XYB encoding uses 3 color channels internally regardless of whether
    // the source was grayscale, and jxl-rs rejects grayscale output for 3-channel
    // images. Only use grayscale when both the profile says gray AND the caller
    // explicitly requests it (handled above).
    let default_layout = if is_gray {
        if has_alpha {
            ChannelOrder::GrayAlpha
        } else {
            ChannelOrder::Gray
        }
    } else if has_alpha {
        ChannelOrder::Rgba
    } else {
        ChannelOrder::Rgb
    };
    build_chosen(native_channel_type, default_layout, has_alpha, num_extra)
}

/// Returns true if we can produce `target` type from `native` without lossy conversion.
fn can_produce_losslessly(native: SampleType, target: SampleType) -> bool {
    match native {
        SampleType::U8 => matches!(target, SampleType::U8 | SampleType::U16 | SampleType::F32),
        SampleType::U16 => matches!(target, SampleType::U16 | SampleType::F32),
        SampleType::F32 => matches!(target, SampleType::F32),
        _ => false,
    }
}

/// Returns true if we can produce `target` layout from `native` layout.
///
/// Supported conversions:
/// - Same layout (trivial)
/// - RGB → Gray (luminance extraction — NOT lossless but the decoder handles it internally)
/// - Gray → RGB (replicate channels — lossless)
/// - RGB ↔ RGBA (add/drop alpha)
/// - RGB → BGRA / BGR variant (channel reorder — lossless)
/// - Gray ↔ GrayAlpha (add/drop alpha)
fn layout_compatible(native: ChannelOrder, target: ChannelOrder) -> bool {
    // The JXL decoder's set_pixel_format handles all color type conversions,
    // so we're quite flexible here. We just need to avoid conversions that
    // are clearly lossy in a way the caller wouldn't expect.
    match (native, target) {
        // Same layout always works
        (a, b) if a == b => true,
        // Adding/removing alpha is fine (decoder handles it)
        (ChannelOrder::Rgb, ChannelOrder::Rgba | ChannelOrder::Bgra) => true,
        (ChannelOrder::Rgba, ChannelOrder::Rgb | ChannelOrder::Bgra) => true,
        (ChannelOrder::Gray, ChannelOrder::GrayAlpha) => true,
        (ChannelOrder::GrayAlpha, ChannelOrder::Gray) => true,
        // Gray → RGB (replicate — lossless)
        (
            ChannelOrder::Gray | ChannelOrder::GrayAlpha,
            ChannelOrder::Rgb | ChannelOrder::Rgba | ChannelOrder::Bgra,
        ) => true,
        // RGB → Gray (luminance — conceptually lossy, but decoder does it correctly)
        (ChannelOrder::Rgb | ChannelOrder::Rgba, ChannelOrder::Gray | ChannelOrder::GrayAlpha) => {
            true
        }
        _ => false,
    }
}

fn build_chosen(
    channel_type: SampleType,
    layout: ChannelOrder,
    has_alpha: bool,
    num_extra: usize,
) -> ChosenFormat {
    let color_type = match layout {
        ChannelOrder::Gray => JxlColorType::Grayscale,
        ChannelOrder::GrayAlpha => JxlColorType::GrayscaleAlpha,
        ChannelOrder::Rgb => JxlColorType::Rgb,
        ChannelOrder::Rgba => JxlColorType::Rgba,
        ChannelOrder::Bgra => JxlColorType::Bgra,
        ChannelOrder::CmykInverted => JxlColorType::Cmyk,
        _ => JxlColorType::Rgba, // fallback for unknown layouts
    };

    let data_format = match channel_type {
        SampleType::U8 => jxl::api::JxlDataFormat::U8 { bit_depth: 8 },
        SampleType::U16 => jxl::api::JxlDataFormat::U16 {
            endianness: jxl::api::Endianness::native(),
            bit_depth: 16,
        },
        SampleType::F32 => jxl::api::JxlDataFormat::F32 {
            endianness: jxl::api::Endianness::native(),
        },
        _ => jxl::api::JxlDataFormat::U8 { bit_depth: 8 },
    };

    // extra_channel_format must have exactly num_extra entries (matching
    // frame_header.num_extra_channels). When the color output already
    // includes alpha (RGBA/BGRA/GrayscaleAlpha), the alpha extra channel
    // is consumed by the color output — set its entry to None.
    // Non-alpha extra channels (depth, spot color, etc.) also get None
    // since we don't need separate buffers for them.
    let color_includes_alpha = has_alpha
        && matches!(
            color_type,
            JxlColorType::Rgba | JxlColorType::Bgra | JxlColorType::GrayscaleAlpha
        );

    let extra_channel_format = if color_includes_alpha || num_extra == 0 {
        // Alpha is part of the color output; all extra channels get None
        vec![None; num_extra]
    } else {
        // No alpha in color output; provide format for extra channels that
        // the caller might want (e.g. if we later support separate extra
        // channel output). For now, use None to skip them.
        vec![None; num_extra]
    };

    let pixel_format = JxlPixelFormat {
        color_type,
        color_data_format: Some(data_format),
        extra_channel_format,
    };

    ChosenFormat {
        pixel_format,
        color_type,
        channel_type,
    }
}

/// Convert jxl-rs extra channel info to our public type.
pub(crate) fn convert_extra_channels(
    channels: &[jxl::api::JxlExtraChannel],
) -> Vec<JxlExtraChannelInfo> {
    channels
        .iter()
        .map(|ec| JxlExtraChannelInfo {
            channel_type: JxlExtraChannelType::from_jxl(&ec.ec_type),
            bits_per_sample: ec.bits_per_sample as u8,
            name: if ec.name.is_empty() {
                None
            } else {
                Some(ec.name.clone())
            },
            alpha_associated: ec.alpha_associated,
            dim_shift: ec.dim_shift as u8,
        })
        .collect()
}

/// Parsed header facts and selected output format shared across one-shot,
/// push-sink, and native incremental decodes.
#[derive(Clone, Debug)]
pub(crate) struct DecodedHeaderMeta {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) coded_width: u32,
    pub(crate) coded_height: u32,
    pub(crate) has_alpha: bool,
    pub(crate) has_animation: bool,
    pub(crate) bit_depth_u8: u8,
    pub(crate) orientation: u8,
    pub(crate) intrinsic_orientation: u8,
    pub(crate) icc_profile: Option<Vec<u8>>,
    pub(crate) cicp: Option<(u8, u8, u8, bool)>,
    pub(crate) is_gray: bool,
    pub(crate) extra_channels: Vec<JxlExtraChannelInfo>,
    pub(crate) preview_size: Option<(u32, u32)>,
    pub(crate) xyb_encoded: bool,
    pub(crate) intensity_target: f32,
    pub(crate) min_nits: f32,
    pub(crate) relative_to_max_display: bool,
    pub(crate) linear_below: f32,
    pub(crate) intrinsic_size: Option<(u32, u32)>,
    pub(crate) chosen: ChosenFormat,
    pub(crate) bytes_per_row: usize,
    pub(crate) buf_size: usize,
    pub(crate) spec: PixelFormat,
    pub(crate) origin: ColorOrigin,
}

impl DecodedHeaderMeta {
    /// Whether f32 output should be clamped to `[0.0, 1.0]` for SDR BT.709 content.
    pub(crate) fn should_clamp_f32(&self, hdr: &HdrMetadata) -> bool {
        self.chosen.channel_type == SampleType::F32
            && hdr.content_light_level.is_none()
            && hdr.mastering.is_none()
            && self.cicp.is_some()
            && !is_hdr_or_wide_gamut(self.cicp)
    }

    /// Build a [`JxlInfo`] from the parsed header facts and resolved container metadata.
    #[cfg(feature = "zencodec")]
    pub(crate) fn to_jxl_info(
        &self,
        hdr: HdrMetadata,
        exif: Option<Vec<u8>>,
        xmp: Option<Vec<u8>>,
    ) -> JxlInfo {
        JxlInfo {
            width: self.width,
            height: self.height,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            has_alpha: self.has_alpha,
            has_animation: self.has_animation,
            bit_depth: Some(self.bit_depth_u8),
            icc_profile: self.icc_profile.clone(),
            orientation: self.orientation,
            intrinsic_orientation: self.intrinsic_orientation,
            cicp: self.cicp,
            is_gray: self.is_gray,
            exif,
            xmp,
            extra_channels: self.extra_channels.clone(),
            preview_size: self.preview_size,
            xyb_encoded: self.xyb_encoded,
            intensity_target: self.intensity_target,
            hdr,
            min_nits: self.min_nits,
            relative_to_max_display: self.relative_to_max_display,
            linear_below: self.linear_below,
            intrinsic_size: self.intrinsic_size,
        }
    }

    /// Consume into a [`JxlInfo`] without cloning owned metadata vectors.
    pub(crate) fn into_jxl_info(
        self,
        hdr: HdrMetadata,
        exif: Option<Vec<u8>>,
        xmp: Option<Vec<u8>>,
    ) -> JxlInfo {
        JxlInfo {
            width: self.width,
            height: self.height,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            has_alpha: self.has_alpha,
            has_animation: self.has_animation,
            bit_depth: Some(self.bit_depth_u8),
            icc_profile: self.icc_profile,
            orientation: self.orientation,
            intrinsic_orientation: self.intrinsic_orientation,
            cicp: self.cicp,
            is_gray: self.is_gray,
            exif,
            xmp,
            extra_channels: self.extra_channels,
            preview_size: self.preview_size,
            xyb_encoded: self.xyb_encoded,
            intensity_target: self.intensity_target,
            hdr,
            min_nits: self.min_nits,
            relative_to_max_display: self.relative_to_max_display,
            linear_below: self.linear_below,
            intrinsic_size: self.intrinsic_size,
        }
    }
}

fn can_output_native_cmyk(
    info: &jxl::api::JxlBasicInfo,
    embedded: &JxlColorProfile,
    has_cms: bool,
) -> bool {
    has_cms
        && info.uses_original_profile
        && embedded.is_cmyk()
        && info
            .extra_channels
            .iter()
            .any(|ec| matches!(ec.ec_type, ExtraChannel::Black))
}

fn build_header_meta(
    info: &jxl::api::JxlBasicInfo,
    embedded: &JxlColorProfile,
    output_profile: &JxlColorProfile,
    chosen: ChosenFormat,
    limits: Option<&JxlLimits>,
    compute_buffer_layout: bool,
) -> Result<DecodedHeaderMeta, At<JxlError>> {
    let (width, height) = info.size;
    let (coded_width, coded_height) = info.coded_size;
    let has_alpha = info
        .extra_channels
        .iter()
        .any(|ec| matches!(ec.ec_type, ExtraChannel::Alpha));
    let has_animation = info.animation.is_some();
    let bit_depth_u8 = info.bit_depth.bits_per_sample() as u8;
    let orientation = info.orientation as u8;
    let intrinsic_orientation = info.intrinsic_orientation as u8;
    let is_gray = profile_is_grayscale(embedded);
    let (icc_profile, cicp) = extract_color_info(embedded);
    let xyb_encoded = !info.uses_original_profile;
    let extra_channels = convert_extra_channels(&info.extra_channels);
    let preview_size = info.preview_size.map(|(w, h)| (w as u32, h as u32));
    let intrinsic_size = info.intrinsic_size.map(|(w, h)| (w as u32, h as u32));
    let intensity_target = info.tone_mapping.intensity_target;
    let min_nits = info.tone_mapping.min_nits;
    let relative_to_max_display = info.tone_mapping.relative_to_max_display;
    let linear_below = info.tone_mapping.linear_below;

    let channels = chosen.color_type.samples_per_pixel();
    let bytes_per_sample = match chosen.channel_type {
        SampleType::U8 => 1,
        SampleType::U16 => 2,
        SampleType::F32 => 4,
        _ => 1,
    };

    let width_u32 = dim_to_u32(width, "width").map_err(|e| whereat::at!(e))?;
    let height_u32 = dim_to_u32(height, "height").map_err(|e| whereat::at!(e))?;
    let coded_width_u32 = dim_to_u32(coded_width, "coded width").map_err(|e| whereat::at!(e))?;
    let coded_height_u32 = dim_to_u32(coded_height, "coded height").map_err(|e| whereat::at!(e))?;

    if let Some(lim) = limits {
        let bpp = (channels * bytes_per_sample) as u32;
        lim.validate(width_u32, height_u32, bpp)
            .map_err(|e| whereat::at!(e))?;
    }
    let (bytes_per_row, buf_size) = if compute_buffer_layout {
        checked_buf_size(width, height, channels, bytes_per_sample).map_err(|e| whereat::at!(e))?
    } else {
        (0, 0)
    };

    let alpha = output_alpha(info);
    let origin = color_origin(embedded, cicp);
    let spec = chosen.image_spec(output_profile, alpha);

    Ok(DecodedHeaderMeta {
        width: width_u32,
        height: height_u32,
        coded_width: coded_width_u32,
        coded_height: coded_height_u32,
        has_alpha,
        has_animation,
        bit_depth_u8,
        orientation,
        intrinsic_orientation,
        icc_profile,
        cicp,
        is_gray,
        extra_channels,
        preview_size,
        xyb_encoded,
        intensity_target,
        min_nits,
        relative_to_max_display,
        linear_below,
        intrinsic_size,
        chosen,
        bytes_per_row,
        buf_size,
        spec,
        origin,
    })
}

/// Configure output pixel format and color profile on a typed decoder in
/// `WithImageInfo`, returning validated header facts.
pub(crate) fn configure_decoder_header(
    decoder: &mut JxlDecoder<WithImageInfo>,
    preferred: &[PixelFormat],
    limits: Option<&JxlLimits>,
    has_cms: bool,
    compute_buffer_layout: bool,
) -> Result<DecodedHeaderMeta, At<JxlError>> {
    let info = decoder.basic_info().clone();
    let embedded = decoder.embedded_color_profile().clone();
    let has_alpha = info
        .extra_channels
        .iter()
        .any(|ec| matches!(ec.ec_type, ExtraChannel::Alpha));
    let is_gray = profile_is_grayscale(&embedded);
    let chosen = choose_pixel_format_with_cmyk(
        &info.bit_depth,
        has_alpha,
        is_gray,
        info.extra_channels.len(),
        preferred,
        can_output_native_cmyk(&info, &embedded, has_cms),
    );
    decoder.set_pixel_format(chosen.pixel_format.clone());
    if chosen.color_type == JxlColorType::Cmyk {
        decoder
            .set_output_color_profile(embedded.clone())
            .map_err(|e| e.map_error(map_err))?;
    }
    let output_profile = decoder.output_color_profile().clone();
    build_header_meta(
        &info,
        &embedded,
        &output_profile,
        chosen,
        limits,
        compute_buffer_layout,
    )
}

/// Configure output pixel format and color profile on a low-level
/// [`jxl::api::low_level::JxlDecoderInner`] once its image info is ready.
#[cfg_attr(not(feature = "zencodec"), allow(dead_code))]
pub(crate) fn configure_inner_header(
    decoder: &mut jxl::api::low_level::JxlDecoderInner,
    preferred: &[PixelFormat],
    limits: Option<&JxlLimits>,
    has_cms: bool,
) -> Result<DecodedHeaderMeta, At<JxlError>> {
    let info = decoder
        .basic_info()
        .ok_or_else(|| whereat::at!(JxlError::InvalidState("missing JXL image info".into())))?
        .clone();
    let embedded = decoder
        .embedded_color_profile()
        .ok_or_else(|| {
            whereat::at!(JxlError::InvalidState(
                "missing JXL embedded color profile".into()
            ))
        })?
        .clone();
    let has_alpha = info
        .extra_channels
        .iter()
        .any(|ec| matches!(ec.ec_type, ExtraChannel::Alpha));
    let is_gray = profile_is_grayscale(&embedded);
    let chosen = choose_pixel_format_with_cmyk(
        &info.bit_depth,
        has_alpha,
        is_gray,
        info.extra_channels.len(),
        preferred,
        can_output_native_cmyk(&info, &embedded, has_cms),
    );
    decoder.set_pixel_format(chosen.pixel_format.clone());
    if chosen.color_type == JxlColorType::Cmyk {
        decoder
            .set_output_color_profile(embedded.clone())
            .map_err(|e| e.map_error(map_err))?;
    }
    let output_profile = decoder
        .output_color_profile()
        .ok_or_else(|| {
            whereat::at!(JxlError::InvalidState(
                "missing JXL output color profile".into()
            ))
        })?
        .clone();
    build_header_meta(&info, &embedded, &output_profile, chosen, limits, true)
}

/// Probe JXL metadata without decoding pixels.
///
/// Uses restrictive decoder limits to bound CPU/memory cost on untrusted input.
/// The probe only needs to parse the file header and ICC profile; it does not
/// decode any frame data. Tighter limits prevent malformed inputs from causing
/// excessive entropy table construction or large ICC allocations.
///
/// Reports the orientation-adjusted (display) geometry, matching the default
/// [`decode`] behavior: [`JxlInfo::width`]/[`height`](JxlInfo::height) are the
/// display dimensions and [`JxlInfo::orientation`] is `1` (Identity), while
/// [`JxlInfo::coded_width`]/[`coded_height`](JxlInfo::coded_height) and
/// [`JxlInfo::intrinsic_orientation`] surface the stored values.
pub fn probe(data: &[u8]) -> Result<JxlInfo, At<JxlError>> {
    probe_output(data, true, None, None).map(|(info, _)| info)
}

/// Probe primary-still metadata at the chosen codestream level without decoding pixels.
///
/// Retains the header-only resource bounds and orientation behavior of [`probe`].
/// Animated inputs remain subject to Level 5, even when Level 10 is selected.
pub fn probe_still_with_level(
    data: &[u8],
    level: JxlCodestreamLevel,
) -> Result<JxlInfo, At<JxlError>> {
    let admission = HeaderAdmission {
        mode: CodestreamAdmission::Still(level),
        limits: None,
        orientation: OrientationHint::Correct,
    };
    probe_output(data, true, Some(admission), None).map(|(info, _)| info)
}

/// Probe JXL metadata with explicit control over orientation reporting.
///
/// When `adjust_orientation` is `true` (the default [`probe`] behavior) the
/// reported `width`/`height` are the display dimensions and `orientation` is
/// Identity. When `false`, the reported `width`/`height` are the stored (coded)
/// dimensions and `orientation` equals the intrinsic EXIF orientation — the
/// "Preserve" contract, used by the zencodec adapter to surface stored pixels.
///
/// `coded_width`/`coded_height` and `intrinsic_orientation` are populated the
/// same way in both modes (always the stored values).
pub(crate) fn probe_output(
    data: &[u8],
    adjust_orientation: bool,
    admission: Option<HeaderAdmission<'_>>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
) -> Result<(JxlInfo, PixelFormat), At<JxlError>> {
    probe_output_with_cms(
        data,
        adjust_orientation,
        admission,
        stop,
        &CmsProvider::Default,
    )
}

pub(crate) fn probe_output_with_cms(
    data: &[u8],
    adjust_orientation: bool,
    admission: Option<HeaderAdmission<'_>>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    cms: &CmsProvider,
) -> Result<(JxlInfo, PixelFormat), At<JxlError>> {
    let (info, spec, _) =
        probe_output_with_cms_and_loops(data, adjust_orientation, admission, stop, cms)?;
    Ok((info, spec))
}

pub(crate) fn probe_output_with_cms_and_loops(
    data: &[u8],
    adjust_orientation: bool,
    admission: Option<HeaderAdmission<'_>>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    cms: &CmsProvider,
) -> Result<(JxlInfo, PixelFormat, Option<u32>), At<JxlError>> {
    let make_options = || {
        let mut options = JxlDecoderOptions::default().with_adjust_orientation(adjust_orientation);
        cms.apply(&mut options);
        // Only header parsing is needed. Bound header and ICC allocations.
        // 16 MiB ICC matches inventory and admits large valid embedded profiles.
        options
            .limits_mut()
            .set_max_icc_size(Some(16 << 20))
            .set_max_memory_bytes(Some(64 << 20))
            .set_max_tree_size(Some(1 << 16))
            .set_max_patches(Some(0))
            .set_max_spline_points(Some(0));
        if let Some(stop) = &stop {
            options = options.with_stop(stop.clone());
        }
        options
    };
    let mut input = data;
    let mut decoder = read_header(&mut input, make_options, admission)?;
    let loop_count = decoder.basic_info().animation.as_ref().map(|a| a.num_loops);
    let meta = configure_decoder_header(&mut decoder, &[], None, cms.has_cms(), false)?;
    let spec = meta.spec.clone();
    let hdr = hdr_metadata(data, meta.intensity_target);
    let (exif, xmp) = probe_container_metadata(data, &mut decoder, make_options)?;
    Ok((meta.into_jxl_info(hdr, exif, xmp), spec, loop_count))
}

/// Same 16 MiB ceiling used by `zenjxl-decoder` for raw and `brob` metadata boxes.
const MAX_PROBE_METADATA_BOX: usize = 16 * 1024 * 1024;

/// Walk top-level ISOBMFF boxes after the first codestream box (`jxlc`/`jxlp`)
/// without decoding pixels or scanning codestream payloads.
///
/// Returns `(trailing_exif, trailing_xmp, has_trailing_brob)` using last-box-wins
/// precedence matching `decode()`.
fn scan_trailing_raw_metadata_boxes(data: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>, bool) {
    let Some(mut boxes) = data.strip_prefix(b"\0\0\0\x0cJXL \r\n\x87\n") else {
        return (None, None, false);
    };
    let mut seen_codestream = false;
    let mut exif = None;
    let mut xmp = None;
    let mut has_trailing_brob = false;

    while let Some((head, _)) = boxes.split_first_chunk::<8>() {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let box_type = [head[4], head[5], head[6], head[7]];
        let (len, header) = match size {
            0 => (boxes.len(), 8),
            1 => {
                let Some(extended) = boxes.get(8..).and_then(|rest| rest.first_chunk::<8>()) else {
                    break;
                };
                let Ok(len) = usize::try_from(u64::from_be_bytes(*extended)) else {
                    break;
                };
                (len, 16)
            }
            n => (n as usize, 8),
        };
        if len < header {
            break;
        }
        let Some(payload) = boxes.get(header..len) else {
            break;
        };
        if matches!(&box_type, b"jxlc" | b"jxlp") {
            seen_codestream = true;
        } else if seen_codestream {
            match &box_type {
                // Match `zenjxl-decoder`'s `strip_exif_offset`: drop the 4-byte
                // ISO 18181-2 TIFF-header offset prefix.
                b"Exif" if payload.len() >= 4 && payload.len() <= MAX_PROBE_METADATA_BOX => {
                    exif = Some(payload[4..].to_vec());
                }
                b"xml " if payload.len() <= MAX_PROBE_METADATA_BOX => {
                    xmp = Some(payload.to_vec());
                }
                b"brob"
                    if payload.len() >= 4
                        && payload.len() <= MAX_PROBE_METADATA_BOX
                        && matches!(&payload[..4], b"Exif" | b"xml ") =>
                {
                    has_trailing_brob = true;
                }
                _ => {}
            }
        }
        let Some(rest) = boxes.get(len..) else {
            break;
        };
        boxes = rest;
    }

    (exif, xmp, has_trailing_brob)
}

/// Extract container EXIF and XMP metadata during [`probe`] without decoding pixels.
///
/// Leading boxes (including leading `brob`-compressed boxes) were already parsed
/// by `read_header`. Trailing uncompressed `Exif`/`xml ` boxes are extracted via
/// an O(boxes) top-level box walk; trailing `brob(Exif|xml )` falls back to the
/// zero-pixel `scan_frames_only` pass so decompression and last-box precedence
/// match `decode()`.
#[allow(clippy::type_complexity)]
fn probe_container_metadata(
    data: &[u8],
    decoder: &mut JxlDecoder<WithImageInfo>,
    make_options: impl Fn() -> JxlDecoderOptions,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), At<JxlError>> {
    let mut exif = decoder.take_exif();
    let mut xmp = decoder.take_xmp();
    let (trailing_exif, trailing_xmp, has_trailing_brob) = scan_trailing_raw_metadata_boxes(data);
    if has_trailing_brob {
        let trailing_opts = make_options().with_scan_frames_only(true);
        match scan_trailing_boxes(data, trailing_opts, None) {
            Ok((_, ex, xm, _)) => {
                exif = ex.or(exif);
                xmp = xm.or(xmp);
            }
            // Preserve valid header probe if trailing framing is incomplete or
            // malformed; still propagate cancellation and resource limits.
            Err(error) if matches!(error.error(), JxlError::UnexpectedEof(_)) => {}
            Err(error)
                if matches!(error.error(), JxlError::Decode(inner)
                if matches!(
                    inner.kind(),
                    jxl::api::ErrorClass::InvalidBitstream
                        | jxl::api::ErrorClass::Unsupported
                )) => {}
            Err(error) => return Err(error),
        }
    } else {
        if let Some(ex) = trailing_exif {
            exif = Some(ex);
        }
        if let Some(xm) = trailing_xmp {
            xmp = Some(xm);
        }
    }
    Ok((exif, xmp))
}

/// Decode JXL to pixels.
///
/// `preferred` is a ranked list of desired output formats. The decoder picks
/// the first it can produce without lossy conversion. Pass `&[]` for the
/// decoder's native format.
pub fn decode(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_parallel(data, limits, preferred, None)
}

/// Decode a JXL image with explicit parallel control.
///
/// `parallel` overrides the decoder's default threading behavior:
/// - `Some(true)` = enable parallel decoding
/// - `Some(false)` = force single-threaded decoding
/// - `None` = use decoder default (parallel when `threads` feature is enabled)
pub fn decode_with_parallel(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_options(data, limits, preferred, parallel, None)
}

/// Decode a JXL image with explicit parallel control and optional stop token.
///
/// `parallel` overrides the decoder's default threading behavior:
/// - `Some(true)` = enable parallel decoding
/// - `Some(false)` = force single-threaded decoding
/// - `None` = use decoder default (parallel when `threads` feature is enabled)
///
/// `stop` provides cooperative cancellation — the decoder checks the token
/// periodically and aborts early if signalled.
///
/// Orientation is adjusted (display geometry, Identity residual), matching the
/// JXL decoder default. The zencodec adapter calls
/// `decode_with_options_oriented` directly when it needs the un-baked
/// (Preserve) path.
pub fn decode_with_options(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_options_oriented(
        data,
        limits,
        preferred,
        parallel,
        stop,
        true,
        false,
        zencodec::resources::AllocPreference::CodecDefault,
    )
}

/// Decode a JXL image with explicit orientation-adjustment control.
///
/// `adjust_orientation` mirrors [`jxl::api::JxlDecoderOptions::adjust_orientation`]:
/// - `true` (the [`decode_with_options`] default): the decoder bakes the stored
///   orientation into the output pixels — emitted geometry is the display size
///   and the reported residual [`JxlInfo::orientation`] is Identity.
/// - `false`: pixels are emitted in their stored orientation — emitted geometry
///   equals the coded size and [`JxlInfo::orientation`] surfaces the intrinsic
///   EXIF orientation for a later stage to bake.
///
/// In both modes [`JxlInfo::coded_width`]/[`coded_height`](JxlInfo::coded_height)
/// and [`JxlInfo::intrinsic_orientation`] report the stored values.
///
/// `reject_progressive` mirrors [`jxl::api::JxlDecoderOptions::reject_progressive`]:
/// when `true`, the decoder errors at the first progressive frame header
/// (multi-pass or LF frame) instead of decoding it, surfaced here as
/// [`JxlError::ProgressiveRejected`]. The header-only probe never decodes a
/// frame, so this gate only matters on the decode path.
///
/// `alloc_pref` is the [`AllocPreference`](zencodec::resources::AllocPreference) for the
/// one untrusted-sized allocation the wrapper owns — the full-image output
/// buffer, sized from the decoded header dimensions. Its site default is
/// *fallible* (a forged header demanding gigabytes yields a graceful
/// [`JxlError::OutOfMemory`] instead of aborting); `Fallible`/`Infallible`
/// override it, `CodecDefault` keeps it. The public `decode*` entry points pass
/// `CodecDefault` (behaviour unchanged); the zencodec adapter forwards the
/// caller's `ResourceLimits::prefer_fallible_allocations`. The heavy
/// VarDCT/modular pass buffers are allocated inside `zenjxl-decoder` and lie
/// beyond this preference.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_with_options_oriented(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    adjust_orientation: bool,
    reject_progressive: bool,
    alloc_pref: zencodec::resources::AllocPreference,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_still_admission(
        data,
        limits,
        preferred,
        parallel,
        stop,
        adjust_orientation,
        reject_progressive,
        alloc_pref,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_with_still_admission(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    adjust_orientation: bool,
    reject_progressive: bool,
    alloc_pref: zencodec::resources::AllocPreference,
    admission: Option<HeaderAdmission<'_>>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    decode_with_still_admission_and_cms(
        data,
        limits,
        preferred,
        parallel,
        stop,
        None,
        adjust_orientation,
        reject_progressive,
        alloc_pref,
        admission,
        &CmsProvider::Default,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_with_still_admission_and_cms(
    data: &[u8],
    limits: Option<&JxlLimits>,
    preferred: &[PixelFormat],
    parallel: Option<bool>,
    stop: Option<alloc::sync::Arc<dyn enough::Stop>>,
    step_stop: Option<&dyn enough::Stop>,
    adjust_orientation: bool,
    reject_progressive: bool,
    alloc_pref: zencodec::resources::AllocPreference,
    admission: Option<HeaderAdmission<'_>>,
    cms: &CmsProvider,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    let make_options = || {
        let mut options = JxlDecoderOptions::default()
            .with_adjust_orientation(adjust_orientation)
            .with_reject_progressive(reject_progressive);
        cms.apply(&mut options);
        if let Some(p) = parallel {
            options = options.with_parallel(p);
        }
        if admission.is_none()
            && let Some(lim) = limits
        {
            if let Some(max_px) = lim.max_pixels {
                // Saturate on 32-bit targets instead of truncating a high limit.
                options
                    .limits_mut()
                    .set_max_pixels(Some(usize::try_from(max_px).unwrap_or(usize::MAX)));
            }
            if let Some(max_mem) = lim.max_memory_bytes {
                options.limits_mut().set_max_memory_bytes(Some(max_mem));
            }
        }
        if let Some(stop) = &stop {
            options = options.with_stop(stop.clone());
        }
        options
    };
    // Phase 1: parse header
    let mut input = data;
    let base_opts = make_options();
    let trailing_options = JxlDecoderOptions::default()
        .with_scan_frames_only(true)
        .with_limits(base_opts.limits().clone())
        .with_pulse(base_opts.pulse().clone())
        .with_adjust_orientation(base_opts.adjust_orientation());
    let mut decoder = read_header_with_stop(&mut input, make_options, admission, step_stop)?;
    let meta = configure_decoder_header(&mut decoder, preferred, limits, cms.has_cms(), true)?;

    // Phase 2 & 3: frame info + decode pixels.
    let (buf, final_decoder) =
        decode_frame_to_storage(decoder, &mut input, &meta, alloc_pref, step_stop, None)?;

    // Phase 4: trailing boxes, clamping, pixel adoption.
    finish_decoded_frame(
        final_decoder,
        &mut input,
        Some((data, trailing_options)),
        buf,
        meta,
        stop.as_deref(),
        step_stop,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_frame_to_storage(
    decoder: JxlDecoder<WithImageInfo>,
    input: &mut &[u8],
    meta: &DecodedHeaderMeta,
    alloc_pref: zencodec::resources::AllocPreference,
    step_stop: Option<&dyn enough::Stop>,
    decode_pulse: Option<&dyn zencodec::Pulse>,
) -> Result<(PixelStorage, JxlDecoder<WithImageInfo>), At<JxlError>> {
    // Frame info
    let result = match (decode_pulse, step_stop) {
        (Some(p), _) => decoder.process_with_pulse(input, p),
        (None, Some(s)) => decoder.process_with_pulse(input, &jxl::api::StopOnly::borrowed(s)),
        (None, None) => decoder.process(input),
    }
    .map_err(|e| e.map_error(map_err))?;
    let decoder = match result {
        ProcessingResult::Complete { result } => result,
        ProcessingResult::NeedsMoreInput { .. } => {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "JXL: insufficient data for frame".into(),
            )));
        }
    };
    if let Some(p) = decode_pulse
        && p.may_report()
    {
        let (units, is_last) = decoder.frame_work_units();
        let total = if is_last {
            zencodec::how_far::Total::Exact(units)
        } else {
            zencodec::how_far::Total::Estimated(units)
        };
        let _ = p.set_total(total);
    }

    // Decode pixels.
    // The output buffer is sized straight from the (untrusted) header
    // dimensions, so it honors `alloc_pref` with a *fallible* site default.
    let mut buf = alloc_pixel_storage(meta.chosen.channel_type, alloc_pref, meta.buf_size)?;

    let output = JxlOutputBuffer::new(buf.as_bytes_mut(), meta.height as usize, meta.bytes_per_row);
    let result = match (decode_pulse, step_stop) {
        (Some(p), _) => decoder.process_with_pulse(input, &mut [output], p),
        (None, Some(s)) => {
            decoder.process_with_pulse(input, &mut [output], &jxl::api::StopOnly::borrowed(s))
        }
        (None, None) => decoder.process(input, &mut [output]),
    }
    .map_err(|e| e.map_error(map_err))?;
    let final_decoder = match result {
        ProcessingResult::Complete { result } => result,
        ProcessingResult::NeedsMoreInput { .. } => {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "JXL: insufficient data for pixels".into(),
            )));
        }
    };
    Ok((buf, final_decoder))
}

/// Read an animation's trailing metadata without decoding later frames.
/// The scan carries the same configured limits and cancellation token as the
/// first-frame decode. The caller preserves the decoded first frame if later
/// framing is malformed; cancellation and resource failures remain errors.
#[allow(clippy::type_complexity)]
fn scan_trailing_boxes(
    data: &[u8],
    options: JxlDecoderOptions,
    step_stop: Option<&dyn enough::Stop>,
) -> Result<
    (
        Option<jxl::api::GainMapBundle>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
    ),
    At<JxlError>,
> {
    use jxl::api::states;
    let mut input = data;
    let decoder = JxlDecoder::<states::Initialized>::new(options);
    let init_res = match step_stop {
        Some(s) => decoder.process_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s)),
        None => decoder.process(&mut input),
    }
    .map_err(|e| e.map_error(map_err))?;
    let ProcessingResult::Complete {
        result: mut decoder,
    } = init_res
    else {
        return Err(whereat::at!(JxlError::UnexpectedEof(
            "animation metadata header".into()
        )));
    };
    while decoder.has_more_frames() {
        let frame_res = match step_stop {
            Some(s) => decoder.process_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s)),
            None => decoder.process(&mut input),
        }
        .map_err(|e| e.map_error(map_err))?;
        let ProcessingResult::Complete { result: with_frame } = frame_res else {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "animation frame header".into()
            )));
        };
        let skip_res = match step_stop {
            Some(s) => {
                with_frame.skip_frame_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s))
            }
            None => with_frame.skip_frame(&mut input),
        }
        .map_err(|e| e.map_error(map_err))?;
        let ProcessingResult::Complete { result } = skip_res else {
            return Err(whereat::at!(JxlError::UnexpectedEof(
                "animation frame sections".into()
            )));
        };
        decoder = result;
    }
    let (mut gm, mut ex, mut xm, mut hcdr) = (
        decoder.take_gain_map(),
        decoder.take_exif(),
        decoder.take_xmp(),
        decoder.take_hcdr(),
    );
    let drain_res = match step_stop {
        Some(s) => decoder.process_with_pulse(&mut input, &jxl::api::StopOnly::borrowed(s)),
        None => decoder.process(&mut input),
    }
    .map_err(|e| e.map_error(map_err))?;
    match drain_res {
        ProcessingResult::Complete { result: mut d } => {
            gm = d.take_gain_map().or(gm);
            ex = d.take_exif().or(ex);
            xm = d.take_xmp().or(xm);
            hcdr = hcdr.or_else(|| d.take_hcdr());
        }
        ProcessingResult::NeedsMoreInput {
            fallback: mut d, ..
        } => {
            gm = d.take_gain_map().or(gm);
            ex = d.take_exif().or(ex);
            xm = d.take_xmp().or(xm);
            hcdr = hcdr.or_else(|| d.take_hcdr());
        }
    }
    Ok((gm, ex, xm, hcdr))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_decoded_frame(
    mut final_decoder: JxlDecoder<WithImageInfo>,
    input: &mut &[u8],
    trailing_scan: Option<(&[u8], JxlDecoderOptions)>,
    mut buf: PixelStorage,
    meta: DecodedHeaderMeta,
    stop: Option<&dyn enough::Stop>,
    step_stop: Option<&dyn enough::Stop>,
) -> Result<JxlDecodeOutput, At<JxlError>> {
    // Container boxes after the last codestream box (`Exif`, `xml `, `jhgm`, `hCdR`)
    // are parsed only when the box parser is polled again, which the pixel
    // pass does just sometimes (zenjxl#22). Take what is already parsed, then
    // poll once more so the rest of the input is parsed. A trailing box that
    // fails to parse ends the walk without failing an image that decoded,
    // while still propagating stop and configured limit errors.
    let mut gain_map = final_decoder.take_gain_map();
    let mut exif = final_decoder.take_exif();
    let mut xmp = final_decoder.take_xmp();
    let mut hcdr = final_decoder.take_hcdr();
    macro_rules! merge_trailing {
        ($d:expr) => {{
            let mut d = $d;
            gain_map = d.take_gain_map().or(gain_map.take());
            exif = d.take_exif().or(exif.take());
            xmp = d.take_xmp().or(xmp.take());
            hcdr = hcdr.take().or_else(|| d.take_hcdr());
        }};
    }
    if final_decoder.has_more_frames()
        && let Some((full_data, trailing_options)) = trailing_scan
    {
        // A one-shot decode of an animation stops after its first frame, so
        // the boxes after the codestream are further off. Find them with a
        // header-only scan of the whole file (no pixel buffers).
        match scan_trailing_boxes(full_data, trailing_options, step_stop) {
            Ok((gm, ex, xm, hc)) => {
                gain_map = gm.or(gain_map.take());
                exif = ex.or(exif.take());
                xmp = xm.or(xmp.take());
                hcdr = hcdr.take().or(hc);
            }
            // One-shot decode has already produced its first frame. Preserve
            // that result when later frames are incomplete or unsupported.
            // Resource failures, cancellation and internal errors propagate.
            Err(error) if matches!(error.error(), JxlError::UnexpectedEof(_)) => {}
            Err(error)
                if matches!(error.error(), JxlError::Decode(inner)
                if matches!(
                    inner.kind(),
                    jxl::api::ErrorClass::InvalidBitstream
                        | jxl::api::ErrorClass::Unsupported
                )) => {}
            Err(error) => return Err(error),
        }
    } else {
        let trailing = match step_stop {
            Some(s) => final_decoder.process_with_pulse(input, &jxl::api::StopOnly::borrowed(s)),
            None => final_decoder.process(input),
        };
        match trailing {
            Ok(ProcessingResult::Complete { result }) => merge_trailing!(result),
            Ok(ProcessingResult::NeedsMoreInput { fallback, .. }) => merge_trailing!(fallback),
            Err(error)
                if error.error().stop_reason().is_some()
                    || error.error().kind() == jxl::api::ErrorClass::LimitExceeded =>
            {
                return Err(error.map_error(map_err));
            }
            Err(_) => {}
        }
    }

    // Clamp f32 output to [0.0, 1.0] for SDR / BT.709 content.
    // Lossy JXL can produce values slightly outside range as compression artifacts.
    // HDR (PQ/HLG) and wide gamut (BT.2020/P3) content is left unclamped.
    // When CICP is absent (ICC-only images), we don't know the gamut — don't clamp.
    let hdr = hdr_metadata_from_raw(hcdr.as_deref(), meta.intensity_target);
    if meta.should_clamp_f32(&hdr) {
        clamp_f32_buf(buf.as_bytes_mut());
    }

    let mut pixels = adopt_pixels(
        buf,
        meta.width,
        meta.height,
        meta.bytes_per_row,
        meta.spec.clone(),
    )?
    .with_origin(meta.origin.clone())
    .with_hdr(hdr.clone());
    measure_integer_depth(&mut pixels);

    if let Some(stop) = stop {
        stop.check()
            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
    }
    if let Some(step) = step_stop {
        step.check()
            .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
    }

    Ok(JxlDecodeOutput {
        pixels,
        info: meta.into_jxl_info(hdr, exif, xmp),
        gain_map,
    })
}

impl ChosenFormat {
    pub(crate) fn image_spec(&self, profile: &JxlColorProfile, alpha: AlphaMode) -> PixelFormat {
        let order = match self.color_type {
            JxlColorType::Grayscale => ChannelOrder::Gray,
            JxlColorType::GrayscaleAlpha => ChannelOrder::GrayAlpha,
            JxlColorType::Rgb => ChannelOrder::Rgb,
            JxlColorType::Rgba => ChannelOrder::Rgba,
            JxlColorType::Bgr => ChannelOrder::Bgr,
            JxlColorType::Bgra => ChannelOrder::Bgra,
            JxlColorType::Cmyk => ChannelOrder::CmykInverted,
        };
        output_spec(SampleLayout::new(self.channel_type, order), profile, alpha)
    }
}

pub(crate) fn output_alpha(info: &jxl::api::JxlBasicInfo) -> AlphaMode {
    match info
        .extra_channels
        .iter()
        .find(|ec| ec.ec_type == ExtraChannel::Alpha)
    {
        Some(ec) if ec.alpha_associated => AlphaMode::Premultiplied,
        Some(_) => AlphaMode::Straight,
        None => AlphaMode::Opaque,
    }
}

fn output_transfer(transfer: &JxlTransferFunction) -> Transfer {
    match transfer {
        JxlTransferFunction::BT709 => Transfer::Bt709,
        JxlTransferFunction::SRGB => Transfer::Srgb,
        JxlTransferFunction::Linear => Transfer::Linear,
        JxlTransferFunction::PQ => Transfer::Pq,
        JxlTransferFunction::HLG => Transfer::Hlg(zenpixels::HlgMode::Scene),
        JxlTransferFunction::DCI => Transfer::Gamma(Gamma::DCI_2_6),
        JxlTransferFunction::Gamma(gamma) => {
            Gamma::from_encoding_gamma(*gamma).map_or(Transfer::Unknown, Transfer::Gamma)
        }
    }
}

fn output_rgb_space(
    chromaticities: Option<(&JxlPrimaries, &JxlWhitePoint)>,
    transfer: Transfer,
    alpha: AlphaMode,
) -> ColorSpace {
    let primaries = match chromaticities {
        Some((JxlPrimaries::SRGB, JxlWhitePoint::D65)) => Primaries::Bt709,
        Some((JxlPrimaries::BT2100, JxlWhitePoint::D65)) => Primaries::Bt2020,
        Some((JxlPrimaries::P3, JxlWhitePoint::D65)) => Primaries::DisplayP3,
        Some((JxlPrimaries::P3, JxlWhitePoint::DCI)) => Primaries::DciP3,
        Some((primaries, white)) => {
            let [r, g, b] = primaries.to_xy_coords();
            if let Some(custom) = CustomPrimaries::new(r, g, b, white.to_xy_coords()) {
                return ColorSpace::rgb_custom(custom, transfer, SignalRange::Full, alpha, None);
            }
            Primaries::Unknown
        }
        None => Primaries::Unknown,
    };
    ColorSpace::rgb(primaries, transfer, SignalRange::Full, alpha, None)
}

pub(crate) fn output_spec(
    layout: SampleLayout,
    profile: &JxlColorProfile,
    alpha: AlphaMode,
) -> PixelFormat {
    let order = layout.order();
    let alpha = if order.has_alpha_slot() {
        alpha
    } else {
        AlphaMode::None
    };
    let color = match profile {
        JxlColorProfile::Icc(icc) if order.is_cmyk_family() => {
            ColorSpace::cmyk(true, alpha, Some(alloc::sync::Arc::from(icc.as_slice())))
        }
        JxlColorProfile::Icc(icc) => ColorSpace::from_icc(
            alloc::sync::Arc::from(icc.as_slice()),
            alpha,
            RenderingIntent::RelativeColorimetric,
        )
        .unwrap_or(ColorSpace::untagged(order.channels() as u8, alpha)),
        JxlColorProfile::Simple(encoding) => {
            let (chromaticities, transfer) = match encoding {
                JxlColorEncoding::RgbColorSpace {
                    primaries,
                    transfer_function,
                    white_point,
                    ..
                } => (
                    Some((primaries, white_point)),
                    output_transfer(transfer_function),
                ),
                JxlColorEncoding::GrayscaleColorSpace {
                    white_point,
                    transfer_function,
                    ..
                } => (
                    Some((&JxlPrimaries::SRGB, white_point)),
                    output_transfer(transfer_function),
                ),
                JxlColorEncoding::XYB { .. } => (None, Transfer::Unknown),
            };
            if order.is_gray_family() {
                ColorSpace::gray(transfer, SignalRange::Full, alpha, None)
            } else {
                output_rgb_space(chromaticities, transfer, alpha)
            }
        }
    };
    PixelFormat::new(layout, color).unwrap_or_else(|_| {
        PixelFormat::new_const(layout, ColorSpace::untagged(order.channels() as u8, alpha))
    })
}

pub(crate) fn color_origin(
    profile: &JxlColorProfile,
    cicp: Option<(u8, u8, u8, bool)>,
) -> ColorOrigin {
    match profile {
        JxlColorProfile::Icc(bytes) => {
            ColorOrigin::from_icc(alloc::sync::Arc::from(bytes.as_slice()))
        }
        JxlColorProfile::Simple(_) => cicp.map_or_else(ColorOrigin::assumed, |(p, t, m, r)| {
            ColorOrigin::from_cicp(Cicp::new(p, t, m, r))
        }),
    }
}

pub(crate) fn hdr_metadata_from_raw(raw_hcdr: Option<&[u8]>, intensity_target: f32) -> HdrMetadata {
    raw_hcdr.and_then(crate::hdr::decode).unwrap_or_else(|| {
        HdrMetadata::new(
            (intensity_target > 255.0).then(|| {
                zenpixels::ContentLightLevel::new(intensity_target.min(u16::MAX as f32) as u16, 0)
            }),
            None,
        )
    })
}

pub(crate) fn hdr_metadata(data: &[u8], intensity_target: f32) -> HdrMetadata {
    crate::hdr::from_container(data)
        .unwrap_or_else(|| hdr_metadata_from_raw(None, intensity_target))
}

pub(crate) fn alloc_pixel_storage(
    sample: SampleType,
    pref: zencodec::resources::AllocPreference,
    bytes: usize,
) -> Result<PixelStorage, At<JxlError>> {
    PixelStorage::zeroed_bytes(sample, bytes).map_err(|_| {
        if !crate::alloc_util::resolve_fallible(pref, true) {
            let layout = core::alloc::Layout::from_size_align(bytes, sample.min_alignment())
                .expect("pixel capacity overflow");
            alloc::alloc::handle_alloc_error(layout);
        }
        whereat::at!(JxlError::OutOfMemory(alloc::format!(
            "allocating {bytes} pixel bytes"
        )))
    })
}

pub(crate) fn adopt_pixels(
    storage: PixelStorage,
    width: u32,
    height: u32,
    stride: usize,
    spec: PixelFormat,
) -> Result<PixelBuf, At<JxlError>> {
    PixelBuf::from_storage_parts(storage, 0, width, height, stride, spec)
        .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))
}

pub(crate) fn measure_integer_depth(pixels: &mut PixelBuf) {
    let depth = zenpixels::sample::ExactDepth::measure(&pixels.as_view()).ok();
    pixels.assume_claims(zenpixels::SampleClaims::NONE.with_depth(depth));
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[cfg(feature = "zencodec")]
    #[test]
    fn level10_animation_intersects_native_header_cap_including_zero() {
        let rule = HeaderAdmission {
            mode: CodestreamAdmission::Animation(NonZeroU64::new(7)),
            limits: None,
            orientation: OrientationHint::Correct,
        };
        for (native, expected) in [(None, 7), (Some(9), 7), (Some(6), 6), (Some(0), 0)] {
            let mut options = JxlDecoderOptions::default();
            options.limits_mut().set_max_frame_headers(native);
            rule.configure(&mut options, 0).unwrap();
            assert_eq!(options.limits().max_frame_headers(), Some(expected));
            assert_eq!(
                options.limits().max_codestream_level(),
                JxlCodestreamLevel::Level10
            );
        }
    }

    #[cfg(feature = "zencodec")]
    #[test]
    fn level10_still_fallback_keeps_native_zero_header_ceiling() {
        let data = read_jxl_test_file("with_preview.jxl");
        let mut input = data.as_slice();
        let rule = HeaderAdmission {
            mode: CodestreamAdmission::Animation(NonZeroU64::new(2)),
            limits: None,
            orientation: OrientationHint::Correct,
        };
        let decoder = read_header(
            &mut input,
            || {
                JxlDecoderOptions::default()
                    .with_limits(jxl::api::JxlDecoderLimits::default().with_max_frame_headers(0))
            },
            Some(rule),
        )
        .unwrap();
        assert!(decoder.basic_info().animation.is_none());
        let error = decoder.process(&mut input).err().unwrap();
        assert!(matches!(
            error.error(),
            jxl::api::Error::LimitExceeded {
                resource: "frame_headers",
                actual: 1,
                limit: 0,
            }
        ));
    }

    #[test]
    fn level10_header_checks_keep_level5_canvas_and_preview_axes() {
        use zencodec::errors::LimitKind;

        let mut bytes: &[u8] = include_bytes!("../tests/fixtures/orientation5_transpose.jxl");
        let decoder = read_native_header(&mut bytes, JxlDecoderOptions::default()).unwrap();
        let mut info = decoder.basic_info().clone();
        let rule = HeaderAdmission {
            mode: CodestreamAdmission::Still(JxlCodestreamLevel::Level10),
            limits: None,
            orientation: OrientationHint::Preserve,
        };
        rule.check_geometry(&info).unwrap();

        info.preview_size = Some(((1 << 18) + 1, 1));
        assert!(matches!(
            rule.check_geometry(&info).unwrap_err().error(),
            JxlError::LimitExceeded(_, LimitKind::Width)
        ));

        info.preview_size = None;
        info.coded_size = (1, (1 << 18) + 1);
        assert!(matches!(
            rule.check_geometry(&info).unwrap_err().error(),
            JxlError::LimitExceeded(_, LimitKind::Height)
        ));
    }

    #[test]
    fn rgb_output_keeps_nonstandard_white_point() {
        let color = output_rgb_space(
            Some((&JxlPrimaries::P3, &JxlWhitePoint::E)),
            Transfer::Linear,
            AlphaMode::Straight,
        );
        let primaries = color.custom_primaries().expect("explicit chromaticities");
        assert_eq!(
            primaries.white_point().xy(),
            JxlWhitePoint::E.to_xy_coords()
        );
        let (r, g, b) = primaries.chromaticity();
        assert_eq!([r, g, b], JxlPrimaries::P3.to_xy_coords());
        assert_eq!(color.transfer(), Some(Transfer::Linear));
        assert_eq!(color.alpha(), AlphaMode::Straight);
    }

    /// Helper: read a test file from the zenjxl-decoder resource directory.
    fn read_jxl_test_file(name: &str) -> Vec<u8> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../zenjxl-decoder/zenjxl-decoder/resources/test")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|e| {
            panic!("failed to read test file {}: {}", path.display(), e);
        })
    }

    #[test]
    fn extra_channel_alpha_from_rgba_image() {
        // 3x3a has an alpha channel
        let data = read_jxl_test_file("3x3a_srgb_lossless.jxl");
        let info = probe(&data).unwrap();

        assert!(info.has_alpha);
        assert_eq!(info.extra_channels.len(), 1);

        let alpha = &info.extra_channels[0];
        assert_eq!(alpha.channel_type, JxlExtraChannelType::Alpha);
        assert!(alpha.bits_per_sample > 0);
        assert_eq!(alpha.dim_shift, 0); // full resolution alpha
    }

    #[test]
    fn extra_channel_enumeration_multi_channel() {
        let data = read_jxl_test_file("extra_channels.jxl");
        let info = probe(&data).unwrap();

        // This file should have extra channels
        assert!(
            !info.extra_channels.is_empty(),
            "extra_channels.jxl should have extra channels"
        );

        // Verify all channels have valid metadata
        for ec in &info.extra_channels {
            assert!(ec.bits_per_sample > 0 && ec.bits_per_sample <= 32);
            assert!(ec.dim_shift <= 3);
        }
    }

    #[test]
    fn no_extra_channels_for_rgb_image() {
        let data = read_jxl_test_file("3x3_srgb_lossless.jxl");
        let info = probe(&data).unwrap();

        // RGB-only image: no alpha, no extra channels
        assert!(!info.has_alpha);
        assert!(
            info.extra_channels.is_empty(),
            "RGB image should have no extra channels"
        );
    }

    #[test]
    fn channel_type_mapping_covers_known_types() {
        // Verify the mapping function handles all ExtraChannel variants without panic
        let variants = [
            ExtraChannel::Alpha,
            ExtraChannel::Depth,
            ExtraChannel::SpotColor,
            ExtraChannel::SelectionMask,
            ExtraChannel::Black,
            ExtraChannel::CFA,
            ExtraChannel::Thermal,
            ExtraChannel::Optional,
            ExtraChannel::Unknown,
            ExtraChannel::Reserved0,
            ExtraChannel::Reserved1,
            ExtraChannel::Reserved2,
            ExtraChannel::Reserved3,
            ExtraChannel::Reserved4,
            ExtraChannel::Reserved5,
            ExtraChannel::Reserved6,
            ExtraChannel::Reserved7,
        ];

        for variant in &variants {
            let mapped = JxlExtraChannelType::from_jxl(variant);
            // Just verify it doesn't panic and returns something sensible
            match variant {
                ExtraChannel::Alpha => assert_eq!(mapped, JxlExtraChannelType::Alpha),
                ExtraChannel::Depth => assert_eq!(mapped, JxlExtraChannelType::Depth),
                ExtraChannel::SpotColor => assert_eq!(mapped, JxlExtraChannelType::SpotColor),
                ExtraChannel::SelectionMask => {
                    assert_eq!(mapped, JxlExtraChannelType::SelectionMask)
                }
                ExtraChannel::Black => assert_eq!(mapped, JxlExtraChannelType::Black),
                ExtraChannel::CFA => assert_eq!(mapped, JxlExtraChannelType::Cfa),
                ExtraChannel::Thermal => assert_eq!(mapped, JxlExtraChannelType::Thermal),
                ExtraChannel::Optional => assert_eq!(mapped, JxlExtraChannelType::Optional),
                _ => {
                    // Reserved and Unknown map to Unknown(n)
                    assert!(
                        matches!(mapped, JxlExtraChannelType::Unknown(_)),
                        "expected Unknown for {variant:?}, got {mapped:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn preview_detected_when_present() {
        let data = read_jxl_test_file("with_preview.jxl");
        let info = probe(&data).unwrap();

        let (pw, ph) = info
            .preview_size
            .expect("expected preview_size for with_preview.jxl");
        assert!(pw > 0 && ph > 0, "preview dimensions should be positive");
    }

    #[test]
    fn no_preview_for_regular_image() {
        let data = read_jxl_test_file("basic.jxl");
        let info = probe(&data).unwrap();

        assert!(
            info.preview_size.is_none(),
            "basic.jxl should not have a preview"
        );
    }

    #[test]
    fn extra_channels_survive_full_decode() {
        // Verify extra_channels are also populated after full decode, not just probe
        let data = read_jxl_test_file("3x3a_srgb_lossless.jxl");
        let output = decode(&data, None, &[]).unwrap();

        assert_eq!(output.info.extra_channels.len(), 1);
        assert_eq!(
            output.info.extra_channels[0].channel_type,
            JxlExtraChannelType::Alpha
        );
    }

    #[test]
    fn preview_size_survives_full_decode() {
        let data = read_jxl_test_file("with_preview.jxl");
        let output = decode(&data, None, &[]).unwrap();

        let (pw, ph) = output
            .info
            .preview_size
            .expect("preview_size should be set after full decode");
        assert!(pw > 0 && ph > 0);
    }

    // ── Audit H1/H3/H4 regression tests ────────────────────────────────

    /// H1: max_memory_bytes must reach the decoder.
    ///
    /// A pathologically tight memory cap (one byte) forwarded into
    /// jxl-rs's `options.limits.max_memory_bytes` should make the decoder
    /// abort, not silently allocate. Before the fix the field was dropped
    /// at the wrapper -> decoder hop.
    #[test]
    fn max_memory_bytes_propagates_to_decoder() {
        let data = read_jxl_test_file("3x3_srgb_lossless.jxl");
        let limits = JxlLimits {
            max_pixels: None,
            // 1 byte: well below anything jxl-rs can allocate during decode.
            max_memory_bytes: Some(1),
        };
        let result = decode(&data, Some(&limits), &[]);
        assert!(
            result.is_err(),
            "expected decode to fail under a 1-byte memory cap, got Ok"
        );
    }

    /// H1: a generous max_memory_bytes does not break the happy path.
    #[test]
    fn generous_max_memory_bytes_decodes_ok() {
        let data = read_jxl_test_file("3x3_srgb_lossless.jxl");
        let limits = JxlLimits {
            max_pixels: None,
            max_memory_bytes: Some(64 * 1024 * 1024),
        };
        let result = decode(&data, Some(&limits), &[]);
        assert!(result.is_ok(), "decode under 64 MB cap should succeed");
    }

    /// H3: header dimensions exceeding `u32::MAX` are flagged as malformed,
    /// not silently truncated.
    #[test]
    fn dim_to_u32_rejects_oversized_dimension() {
        // On 32-bit targets `usize == u32` and this can't overflow; skip.
        if usize::BITS <= 32 {
            return;
        }
        let too_big: usize = (u32::MAX as usize) + 1;
        let err = dim_to_u32(too_big, "width").expect_err("must reject");
        assert!(matches!(err, JxlError::MalformedImage(_)));
    }

    /// H3: dimensions that fit pass through unchanged.
    #[test]
    fn dim_to_u32_accepts_normal_dimensions() {
        assert_eq!(dim_to_u32(0, "w").unwrap(), 0);
        assert_eq!(dim_to_u32(1, "w").unwrap(), 1);
        assert_eq!(dim_to_u32(4096, "w").unwrap(), 4096);
        assert_eq!(dim_to_u32(u32::MAX as usize, "w").unwrap(), u32::MAX);
    }

    /// H4: the buffer-size product overflowing usize must surface as
    /// `OutOfMemory` (a size overflow, not a configured `LimitExceeded` cap),
    /// not wrap and produce an undersized allocation.
    #[test]
    fn checked_buf_size_rejects_overflow() {
        // Pick a width and height whose product overflows usize on both
        // 32- and 64-bit. usize::MAX as both factors guarantees that.
        let res = checked_buf_size(usize::MAX, 2, 1, 1);
        assert!(matches!(res, Err(JxlError::OutOfMemory(_))));

        // Overflow further down the multiplication chain.
        let res = checked_buf_size(usize::MAX / 4 + 1, 1, 4, 1);
        assert!(matches!(res, Err(JxlError::OutOfMemory(_))));
    }

    /// H4: small dimensions compute the expected sizes.
    #[test]
    fn checked_buf_size_happy_path() {
        let (row, total) = checked_buf_size(640, 480, 4, 1).unwrap();
        assert_eq!(row, 640 * 4);
        assert_eq!(total, 640 * 4 * 480);

        let (row, total) = checked_buf_size(1, 1, 1, 1).unwrap();
        assert_eq!(row, 1);
        assert_eq!(total, 1);
    }
}
