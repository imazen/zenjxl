use super::*;
use alloc::borrow::Cow;
use alloc::string::ToString;
use alloc::vec::Vec;
use jxl_encoder::{AnimationFrame, AnimationParams, LosslessConfig, LossyConfig, PixelLayout};
use zencodec::encode::{
    DecodeComplexity, DecodeComplexityError, DecodeComplexityOption, Effort, EffortError,
    EffortSupport, EncodeCapabilities, EncodeDeclaration, EncodeOutput, EncodeParams,
    EncodeParamsError, EncodePlan, EncodePolicy, InputRetention, OperatingPoint, OutputTiming,
};
use zencodec::estimate::ImageCharacteristics;

mod operating_point;
pub use operating_point::JxlCustomParams;
use operating_point::{native_decode_level, native_for_pixels};
use zencodec::{Metadata, ResourceLimits, UnsupportedOperation};
use zenpixels::{
    ChannelOrder, ColorSpace, HdrMetadata, PixelView, SampleLayout, SampleType, Transfer,
};

use enough::Stop;

/// Apply threading policy from [`ResourceLimits`] to a [`JxlEncMode`].
///
/// `is_parallel() == true` → threads=0 (ambient rayon pool).
/// `is_parallel() == false` → threads=1 (sequential).
fn apply_threads(mode: &JxlEncMode, limits: &Option<ResourceLimits>) -> JxlEncMode {
    let threads = if limits
        .as_ref()
        .is_some_and(|l| !l.threading().is_parallel())
    {
        1
    } else {
        0
    };
    match mode {
        JxlEncMode::Lossy(cfg) => JxlEncMode::Lossy(cfg.clone().with_threads(threads)),
        JxlEncMode::Lossless(cfg) => JxlEncMode::Lossless(cfg.clone().with_threads(threads)),
    }
}

/// Map the caller's [`ResourceLimits`] onto a [`jxl_encoder::Limits`] for
/// the encode paths.
///
/// Returns `Some` when the caller set an explicit memory budget OR a
/// non-default [`zencodec::resources::AllocPreference`] — both must reach the core:
///
/// - `max_memory_bytes` becomes the hard budget for jxl-encoder's
///   calibrated `encode_preflight` (size / effort / path / thread-aware):
///   the encoder picks the largest thread count whose estimated peak fits
///   the budget and rejects (`EncodeError::LimitExceeded`, mapped to
///   `Resource(Limits(Memory))` by [`crate::error`]) only when even the
///   single-threaded estimate exceeds it. When unset, the core applies
///   its path-aware default cap (4 GiB lossy / 8 GiB lossless) — so
///   forwarding the caller's real budget matters in BOTH directions: a
///   tight cap is enforced honestly, and a raised cap admits large
///   encodes the default would reject (≳50 MP lossy / ≳15.7 MP
///   lossless-e7 estimate past the defaults).
/// - `prefer_fallible_allocations == Fallible` selects `try_reserve` for
///   the encoder's dimension-driven buffers (graceful `Oom` error instead
///   of an allocator abort). `Infallible` and `CodecDefault` both map to
///   the core's default infallible path (`fallible_alloc(false)`).
pub(super) fn to_jxl_encode_limits(limits: &Option<ResourceLimits>) -> Option<jxl_encoder::Limits> {
    use zencodec::resources::AllocPreference;
    let l = limits.as_ref()?;
    if l.max_memory_bytes.is_none()
        && l.prefer_fallible_allocations == AllocPreference::CodecDefault
    {
        return None;
    }
    let mut out = jxl_encoder::Limits::new()
        .with_fallible_alloc(l.prefer_fallible_allocations == AllocPreference::Fallible);
    if let Some(bytes) = l.max_memory_bytes {
        out = out.with_max_memory_bytes(bytes);
    }
    Some(out)
}

// ── Capabilities ────────────────────────────────────────────────────

static JXL_ENCODE_CAPS: EncodeCapabilities = EncodeCapabilities::new()
    .with_lossy(true)
    .with_lossless(true)
    .with_hdr(true)
    .with_native_gray(true)
    .with_native_alpha(true)
    .with_native_16bit(true)
    .with_native_f32(true)
    .with_push_rows(true)
    .with_animation(true)
    .with_animation_timing(true)
    // Effort floor is 1, not 0: validate() rejects effort < 1 and the
    // generic-effort setter clamps to 1..=10 (see EFFORT_RANGE).
    .with_effort_range(1, 10)
    .with_quality_range(0.0, 100.0)
    .with_icc(true)
    .with_exif(true)
    .with_xmp(true)
    // JXL's codestream enum color is a standardized CICP carrier, and it is
    // safe as the sole color carrier (matches libjxl's want_icc=false).
    .with_cicp(true)
    .with_cicp_is_valid_carrier(true)
    .with_cicp_safe_sole_carrier(true)
    .with_gain_map(true)
    .with_enforces_max_pixels(true)
    .with_enforces_max_memory(true)
    .with_stop(true)
    .with_threads_supported_range(1, u16::MAX);

/// Helper to construct a const [`PixelFormat`] for an RGB/RGBA/BGRA/RGBX/BGRX
/// layout with explicit JXL-native primaries and transfer function.
const fn rgb_format(
    sample: SampleType,
    order: ChannelOrder,
    primaries: zenpixels::Primaries,
    transfer: Transfer,
    alpha: zenpixels::AlphaMode,
) -> PixelFormat {
    PixelFormat::new_const(
        SampleLayout::new(sample, order),
        ColorSpace::rgb(
            primaries,
            transfer,
            zenpixels::SignalRange::Full,
            alpha,
            None,
        ),
    )
}

/// Supported pixel descriptors for encoding.
///
/// jxl-encoder supports U8/U16/F32 × RGB/RGBA/Gray/GrayAlpha + BGRA8/RGBX8/BGRX8
/// and signals sRGB, Display P3, and BT.2020/BT.2100 (sRGB/Linear/PQ/HLG)
/// directly via JXL's native codestream `ColorEncoding` enums without gamut
/// conversion (avoiding lossy P3→sRGB conversion during lossless encode, #29).
static JXL_ENCODE_DESCRIPTORS: &[PixelFormat] = &[
    // 8-bit sRGB
    PixelFormat::RGB8_SRGB,
    PixelFormat::RGBA8_SRGB,
    PixelFormat::BGRA8_SRGB,
    PixelFormat::RGBX8_SRGB,
    PixelFormat::BGRX8_SRGB,
    PixelFormat::GRAY8_SRGB,
    PixelFormat::GRAYA8_SRGB,
    // 8-bit Display P3 (sRGB transfer)
    rgb_format(
        SampleType::U8,
        ChannelOrder::Rgb,
        zenpixels::Primaries::DisplayP3,
        Transfer::Srgb,
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::U8,
        ChannelOrder::Rgba,
        zenpixels::Primaries::DisplayP3,
        Transfer::Srgb,
        zenpixels::AlphaMode::Straight,
    ),
    rgb_format(
        SampleType::U8,
        ChannelOrder::Bgra,
        zenpixels::Primaries::DisplayP3,
        Transfer::Srgb,
        zenpixels::AlphaMode::Straight,
    ),
    rgb_format(
        SampleType::U8,
        ChannelOrder::Rgbx,
        zenpixels::Primaries::DisplayP3,
        Transfer::Srgb,
        zenpixels::AlphaMode::Undefined,
    ),
    rgb_format(
        SampleType::U8,
        ChannelOrder::Bgrx,
        zenpixels::Primaries::DisplayP3,
        Transfer::Srgb,
        zenpixels::AlphaMode::Undefined,
    ),
    // 8-bit BT.2020 (sRGB transfer)
    rgb_format(
        SampleType::U8,
        ChannelOrder::Rgb,
        zenpixels::Primaries::Bt2020,
        Transfer::Srgb,
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::U8,
        ChannelOrder::Rgba,
        zenpixels::Primaries::Bt2020,
        Transfer::Srgb,
        zenpixels::AlphaMode::Straight,
    ),
    // 16-bit sRGB
    PixelFormat::RGB16_SRGB,
    PixelFormat::RGBA16_SRGB,
    PixelFormat::GRAY16_SRGB,
    zenpixels::PixelFormat::new_const(
        zenpixels::SampleLayout::new(
            zenpixels::SampleType::U16,
            zenpixels::ChannelOrder::GrayAlpha,
        ),
        GRAY_SRGB_ALPHA,
    ),
    // 16-bit Display P3 (sRGB, PQ, HLG)
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgb,
        zenpixels::Primaries::DisplayP3,
        Transfer::Srgb,
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgba,
        zenpixels::Primaries::DisplayP3,
        Transfer::Srgb,
        zenpixels::AlphaMode::Straight,
    ),
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgb,
        zenpixels::Primaries::DisplayP3,
        Transfer::Pq,
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgba,
        zenpixels::Primaries::DisplayP3,
        Transfer::Pq,
        zenpixels::AlphaMode::Straight,
    ),
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgb,
        zenpixels::Primaries::DisplayP3,
        Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgba,
        zenpixels::Primaries::DisplayP3,
        Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::AlphaMode::Straight,
    ),
    // 16-bit BT.2020 / BT.2100 (sRGB, PQ, HLG)
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgb,
        zenpixels::Primaries::Bt2020,
        Transfer::Srgb,
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgba,
        zenpixels::Primaries::Bt2020,
        Transfer::Srgb,
        zenpixels::AlphaMode::Straight,
    ),
    PixelFormat::RGB16_BT2100_PQ,
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgba,
        zenpixels::Primaries::Bt2020,
        Transfer::Pq,
        zenpixels::AlphaMode::Straight,
    ),
    PixelFormat::RGB16_BT2100_HLG_SCENE,
    rgb_format(
        SampleType::U16,
        ChannelOrder::Rgba,
        zenpixels::Primaries::Bt2020,
        Transfer::Hlg(zenpixels::HlgMode::Scene),
        zenpixels::AlphaMode::Straight,
    ),
    // f32 linear (sRGB, Display P3, BT.2020)
    PixelFormat::RGBF32_LINEAR,
    PixelFormat::RGBAF32_LINEAR,
    rgb_format(
        SampleType::F32,
        ChannelOrder::Rgb,
        zenpixels::Primaries::DisplayP3,
        Transfer::Linear,
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::F32,
        ChannelOrder::Rgba,
        zenpixels::Primaries::DisplayP3,
        Transfer::Linear,
        zenpixels::AlphaMode::Straight,
    ),
    rgb_format(
        SampleType::F32,
        ChannelOrder::Rgb,
        zenpixels::Primaries::Bt2020,
        Transfer::Linear,
        zenpixels::AlphaMode::None,
    ),
    rgb_format(
        SampleType::F32,
        ChannelOrder::Rgba,
        zenpixels::Primaries::Bt2020,
        Transfer::Linear,
        zenpixels::AlphaMode::Straight,
    ),
    PixelFormat::GRAYF32_LINEAR,
    zenpixels::PixelFormat::new_const(
        zenpixels::SampleLayout::new(
            zenpixels::SampleType::F32,
            zenpixels::ChannelOrder::GrayAlpha,
        ),
        GRAY_LINEAR_ALPHA,
    ),
];

// ── Internal encoder config ─────────────────────────────────────────

/// Internal: lossy or lossless JXL config.
#[derive(Clone, Debug)]
enum JxlEncMode {
    Lossy(LossyConfig),
    Lossless(LosslessConfig),
}

impl JxlEncMode {
    fn native_effort(&self) -> u8 {
        match self {
            Self::Lossy(config) => config.effort(),
            Self::Lossless(config) => config.effort(),
        }
    }

    fn for_pixels(&self, request: Option<Effort>, pixels: u64) -> Cow<'_, Self> {
        let Some(request @ Effort::Adaptive(_)) = request else {
            return Cow::Borrowed(self);
        };
        let lossless = matches!(self, Self::Lossless(_));
        let effort = native_for_pixels(request, pixels, lossless)
            .expect("adaptive effort always resolves to a native preset");
        Cow::Owned(match self {
            Self::Lossy(config) => Self::Lossy(config.clone().with_effort(effort)),
            Self::Lossless(config) => Self::Lossless(config.clone().with_effort(effort)),
        })
    }
}

// ── JxlEncoderConfig ────────────────────────────────────────────────

/// Pre-serialized gain map data for embedding in the JXL container.
///
/// This holds the raw jhgm box payload (the output of
/// `GainMapBundle::serialize()`). Wrapped in `Arc` so `JxlEncoderConfig`
/// remains cheap to clone.
#[derive(Clone, Debug)]
pub struct GainMapData {
    /// Serialized jhgm box payload (version + metadata + color_encoding +
    /// alt_icc + gain map codestream).
    pub jhgm_payload: Vec<u8>,
}

/// JPEG XL encoder configuration.
///
/// Implements [`zencodec::encode::EncoderConfig`].
#[derive(Clone, Debug)]
pub struct JxlEncoderConfig {
    mode: JxlEncMode,
    /// The calibrated JXL-native quality (mapped from generic quality).
    /// Used internally for distance calculation.
    calibrated_quality: Option<f32>,
    /// The original generic quality value (0-100, libjpeg-turbo scale).
    /// Returned by `generic_quality()` for roundtrip fidelity.
    generic_quality: Option<f32>,
    /// Explicit butteraugli distance override. When set, bypasses the
    /// quality-to-distance calibration curve.
    distance_override: Option<f32>,
    effort: Option<i32>,
    effort_request: Option<Effort>,
    decode_request: Option<DecodeComplexity>,
    faster_decoding: u8,
    progress: jxl_encoder::ProgressiveMode,
    epf_level: i8,
    gaborish: Option<bool>,
    alpha_quality: Option<f32>,
    lossless: bool,
    /// Enable noise synthesis in lossy mode.
    noise: bool,
    /// Optional gain map to embed as a jhgm box in the container.
    gain_map: Option<Arc<GainMapData>>,
}

impl JxlEncoderConfig {
    /// Create a default lossy encoder config (distance 1.0, effort 7).
    pub fn new() -> Self {
        Self {
            mode: JxlEncMode::Lossy(LossyConfig::new(1.0)),
            calibrated_quality: None,
            generic_quality: None,
            distance_override: None,
            effort: None,
            effort_request: None,
            decode_request: None,
            faster_decoding: 0,
            progress: jxl_encoder::ProgressiveMode::Single,
            epf_level: -1,
            gaborish: None,
            alpha_quality: None,
            lossless: false,
            noise: false,
            gain_map: None,
        }
    }

    /// Attach a gain map for embedding in the output JXL container.
    ///
    /// The `jhgm_payload` is the serialized gain map bundle — the output
    /// of `GainMapBundle::serialize()`. When set, the encoder wraps
    /// the codestream in a JXL container and appends a `jhgm` box.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use zenjxl::GainMapBundle;
    ///
    /// let bundle = GainMapBundle {
    ///     metadata: iso_metadata,
    ///     color_encoding: None,
    ///     alt_icc_compressed: None,
    ///     gain_map_codestream: gain_map_jxl,
    /// };
    /// let config = JxlEncoderConfig::new()
    ///     .with_gain_map(bundle.serialize());
    /// ```
    pub fn with_gain_map(mut self, jhgm_payload: Vec<u8>) -> Self {
        self.gain_map = Some(Arc::new(GainMapData { jhgm_payload }));
        self
    }

    /// Returns the gain map data if set.
    pub fn gain_map(&self) -> Option<&GainMapData> {
        self.gain_map.as_deref()
    }

    /// Set the butteraugli distance directly, bypassing calibration.
    ///
    /// This overrides any quality set via [`zencodec::encode::EncoderConfig::with_fidelity`]. Valid
    /// range is 0.0 (mathematically lossless) to 25.0 (very low quality).
    /// A distance of 1.0 is visually lossless for most content.
    pub fn with_distance(mut self, distance: f32) -> Self {
        self.distance_override = Some(distance.clamp(0.0, 25.0));
        // Clear quality-based state since distance takes priority
        self.calibrated_quality = None;
        self.generic_quality = None;
        if !self.lossless {
            self.rebuild_lossy();
        }
        self
    }

    /// Enable or disable noise synthesis for lossy encoding.
    ///
    /// When enabled, the encoder synthesizes film-grain-like noise to
    /// mask compression artifacts at low bitrates.
    pub fn with_noise(mut self, enable: bool) -> Self {
        self.noise = enable;
        if !self.lossless {
            self.rebuild_lossy();
        }
        self
    }

    /// Access the underlying lossy config for codec-specific tuning.
    pub fn lossy_config(&self) -> Option<&LossyConfig> {
        match &self.mode {
            JxlEncMode::Lossy(c) => Some(c),
            JxlEncMode::Lossless(_) => None,
        }
    }

    /// Access the underlying lossless config for codec-specific tuning.
    pub fn lossless_config(&self) -> Option<&LosslessConfig> {
        match &self.mode {
            JxlEncMode::Lossless(c) => Some(c),
            JxlEncMode::Lossy(_) => None,
        }
    }

    /// Fail-fast validation of the configured encoder parameters.
    ///
    /// Encoder setters such as [`with_distance`](Self::with_distance) and
    /// [`with_generic_effort`](zencodec::encode::EncoderConfig::with_generic_effort)
    /// already clamp out-of-range values silently, which suits one-off
    /// encode calls but hides typos in batch jobs that fan a single
    /// config out across many encodes. `validate()` returns
    /// [`Err`](crate::ValidationError) for the same out-of-range inputs
    /// the setters silently accept, letting callers fail fast.
    ///
    /// Validates:
    /// - `generic_quality` in `0.0..=100.0` (and not NaN)
    /// - `distance_override` in `0.0..=25.0` (and not NaN)
    /// - `effort` in `1..=10`
    /// - `noise` is not combined with lossless mode (noise synthesis
    ///   is a lossy-VarDCT feature; under the modular path it would
    ///   be a silent no-op, so the combination is rejected rather
    ///   than remapped)
    ///
    /// The opaque `gain_map` payload is not parsed here — its validity
    /// surfaces during encode.
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        crate::validate::check_optional_f32_range(
            self.generic_quality,
            &crate::validate::GENERIC_QUALITY_RANGE,
            |value, valid| crate::ValidationError::GenericQualityOutOfRange { value, valid },
        )?;
        crate::validate::check_optional_f32_range(
            self.distance_override,
            &crate::validate::DISTANCE_RANGE,
            |value, valid| crate::ValidationError::DistanceOutOfRange { value, valid },
        )?;
        crate::validate::check_optional_i32_range(
            self.effort,
            &crate::validate::EFFORT_RANGE,
            |value, valid| crate::ValidationError::EffortOutOfRange { value, valid },
        )?;
        if self.lossless && self.noise {
            return Err(crate::ValidationError::NoiseInLosslessMode);
        }
        Ok(())
    }

    /// Rebuild the lossy mode from current quality/distance + effort + noise state.
    fn rebuild_lossy(&mut self) {
        let distance = self
            .distance_override
            .or_else(|| self.calibrated_quality.map(quality_to_distance))
            .unwrap_or(1.0);
        let mut cfg = LossyConfig::new(distance)
            .with_faster_decoding(self.faster_decoding)
            .with_progressive(self.progress)
            .with_epf_level(self.epf_level)
            .with_noise(self.noise)
            .with_alpha_distance(
                self.alpha_quality
                    .map(quality_to_distance)
                    .filter(|&distance| distance > 0.0),
            );
        if let Some(gaborish) = self.gaborish {
            cfg = cfg.with_gaborish(gaborish);
        }
        if let Some(effort) = self.configured_native_effort() {
            cfg = cfg.with_effort(effort);
        }
        self.mode = JxlEncMode::Lossy(cfg);
    }

    fn rebuild_lossless(&mut self) {
        let mut cfg = LosslessConfig::default().with_faster_decoding(self.faster_decoding);
        if let Some(effort) = self.configured_native_effort() {
            cfg = cfg.with_effort(effort);
        }
        self.mode = JxlEncMode::Lossless(cfg);
    }

    fn configured_native_effort(&self) -> Option<u8> {
        self.effort_request
            .and_then(|request| {
                native_for_pixels(request, Effort::ADAPTIVE_REFERENCE_PIXELS, self.lossless)
            })
            .or(self.effort.map(|effort| effort as u8))
    }

    fn rebuild_mode(&mut self) {
        if self.lossless {
            self.rebuild_lossless();
        } else {
            self.rebuild_lossy();
        }
    }

    fn set_generic_quality(mut self, quality: f32) -> Self {
        self.generic_quality = Some(quality);
        self.calibrated_quality = Some(calibrated_jxl_quality(quality));
        if !self.lossless {
            self.rebuild_lossy();
        }
        self
    }

    fn set_lossless(mut self, lossless: bool) -> Self {
        self.lossless = lossless;
        match lossless {
            true => self.rebuild_lossless(),
            false => self.rebuild_lossy(),
        }
        self
    }

    /// Resolve every knob to what the encoder will actually run —
    /// the introspection counterpart of an encode call.
    ///
    /// There is no second resolution implementation that could
    /// drift: the values are read off the **same**
    /// `LossyConfig`/`LosslessConfig` object the encode path
    /// consumes (the mode is rebuilt by every setter, so it already
    /// reflects quality→distance calibration, effort clamping, and
    /// upstream defaults). What this plan does NOT report is the
    /// effort→tool resolution inside jxl-encoder (which DCT classes,
    /// tree knobs, etc. an effort level enables) — that lives in
    /// jxl-encoder's `EffortProfile` and is deliberately not
    /// duplicated here; override it per-knob via the `__expert`
    /// internal-params types instead.
    ///
    /// Static plans report only what is statically knowable:
    /// content-dependent encoder decisions (auto EPF strength, auto
    /// resampling at high distance, noise modelling) are not
    /// guessed.
    #[cfg(feature = "__expert")]
    pub fn resolve_plan(&self) -> JxlEncodePlan {
        let container_forced = self.gain_map.is_some();
        match &self.mode {
            JxlEncMode::Lossy(c) => JxlEncodePlan::Lossy(LossyPlan {
                distance: c.distance(),
                distance_source: if self.distance_override.is_some() {
                    DistanceSource::Override
                } else if self.calibrated_quality.is_some() {
                    DistanceSource::CalibratedQuality
                } else {
                    DistanceSource::Default
                },
                generic_quality: self.generic_quality,
                calibrated_native_quality: self.calibrated_quality,
                effort: c.effort(),
                noise: c.noise(),
                container_forced,
            }),
            JxlEncMode::Lossless(c) => {
                let mut inert_knobs = Vec::new();
                if self.noise {
                    inert_knobs.push("noise");
                }
                if self.distance_override.is_some() {
                    inert_knobs.push("distance_override");
                }
                if self.generic_quality.is_some() {
                    inert_knobs.push("generic_quality");
                }
                JxlEncodePlan::Lossless(LosslessPlan {
                    effort: c.effort(),
                    container_forced,
                    inert_knobs,
                })
            }
        }
    }
}

/// Where a [`LossyPlan`]'s resolved distance came from.
#[cfg(feature = "__expert")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistanceSource {
    /// [`JxlEncoderConfig::with_distance`] — calibration bypassed.
    Override,
    /// `with_generic_quality` through the
    /// `calibrated_jxl_quality` → `quality_to_distance` chain.
    CalibratedQuality,
    /// Neither set: the constructor default (distance 1.0).
    Default,
}

/// Resolved lossy (VarDCT) encode plan. Knobs that are dead on the
/// lossy path do not exist here — mirrors the sweep module's
/// variant discrimination.
#[cfg(feature = "__expert")]
#[derive(Clone, Debug)]
pub struct LossyPlan {
    /// The butteraugli distance the encoder will run with (read off
    /// the stored `LossyConfig`).
    pub distance: f32,
    /// How `distance` was produced.
    pub distance_source: DistanceSource,
    /// The generic quality as given (0–100), when quality-driven.
    pub generic_quality: Option<f32>,
    /// The calibrated JXL-native quality (the intermediate value of
    /// the same chain the encoder ran), when quality-driven.
    pub calibrated_native_quality: Option<f32>,
    /// Resolved effort (upstream default 7 when unset).
    pub effort: u8,
    /// Noise synthesis (live on this path).
    pub noise: bool,
    /// A gain map forces JXL container framing around the
    /// codestream.
    pub container_forced: bool,
}

/// Resolved lossless (modular) encode plan.
#[cfg(feature = "__expert")]
#[derive(Clone, Debug)]
pub struct LosslessPlan {
    /// Resolved effort (upstream default 7 when unset).
    pub effort: u8,
    /// A gain map forces JXL container framing around the
    /// codestream.
    pub container_forced: bool,
    /// Knobs set on the config that are **dead** in lossless mode
    /// (`"noise"`, `"distance_override"`, `"generic_quality"`).
    /// `validate()` rejects the noise case outright; the quality
    /// knobs are tolerated for generic zencodec pipelines that set
    /// quality before toggling lossless, and reported here instead.
    pub inert_knobs: Vec<&'static str>,
}

/// Mode-discriminated resolved encode plan — see
/// [`JxlEncoderConfig::resolve_plan`].
#[cfg(feature = "__expert")]
#[derive(Clone, Debug)]
pub enum JxlEncodePlan {
    /// Lossy VarDCT plan.
    Lossy(LossyPlan),
    /// Lossless modular plan.
    Lossless(LosslessPlan),
}

impl Default for JxlEncoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl zencodec::encode::EncoderConfig for JxlEncoderConfig {
    // Envelope (Pattern B): a generic consumer recovers `ErrorCategory` +
    // codec name through `Dyn*` dispatch. None of this config's methods are
    // fallible, so only the associated type changes; `JxlError` (the detail
    // + category source) flows through the bridge when a fallible boundary
    // method on a downstream type errors.
    type Error = At<zencodec::CodecError>;
    type Job = JxlEncodeJob;

    fn format() -> ImageFormat {
        ImageFormat::Jxl
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        JXL_ENCODE_DESCRIPTORS
    }

    fn capabilities() -> &'static EncodeCapabilities {
        &JXL_ENCODE_CAPS
    }

    fn with_generic_effort(mut self, effort: i32) -> Self {
        self.effort = Some(effort.clamp(1, 10));
        self.effort_request = None;
        self.rebuild_mode();
        self
    }

    fn generic_effort(&self) -> Option<i32> {
        match self.effort_request {
            Some(Effort::Adaptive(_)) => None,
            Some(_) => self.configured_native_effort().map(i32::from),
            None => self.effort,
        }
    }

    fn try_with_effort(mut self, effort: Effort) -> Result<Self, EffortError> {
        self.check_effort(effort)?;
        self.effort = None;
        self.effort_request = Some(effort);
        self.rebuild_mode();
        Ok(self)
    }

    fn check_effort(&self, effort: Effort) -> Result<(), EffortError> {
        self.check_native_effort(effort)
    }

    fn effort(&self) -> Option<Effort> {
        self.effort_request
            .or(self.effort.map(Effort::CodecSpecific))
    }

    fn supported_efforts(&self) -> EffortSupport {
        self.effort_support()
    }

    fn try_with_decode_complexity(
        mut self,
        complexity: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        self.faster_decoding = native_decode_level(complexity)?;
        self.decode_request = Some(complexity);
        self.rebuild_mode();
        Ok(self)
    }

    fn check_decode_complexity(
        &self,
        complexity: DecodeComplexity,
    ) -> Result<(), DecodeComplexityError> {
        native_decode_level(complexity).map(|_| ())
    }

    fn decode_complexity(&self) -> Option<DecodeComplexity> {
        self.decode_request
    }

    fn supported_decode_complexities(&self) -> Cow<'static, [DecodeComplexityOption]> {
        self.decode_options()
    }

    fn with_alpha_quality(mut self, quality: f32) -> Self {
        if !self.lossless && quality.is_finite() && (0.0..=100.0).contains(&quality) {
            self.alpha_quality = Some(quality);
            self.rebuild_lossy();
        }
        self
    }

    fn alpha_quality(&self) -> Option<f32> {
        if self.lossless {
            None
        } else {
            self.alpha_quality
        }
    }

    fn try_with_params(self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        self.apply_params(params, &mut Vec::new())
    }

    fn try_resolve_operating_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        Ok(self.operating_point(image))
    }

    fn try_resolve_operating_point_with(
        &self,
        params: &EncodeParams,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let mut adjustments = Vec::new();
        let configured = self.clone().apply_params(params, &mut adjustments)?;
        let mut point = configured.operating_point(image);
        adjustments.extend_from_slice(point.adjustments());
        point = point.with_adjustments(adjustments);
        if let Some(request) = params.fidelity() {
            point = point.with_requested_fidelity(request);
        }
        if let Some(request) = params
            .effort()
            .or(params.generic_effort().map(Effort::CodecSpecific))
        {
            point = point.with_requested_effort(request);
        }
        if let Some(request) = params.decode_complexity() {
            point = point.with_requested_decode_complexity(request);
        }
        Ok(point)
    }

    /// Honor a [`Fidelity`](zencodec::encode::Fidelity) target as natively
    /// as JPEG XL allows.
    ///
    /// - `Lossless` → modular lossless.
    /// - `Lossy(ApproxButteraugli(d))` → **native** VarDCT butteraugli
    ///   distance (`with_distance`, clamped to `0.0..=25.0`).
    /// - `Lossy(CodecSpecificQuality(q))` → the calibrated jxl quality dial.
    /// - `Lossy(ApproxSsim2(s))` → jxl has no native SSIM2 target, so the
    ///   score is mapped onto the quality dial; `resolved_target_fidelity`
    ///   reports it as `codec_quality`, honest that no SSIM2 convergence
    ///   happened.
    ///
    /// The quality arms clear any prior `with_distance` so the encode and
    /// the resolved report agree under chained calls.
    fn with_fidelity(self, fidelity: zencodec::encode::Fidelity) -> Self {
        use zencodec::encode::{Fidelity, LossyTarget};
        match fidelity {
            Fidelity::Lossless => self.set_lossless(true),
            Fidelity::Lossy(LossyTarget::ApproxButteraugli(distance)) => {
                self.set_lossless(false).with_distance(distance)
            }
            Fidelity::Lossy(LossyTarget::CodecSpecificQuality(q)) => {
                let mut s = self.set_lossless(false);
                s.distance_override = None;
                s.set_generic_quality(q)
            }
            Fidelity::Lossy(LossyTarget::ApproxSsim2(score)) => {
                let mut s = self.set_lossless(false);
                s.distance_override = None;
                s.set_generic_quality(score)
            }
            // `Fidelity` / `LossyTarget` are `#[non_exhaustive]`.
            _ => self.set_lossless(false),
        }
    }

    /// Report what jxl resolved the fidelity to: lossless wins, then a
    /// native butteraugli distance, else the quality dial.
    fn resolved_target_fidelity(&self) -> Option<zencodec::encode::Fidelity> {
        use zencodec::encode::Fidelity;
        if self.lossless {
            return Some(Fidelity::Lossless);
        }
        if let Some(distance) = self.distance_override {
            return Some(Fidelity::butteraugli(distance));
        }
        self.generic_quality.map(Fidelity::codec_quality)
    }

    fn estimate_encode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};
        // Read path and effort from the native config the encoder will use.
        let pixels = image
            .pixels()
            .saturating_mul(u64::from(image.frame_count()));
        let effort = self
            .mode
            .for_pixels(self.effort_request, pixels)
            .native_effort();
        let is_lossless = self.lossless;
        let layout = image.pixel_format().layout();
        let input_bpp = match (layout.order(), layout.sample()) {
            (ChannelOrder::Rgbx | ChannelOrder::Bgrx, SampleType::U8) => 3,
            _ => layout.bytes_per_pixel() as u8,
        };
        match jxl_encoder::estimate_encode(
            image.width(),
            image.height(),
            input_bpp,
            layout.order().has_alpha_slot(),
            is_lossless,
            effort,
        ) {
            Some(e) => {
                let ti = jxl_encoder::encode_threading_info(is_lossless, effort);
                let threading = if cfg!(feature = "parallel") && ti.parallel {
                    ThreadingInformation::parallel(ti.max_useful_threads)
                } else {
                    ThreadingInformation::SERIAL
                };
                // Animation retains the packed frame buffers and deducts them
                // from the cap before native per-frame admission.
                let retained = if image.frame_count() > 1 {
                    pixels.saturating_mul(u64::from(input_bpp))
                } else {
                    0
                };
                let wall_ms = (f64::from(e.time_ms) * f64::from(image.frame_count())) as u64;
                ResourceEstimate::new(e.peak_memory_bytes.saturating_add(retained), wall_ms)
                    .with_peak_memory_bytes_max(e.peak_memory_bytes_max.saturating_add(retained))
                    .with_threading(threading)
                    .at_cores(compute.cores())
            }
            None => ResourceEstimate::conservative(image).at_cores(compute.cores()),
        }
    }

    fn job(self) -> JxlEncodeJob {
        JxlEncodeJob {
            config: self,
            pulse: None,
            limits: None,
            metadata: None,
            policy: EncodePolicy::none(),
            loop_count: None,
        }
    }
}

// ── JxlEncodeJob ────────────────────────────────────────────────────

/// Per-operation encode job for JPEG XL.
pub struct JxlEncodeJob {
    config: JxlEncoderConfig,
    pulse: Option<zencodec::SharedPulse>,
    limits: Option<ResourceLimits>,
    metadata: Option<Metadata>,
    policy: EncodePolicy,
    loop_count: Option<u32>,
}

impl JxlEncodeJob {
    fn row_plan(&self, declaration: &EncodeDeclaration) -> Result<EncodePlan, At<JxlError>> {
        if let Some(pulse) = &self.pulse {
            pulse
                .check()
                .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
        }
        declaration
            .validate_format()
            .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
        declaration
            .validate_exact_depth()
            .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
        let width = declaration.width;
        let height = declaration.height;
        let format = &declaration.pixel_format;
        if width == 0 || height == 0 {
            return Err(whereat::at!(JxlError::InvalidInput("empty canvas".into())));
        }
        if format.layout().sample() != SampleType::U8
            || !matches!(
                format.layout().order(),
                ChannelOrder::Rgbx | ChannelOrder::Bgrx
            )
        {
            JxlEncoder::descriptor_to_layout(format)?;
        }
        if let Some(limits) = &self.limits {
            limits
                .check_dimensions(width, height)
                .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
        }
        let plan =
            EncodePlan::rows(OutputTiming::AT_FINISH).with_retention(InputRetention::FullFrame);
        plan.validate(declaration)
            .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
        Ok(plan)
    }
}

impl zencodec::encode::EncodeJob for JxlEncodeJob {
    type Error = At<zencodec::CodecError>;
    type Enc = JxlEncoder;
    type RowEnc = JxlRowEncoder;
    type AnimationFrameEnc = JxlAnimationFrameEncoder;

    fn with_pulse(mut self, pulse: zencodec::SharedPulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    fn resource_limits(&self) -> Option<ResourceLimits> {
        self.limits
    }

    fn with_unfiltered_metadata(mut self, meta: Metadata) -> Self {
        self.metadata = Some(meta);
        self
    }

    fn try_set_policy(&mut self, policy: EncodePolicy) -> Result<(), UnsupportedOperation> {
        let mut admitted = EncodePolicy::none();
        admitted.color = policy.color;
        // `strict` and any future field added to `EncodePolicy` are not enforced.
        if admitted != policy {
            return Err(UnsupportedOperation::EncodePolicy);
        }
        self.policy = policy;
        Ok(())
    }

    fn with_loop_count(mut self, count: Option<u32>) -> Self {
        self.loop_count = count;
        self
    }

    fn encoder(self) -> Result<JxlEncoder, At<zencodec::CodecError>> {
        // Infallible: no `JxlError` is produced, so the `At<CodecError>`
        // return type is never instantiated here.
        let mode = apply_threads(&self.config.mode, &self.limits);
        Ok(JxlEncoder {
            mode,
            effort_request: self.config.effort_request,
            metadata: self.metadata,
            policy: self.policy,
            limits: self.limits,
            pulse: self.pulse,
            gain_map: self.config.gain_map.clone(),
            pixels_color: None,
            pixels_origin: None,
            pixels_hdr: HdrMetadata::default(),
        })
    }

    fn plan_encode(
        &self,
        declaration: &EncodeDeclaration,
    ) -> Result<EncodePlan, zencodec::encode::BoxedError> {
        self.row_plan(declaration)
            .map_err(|err| alloc::boxed::Box::new(zencodec::CodecError::of(err)) as _)
    }

    fn row_encoder(
        self,
        declaration: &EncodeDeclaration,
    ) -> Result<JxlRowEncoder, At<zencodec::CodecError>> {
        let plan = self
            .row_plan(declaration)
            .map_err(zencodec::CodecError::of)?;
        let mut encoder = zencodec::encode::EncodeJob::encoder(self)?;
        encoder.pixels_color = Some(declaration.pixel_format.color().clone());
        if let Some(metadata) = &declaration.pixel_metadata {
            encoder.pixels_origin = metadata.origin.clone();
            encoder.pixels_hdr = metadata.hdr.clone();
        }
        Ok(JxlRowEncoder {
            encoder,
            plan,
            declaration: declaration.clone(),
            stream: StreamState::Empty,
        })
    }

    fn animation_frame_encoder(self) -> Result<JxlAnimationFrameEncoder, At<zencodec::CodecError>> {
        let loop_count = self.loop_count;
        Ok(JxlAnimationFrameEncoder::from_encoder(
            zencodec::encode::EncodeJob::encoder(self)?,
            loop_count,
        ))
    }
}

// ── JxlEncoder ──────────────────────────────────────────────────────

/// Streaming state for incremental row pushing.
enum StreamState {
    /// No rows pushed yet.
    Empty,
    /// Accumulating raw pixel bytes.
    Accumulating {
        width: u32,
        layout: PixelLayout,
        descriptor: PixelFormat,
        data: Vec<u8>,
        rows_pushed: u32,
    },
}

/// Single-image one-shot JPEG XL encoder.
///
/// Implements [`zencodec::encode::Encoder`]. For incremental row-level
/// encoding, use [`JxlEncodeJob::row_encoder`](zencodec::encode::EncodeJob::row_encoder)
/// which returns a [`JxlRowEncoder`].
pub struct JxlEncoder {
    mode: JxlEncMode,
    effort_request: Option<Effort>,
    metadata: Option<Metadata>,
    policy: EncodePolicy,
    limits: Option<ResourceLimits>,
    /// The job's control; the native encoder polls it for cancellation.
    pulse: Option<zencodec::SharedPulse>,
    gain_map: Option<Arc<GainMapData>>,
    /// The colour the pixel descriptor states, for when the metadata
    /// describes none.
    pixels_color: Option<ColorSpace>,
    pixels_origin: Option<zenpixels::ColorOrigin>,
    pixels_hdr: HdrMetadata,
}

/// Started row-level JPEG XL encoder implementing [`zencodec::encode::RowEncoder`].
pub struct JxlRowEncoder {
    encoder: JxlEncoder,
    plan: zencodec::encode::EncodePlan,
    declaration: EncodeDeclaration,
    stream: StreamState,
}

impl JxlEncoder {
    fn check_row_control(&self) -> Result<(), At<JxlError>> {
        if let Some(pulse) = &self.pulse {
            enough::Stop::check(pulse)
                .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
        }
        Ok(())
    }

    /// Map a PixelFormat to the jxl-encoder PixelLayout.
    fn descriptor_to_layout(desc: &PixelFormat) -> Result<PixelLayout, At<JxlError>> {
        if !desc.layout().packing().is_full() {
            return Err(whereat::at!(JxlError::UnsupportedOperation(
                UnsupportedOperation::PixelFormat
            )));
        }
        let layout = desc.layout().order();
        let ct = desc.layout().sample();
        match (layout, ct) {
            // U8
            (ChannelOrder::Rgb, SampleType::U8) => Ok(PixelLayout::Rgb8),
            (ChannelOrder::Rgba, SampleType::U8) => Ok(PixelLayout::Rgba8),
            (ChannelOrder::Bgra, SampleType::U8) => Ok(PixelLayout::Bgra8),
            (ChannelOrder::Gray, SampleType::U8) => Ok(PixelLayout::Gray8),
            (ChannelOrder::GrayAlpha, SampleType::U8) => Ok(PixelLayout::GrayAlpha8),
            // U16
            (ChannelOrder::Rgb, SampleType::U16) => Ok(PixelLayout::Rgb16),
            (ChannelOrder::Rgba, SampleType::U16) => Ok(PixelLayout::Rgba16),
            (ChannelOrder::Gray, SampleType::U16) => Ok(PixelLayout::Gray16),
            (ChannelOrder::GrayAlpha, SampleType::U16) => Ok(PixelLayout::GrayAlpha16),
            // F32: map explicit transfer functions to jxl-encoder float layouts;
            // ICC-only color spaces (`transfer() == None`) use linear-f32 storage.
            (ChannelOrder::Rgb, SampleType::F32) => match desc.color().transfer() {
                Some(Transfer::Linear) | None => Ok(PixelLayout::RgbLinearF32),
                Some(Transfer::Pq) => Ok(PixelLayout::RgbPqF32),
                Some(Transfer::Hlg(_)) => Ok(PixelLayout::RgbHlgF32),
                Some(Transfer::Bt709) => Ok(PixelLayout::RgbBt709F32),
                Some(_) => Err(whereat::at!(JxlError::UnsupportedOperation(
                    UnsupportedOperation::PixelFormat,
                ))),
            },
            (ChannelOrder::Rgba, SampleType::F32) => match desc.color().transfer() {
                Some(Transfer::Linear) | None => Ok(PixelLayout::RgbaLinearF32),
                Some(Transfer::Pq) => Ok(PixelLayout::RgbaPqF32),
                Some(Transfer::Hlg(_)) => Ok(PixelLayout::RgbaHlgF32),
                Some(Transfer::Bt709) => Ok(PixelLayout::RgbaBt709F32),
                Some(_) => Err(whereat::at!(JxlError::UnsupportedOperation(
                    UnsupportedOperation::PixelFormat,
                ))),
            },
            (ChannelOrder::Gray, SampleType::F32)
                if matches!(desc.color().transfer(), Some(Transfer::Linear) | None) =>
            {
                Ok(PixelLayout::GrayLinearF32)
            }
            (ChannelOrder::GrayAlpha, SampleType::F32)
                if matches!(desc.color().transfer(), Some(Transfer::Linear) | None) =>
            {
                Ok(PixelLayout::GrayAlphaLinearF32)
            }
            _ => Err(whereat::at!(JxlError::UnsupportedOperation(
                UnsupportedOperation::PixelFormat,
            ))),
        }
    }
}

fn default_pixel_color(gray: bool, floating_point: bool) -> ColorSpace {
    let color = if gray {
        ColorSpace::GRAY_SRGB
    } else {
        ColorSpace::SRGB
    };
    color.with_transfer(if floating_point {
        Transfer::Linear
    } else {
        Transfer::Srgb
    })
}

fn strip_diffuse_white(color: &mut ColorSpace) {
    if let ColorSpace::Rgb { diffuse_white, .. }
    | ColorSpace::RgbCustom { diffuse_white, .. }
    | ColorSpace::Gray { diffuse_white, .. } = color
    {
        // The luminance envelope belongs to HDR metadata.
        *diffuse_white = None;
    }
}

enum JxlColorCarrier<'a> {
    Default,
    Native(jxl_encoder::ColorEncoding),
    Icc(Cow<'a, [u8]>),
}

impl JxlEncoder {
    fn build_jxl_metadata<'a>(
        &'a self,
        icc: Option<&'a [u8]>,
        hdr_payload: &'a [u8],
        hdr: HdrMetadata,
    ) -> jxl_encoder::ImageMetadata<'a> {
        let mut metadata = jxl_encoder::ImageMetadata::new();
        if let Some(icc) = icc {
            metadata = metadata.with_icc_profile(icc);
        }
        if let Some(meta) = &self.metadata {
            metadata = metadata.with_orientation(meta.orientation);
            if let Some(exif) = &meta.exif {
                metadata = metadata.with_exif(exif.strip_prefix(b"Exif\0\0").unwrap_or(exif));
            }
            if let Some(xmp) = &meta.xmp {
                metadata = metadata.with_xmp(xmp);
            }
        }
        if !hdr_payload.is_empty() {
            metadata = metadata.with_hcdr_payload(hdr_payload);
        }
        // JXL's native headroom and measured content levels are distinct.
        // Legacy inputs may only carry a peak, which still drives the tone mapping.
        if let Some(peak) = hdr.mastering.map(|m| m.max_luminance).or_else(|| {
            hdr.content_light_level
                .map(|cll| f32::from(cll.max_content_light_level))
        }) && peak > 0.0
        {
            metadata = metadata.with_intensity_target(peak);
        }
        metadata
    }

    fn resolve_jxl_color(&self, layout: PixelLayout) -> Result<JxlColorCarrier<'_>, At<JxlError>> {
        use zencodec::SourceColor;
        use zencodec::color::{ColorEmitPolicy, IccDisposition, resolve_color_emit};
        use zencodec::decode::ColorAuthority;
        use zenpixels_convert::icc_profiles::SynthesizedIcc;

        let gray = Self::layout_is_gray(layout);
        let channel_count = if gray { 1 } else { 3 };
        let mut source = SourceColor::default().with_channel_count(channel_count);
        let metadata_icc = self.metadata.as_ref().and_then(|m| m.icc_profile.as_ref());
        let metadata_cicp = self.metadata.as_ref().and_then(|m| m.cicp);
        let fallback = default_pixel_color(gray, layout.is_f32());
        let mut color = self.pixels_color.clone().unwrap_or(fallback.clone());
        if let Some(icc) = metadata_icc {
            source = source.with_icc_profile(icc.clone());
        }
        // The with_unfiltered_metadata entry point can explicitly supply the color
        // of caller-provided bytes. Checked callers reconcile those claims upstream.
        if let Some(cicp) = metadata_cicp {
            if cicp.matrix_coefficients != 0 || !cicp.full_range {
                return Err(whereat::at!(JxlError::UnsupportedOperation(
                    UnsupportedOperation::PixelFormat,
                )));
            }
            source = source
                .with_cicp(cicp)
                .with_color_authority(ColorAuthority::Cicp);
        }
        let metadata_is_provenance = self.pixels_origin.as_ref().is_some_and(|origin| {
            metadata_cicp.is_some_and(|cicp| origin.cicp() == Some(cicp))
                || metadata_icc.is_some_and(|icc| origin.icc() == Some(icc))
        });
        if !metadata_is_provenance && (metadata_cicp.is_some() || metadata_icc.is_some()) {
            let samples = if gray {
                SampleLayout::GRAY8
            } else {
                SampleLayout::RGB8
            };
            color = zencodec::helpers::pixel_format_for_decoded_pixels(samples, &source, None)
                .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?
                .color()
                .clone();
        } else if let ColorSpace::Icc { profile, .. } = &color {
            source = source.with_icc_profile(profile.clone());
        }
        strip_diffuse_white(&mut color);
        if source.cicp.is_none() {
            source.cicp = color.to_cicp_lossy();
        }
        if metadata_cicp.is_none()
            && source.icc_profile.is_none()
            && color.clone().with_alpha(zenpixels::AlphaMode::None) == fallback
        {
            return Ok(JxlColorCarrier::Default);
        }

        let plan = resolve_color_emit(
            &source,
            &color,
            &JXL_ENCODE_CAPS,
            self.policy.resolve_color(ColorEmitPolicy::Balanced),
        )
        .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
        let color_encoding = plan
            .cicp
            .as_ref()
            .and_then(Self::cicp_to_jxl_color_encoding);
        let icc = match plan.icc {
            IccDisposition::Drop => None,
            IccDisposition::KeepSource => metadata_icc
                .map(|p| Cow::Borrowed(p.as_ref()))
                .or_else(|| source.icc_profile.as_ref().map(|p| Cow::Owned(p.to_vec()))),
            IccDisposition::SynthesizeFrom(cicp) | IccDisposition::SynthesizeGrayFrom(cicp) => {
                let synthesized = if gray {
                    SynthesizedIcc::for_gray_cicp(cicp)
                } else {
                    SynthesizedIcc::for_cicp(cicp)
                };
                match synthesized {
                    SynthesizedIcc::Profile(profile) => Some(profile),
                    SynthesizedIcc::NotNeeded => None,
                    _ => {
                        return Err(whereat::at!(JxlError::UnsupportedOperation(
                            UnsupportedOperation::MetadataRetention,
                        )));
                    }
                }
            }
            _ => {
                return Err(whereat::at!(JxlError::UnsupportedOperation(
                    UnsupportedOperation::MetadataRetention,
                )));
            }
        };
        if let Some(icc) = icc {
            Ok(JxlColorCarrier::Icc(icc))
        } else if let Some(encoding) = color_encoding {
            Ok(JxlColorCarrier::Native(encoding))
        } else if color.with_alpha(zenpixels::AlphaMode::None) == fallback {
            Ok(JxlColorCarrier::Default)
        } else {
            Err(whereat::at!(JxlError::UnsupportedOperation(
                UnsupportedOperation::PixelFormat,
            )))
        }
    }

    /// Whether a pixel layout is grayscale (CICP is RGB-centric and must be
    /// suppressed for gray so [`resolve_jxl_color`](Self::resolve_jxl_color)
    /// keeps the ICC instead of emitting an RGB color description).
    fn layout_is_gray(layout: PixelLayout) -> bool {
        matches!(
            layout,
            PixelLayout::Gray8
                | PixelLayout::Gray16
                | PixelLayout::GrayLinearF32
                | PixelLayout::GrayLinearF16
                | PixelLayout::GrayAlpha8
                | PixelLayout::GrayAlpha16
                | PixelLayout::GrayAlphaLinearF32
                | PixelLayout::GrayAlphaLinearF16
        )
    }

    /// Map a CICP color description to a jxl-encoder enum [`ColorEncoding`],
    /// when the primaries and transfer are both expressible in JXL's enums
    /// (else `None` → keep the ICC). Rendering intent defaults to Perceptual
    /// (CICP carries none); `want_icc = false` (the enum is authoritative).
    fn cicp_to_jxl_color_encoding(cicp: &zencodec::Cicp) -> Option<jxl_encoder::ColorEncoding> {
        // jxl-encoder 0.4.0 (#76) privatized `headers`; the color-encoding
        // enums live on the supported crate-root surface.
        use jxl_encoder::{
            ColorEncoding, ColorSpace, Primaries, RenderingIntent, TransferFunction, WhitePoint,
        };
        let primaries = match cicp.color_primaries {
            1 => Primaries::Srgb,
            9 => Primaries::Bt2100,
            11 | 12 => Primaries::P3,
            _ => return None,
        };
        let transfer_function = match cicp.transfer_characteristics {
            1 => TransferFunction::Bt709,
            8 => TransferFunction::Linear,
            13 => TransferFunction::Srgb,
            16 => TransferFunction::Pq,
            17 => TransferFunction::Dci,
            18 => TransferFunction::Hlg,
            _ => return None,
        };
        // CICP primaries 11 = DCI-P3 (DCI white); 12 = Display-P3 (D65).
        let white_point = if cicp.color_primaries == 11 {
            WhitePoint::Dci
        } else {
            WhitePoint::D65
        };
        Some(ColorEncoding {
            color_space: ColorSpace::Rgb,
            white_point,
            custom_white_point: None,
            primaries,
            custom_primaries: None,
            transfer_function,
            rendering_intent: RenderingIntent::Relative,
            want_icc: false,
            gamma: None,
        })
    }

    /// Check ResourceLimits dimension caps (max_width / max_height /
    /// max_pixels) against the given dimensions.
    ///
    /// The memory cap (`ResourceLimits::max_memory_bytes`) is deliberately
    /// NOT checked here. The old `w*h*bpp` input-buffer arm was dishonest
    /// versus the encoder's true peak working set (tens to hundreds of
    /// bytes per pixel, not `bpp`). The cap is forwarded to jxl-encoder
    /// instead (see [`to_jxl_encode_limits`]), whose calibrated
    /// `encode_preflight` performs the honest size/effort/path/thread-aware
    /// admission check and walks the thread count down to fit the budget.
    /// The core's estimate includes the input buffer, so every encode the
    /// old arm rejected is still rejected — this is strictly more
    /// enforcement, not less.
    fn check_limits(&self, width: u32, height: u32) -> Result<(), At<JxlError>> {
        if let Some(ref limits) = self.limits {
            limits
                .check_dimensions(width, height)
                .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
        }
        Ok(())
    }

    /// Check encoded output size against `max_output_bytes`.
    fn check_encoded_output_size(&self, encoded: &[u8]) -> Result<(), At<JxlError>> {
        if let Some(ref limits) = self.limits {
            limits
                .check_output_size(encoded.len() as u64)
                .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
        }
        Ok(())
    }

    /// Encode pixel data using the encode_request API with metadata + stop support.
    fn encode_with_metadata(
        &self,
        data: &[u8],
        width: u32,
        height: u32,
        layout: PixelLayout,
    ) -> Result<Vec<u8>, At<JxlError>> {
        let carrier = self.resolve_jxl_color(layout)?;
        let icc = match &carrier {
            JxlColorCarrier::Icc(icc) => Some(icc.as_ref()),
            _ => None,
        };
        let hdr = self.metadata.as_ref().map_or_else(
            || self.pixels_hdr.clone(),
            |meta| {
                HdrMetadata::new(
                    meta.content_light_level
                        .or(self.pixels_hdr.content_light_level),
                    meta.mastering_display.or(self.pixels_hdr.mastering),
                )
            },
        );
        let (hdr_bytes, hdr_len) = crate::hdr::encode(hdr.clone()).ok_or_else(|| {
            whereat::at!(JxlError::InvalidInput(
                "HDR mastering display is outside the hCdR grid".into()
            ))
        })?;
        let jxl_meta = self.build_jxl_metadata(icc, &hdr_bytes[..hdr_len], hdr);

        // Thread the caller's memory budget AND allocation preference into
        // the encoder (see `to_jxl_encode_limits`). The budget drives
        // jxl-encoder's honest pre-flight admission + thread walk-down;
        // without it the core applies its path-aware default cap (4 GiB
        // lossy / 8 GiB lossless), which large trusted batch encodes
        // (≳50 MP lossy) blow through unless the caller's raised
        // `ResourceLimits::max_memory_bytes` is forwarded here.
        let jxl_limits = to_jxl_encode_limits(&self.limits);

        let encode = |req: jxl_encoder::EncodeRequest<'_>| -> Result<Vec<u8>, At<JxlError>> {
            let req = if let JxlColorCarrier::Native(encoding) = &carrier {
                req.with_color_encoding(encoding.clone())
            } else {
                req
            };
            let req = req.with_metadata(&jxl_meta);
            let req = if let Some(ref lim) = jxl_limits {
                req.with_limits(lim)
            } else {
                req
            };
            let req = if let Some(ref pulse) = self.pulse {
                req.with_stop(pulse)
            } else {
                req
            };
            req.encode(data).map_err_at(JxlError::Encode)
        };

        let pixels = u64::from(width) * u64::from(height);
        match self.mode.for_pixels(self.effort_request, pixels).as_ref() {
            JxlEncMode::Lossy(cfg) => encode(cfg.encode_request(width, height, layout)),
            JxlEncMode::Lossless(cfg) => encode(cfg.encode_request(width, height, layout)),
        }
    }

    /// If a gain map is configured, wrap the encoded JXL with a `jhgm` box.
    ///
    /// Bare codestreams are wrapped in a container first. Container-format
    /// output gets the jhgm box appended.
    fn maybe_attach_gain_map(&self, encoded: Vec<u8>) -> Result<Vec<u8>, At<JxlError>> {
        match &self.gain_map {
            Some(gm) => jxl_encoder::append_gain_map_box(&encoded, &gm.jhgm_payload)
                .map_err(|e| whereat::at!(JxlError::Encode(e))),
            None => Ok(encoded),
        }
    }
}

impl zencodec::encode::Encoder for JxlEncoder {
    type Error = At<zencodec::CodecError>;

    fn reject(op: UnsupportedOperation) -> At<zencodec::CodecError> {
        // Bridge a bare native value into the envelope (see
        // `From<JxlError> for At<CodecError>`).
        JxlError::from(op).into()
    }

    fn encode(mut self, pixels: PixelView<'_>) -> Result<EncodeOutput, At<zencodec::CodecError>> {
        self.pixels_color = Some(pixels.format().color().clone());
        self.pixels_origin = pixels.origin().cloned();
        self.pixels_hdr = pixels.hdr();
        // The fallible body stays `At<JxlError>` (internal `?` sites
        // untouched); convert once at the boundary, preserving the trace.
        (move || -> Result<EncodeOutput, At<JxlError>> {
            let width = pixels.width();
            let height = pixels.height();

            // Rgbx8 / Bgrx8: byte 3 is undefined padding — strip to 3-channel RGB
            // so the encoder doesn't treat the padding as alpha.
            let pf = pixels.format().layout().order();
            if pixels.format().layout().sample() == SampleType::U8
                && matches!(pf, ChannelOrder::Rgbx | ChannelOrder::Bgrx)
            {
                self.check_limits(width, height)?;
                let raw = pixels
                    .to_contiguous_bytes()
                    .map_err(|error| whereat::at!(JxlError::OutOfMemory(error.to_string())))?;
                let mut rgb =
                    alloc::vec::Vec::with_capacity((width as usize) * (height as usize) * 3);
                if matches!(pf, ChannelOrder::Rgbx) {
                    for px in raw.as_chunks::<4>().0.iter() {
                        rgb.extend_from_slice(&[px[0], px[1], px[2]]);
                    }
                } else {
                    // Bgrx8: swap B↔R while stripping.
                    for px in raw.as_chunks::<4>().0.iter() {
                        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                    }
                }
                let encoded = self.encode_with_metadata(&rgb, width, height, PixelLayout::Rgb8)?;
                let encoded = self.maybe_attach_gain_map(encoded)?;
                self.check_encoded_output_size(&encoded)?;
                return Ok(EncodeOutput::new(encoded, ImageFormat::Jxl)
                    .with_mime_type("image/jxl")
                    .with_extension("jxl"));
            }

            let layout = Self::descriptor_to_layout(pixels.format())?;
            self.check_limits(width, height)?;

            let data = pixels
                .to_contiguous_bytes()
                .map_err(|error| whereat::at!(JxlError::OutOfMemory(error.to_string())))?;
            let encoded = self.encode_with_metadata(&data, width, height, layout)?;
            let encoded = self.maybe_attach_gain_map(encoded)?;
            self.check_encoded_output_size(&encoded)?;

            Ok(EncodeOutput::new(encoded, ImageFormat::Jxl)
                .with_mime_type("image/jxl")
                .with_extension("jxl"))
        })()
        .map_err(zencodec::CodecError::of)
    }
}

impl zencodec::encode::RowEncoder for JxlRowEncoder {
    type Error = At<zencodec::CodecError>;

    fn reject(op: UnsupportedOperation) -> At<zencodec::CodecError> {
        JxlError::from(op).into()
    }

    fn plan(&self) -> &zencodec::encode::EncodePlan {
        &self.plan
    }

    fn push_rows(&mut self, rows: PixelView<'_>) -> Result<(), At<zencodec::CodecError>> {
        (move || -> Result<(), At<JxlError>> {
            let desc = rows.format();
            let width = rows.width();
            let num_rows = rows.height();

            self.encoder.check_row_control()?;
            let previous = match &self.stream {
                StreamState::Empty => 0,
                StreamState::Accumulating {
                    width: prior_width,
                    descriptor,
                    rows_pushed,
                    ..
                } => {
                    if *prior_width != width || descriptor != desc {
                        return Err(whereat::at!(JxlError::InvalidInput(
                            "row dimensions or descriptor changed".into()
                        )));
                    }
                    *rows_pushed
                }
            };
            let total = previous
                .checked_add(num_rows)
                .ok_or_else(|| whereat::at!(JxlError::InvalidInput("row count overflow".into())))?;
            if width != self.declaration.width
                || total > self.declaration.height
                || &self.declaration.pixel_format != desc
            {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "rows differ from declared canvas".into()
                )));
            }
            self.encoder.check_limits(width, total)?;
            if let Some(limits) = &self.encoder.limits {
                let bytes = u64::from(width)
                    .checked_mul(u64::from(total))
                    .and_then(|n| n.checked_mul(desc.layout().bytes_per_pixel() as u64))
                    .ok_or_else(|| {
                        whereat::at!(JxlError::OutOfMemory("row capacity overflow".into()))
                    })?;
                limits
                    .check_memory(bytes)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }

            if let Some(exact) = self.declaration.exact_depth
                && !exact
                    .holds_for(&rows)
                    .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?
            {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "samples contradict the declared exact depth".into()
                )));
            }

            // Rgbx8 / Bgrx8: strip padding byte and coerce to Rgb8 in the
            // accumulated buffer, then treat the stream as Rgb8 internally.
            let pf = desc.layout().order();
            let (layout, bytes_cow): (PixelLayout, alloc::borrow::Cow<'_, [u8]>) =
                if desc.layout().sample() == SampleType::U8
                    && matches!(pf, ChannelOrder::Rgbx | ChannelOrder::Bgrx)
                {
                    let raw = rows
                        .to_contiguous_bytes()
                        .map_err(|error| whereat::at!(JxlError::OutOfMemory(error.to_string())))?;
                    let mut rgb =
                        alloc::vec::Vec::with_capacity((width as usize) * (num_rows as usize) * 3);
                    if matches!(pf, ChannelOrder::Rgbx) {
                        for px in raw.as_chunks::<4>().0.iter() {
                            rgb.extend_from_slice(&[px[0], px[1], px[2]]);
                        }
                    } else {
                        for px in raw.as_chunks::<4>().0.iter() {
                            rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                        }
                    }
                    (PixelLayout::Rgb8, alloc::borrow::Cow::Owned(rgb))
                } else {
                    (
                        JxlEncoder::descriptor_to_layout(desc)?,
                        rows.to_contiguous_bytes().map_err(|error| {
                            whereat::at!(JxlError::OutOfMemory(error.to_string()))
                        })?,
                    )
                };
            let bytes: &[u8] = &bytes_cow;

            match &mut self.stream {
                StreamState::Empty => {
                    let mut data = Vec::new();
                    data.try_reserve(bytes.len()).map_err(|_| {
                        whereat::at!(JxlError::OutOfMemory("row accumulation".into()))
                    })?;
                    data.extend_from_slice(bytes);
                    self.stream = StreamState::Accumulating {
                        width,
                        layout,
                        descriptor: desc.clone(),
                        data,
                        rows_pushed: num_rows,
                    };
                }
                StreamState::Accumulating {
                    data, rows_pushed, ..
                } => {
                    data.try_reserve(bytes.len()).map_err(|_| {
                        whereat::at!(JxlError::OutOfMemory("row accumulation".into()))
                    })?;
                    data.extend_from_slice(bytes);
                    *rows_pushed = total;
                }
            }
            self.encoder.pixels_color = Some(desc.color().clone());
            Ok(())
        })()
        .map_err(zencodec::CodecError::of)
    }

    fn finish_output(
        self,
    ) -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, At<zencodec::CodecError>> {
        (move || -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, At<JxlError>> {
            self.encoder.check_row_control()?;
            let StreamState::Accumulating {
                width,
                layout,
                ref data,
                rows_pushed,
                ..
            } = self.stream
            else {
                // Calling `finish()` before any rows were pushed is an
                // out-of-sequence call, not a bad parameter value.
                return Err(whereat::at!(JxlError::InvalidState(
                    "finish: no rows were pushed".into(),
                )));
            };

            if rows_pushed != self.declaration.height {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "incomplete declared canvas".into()
                )));
            }
            self.encoder.check_limits(width, rows_pushed)?;

            let encoded = self
                .encoder
                .encode_with_metadata(data, width, rows_pushed, layout)?;
            let encoded = self.encoder.maybe_attach_gain_map(encoded)?;
            self.encoder.check_encoded_output_size(&encoded)?;

            Ok(zencodec::output_patch::OutputFinish::forward(
                EncodeOutput::new(encoded, ImageFormat::Jxl)
                    .with_mime_type("image/jxl")
                    .with_extension("jxl"),
            ))
        })()
        .map_err(zencodec::CodecError::of)
    }
}

mod animation;
pub use animation::JxlAnimationFrameEncoder;
