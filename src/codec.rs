//! zencodec trait implementations for JPEG XL.
//!
//! Thin adapter layer over the native `zenjxl` encode/decode API.
//!
//! # Trait mapping
//!
//! | zencodec | zenjxl adapter |
//! |----------------|----------------|
//! | `EncoderConfig` | [`JxlEncoderConfig`] |
//! | `EncodeJob` | [`JxlEncodeJob`] |
//! | `Encoder` | [`JxlEncoder`] |
//! | `AnimationFrameEncoder` | [`JxlAnimationFrameEncoder`] |
//! | `DecoderConfig` | [`JxlDecoderConfig`] |
//! | `DecodeJob<'a>` | [`JxlDecodeJob`] |
//! | `Decode` | [`JxlDecoder`] |
//! | `AnimationFrameDecoder` | [`JxlAnimationFrameDecoder`] |

#[cfg(any(feature = "encode", feature = "decode"))]
use alloc::sync::Arc;
#[cfg(any(feature = "encode", feature = "decode"))]
use zencodec::ImageFormat;
#[cfg(any(feature = "encode", feature = "decode"))]
use zenpixels::PixelFormat;

#[cfg(any(feature = "encode", feature = "decode"))]
const GRAY_SRGB_ALPHA: zenpixels::ColorSpace = zenpixels::ColorSpace::gray(
    zenpixels::Transfer::Srgb,
    zenpixels::SignalRange::Full,
    zenpixels::AlphaMode::Straight,
    None,
);

#[cfg(any(feature = "encode", feature = "decode"))]
const GRAY_LINEAR_ALPHA: zenpixels::ColorSpace = zenpixels::ColorSpace::gray(
    zenpixels::Transfer::Linear,
    zenpixels::SignalRange::Full,
    zenpixels::AlphaMode::Straight,
    None,
);

#[cfg(any(feature = "encode", feature = "decode"))]
use crate::error::JxlError;
#[cfg(feature = "encode")]
use whereat::ResultAtExt;

#[cfg(any(feature = "encode", feature = "decode"))]
type At<E> = whereat::At<E>;

#[cfg(feature = "encode")]
use jxl_encoder::{calibrated_jxl_quality, quality_to_distance};

// ── Encoding ────────────────────────────────────────────────────────────────

#[cfg(feature = "encode")]
mod encoding {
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
    pub(super) fn to_jxl_encode_limits(
        limits: &Option<ResourceLimits>,
    ) -> Option<jxl_encoder::Limits> {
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
            // Read path + effort off the resolved mode — the same
            // `LossyConfig`/`LosslessConfig` the encode consumes (rebuilt by
            // every setter, so it already reflects quality→distance
            // calibration, effort clamping, and upstream defaults).
            let pixels = image
                .pixels()
                .saturating_mul(u64::from(image.frame_count()));
            let effort = self
                .mode
                .for_pixels(self.effort_request, pixels)
                .native_effort();
            let is_lossless = self.lossless;
            let descriptor = image.pixel_format();
            let input_bpp = descriptor.layout().bytes_per_pixel() as u8;
            let has_alpha = descriptor.layout().order().has_alpha_slot();
            match jxl_encoder::estimate_encode(
                image.width(),
                image.height(),
                input_bpp,
                has_alpha,
                is_lossless,
                effort,
            ) {
                Some(e) => {
                    let ti = jxl_encoder::encode_threading_info(is_lossless, effort);
                    let threading = if ti.parallel {
                        ThreadingInformation::parallel(ti.max_useful_threads)
                    } else {
                        ThreadingInformation::SERIAL
                    };
                    ResourceEstimate::new(e.peak_memory_bytes, e.time_ms as u64)
                        .with_peak_memory_bytes_max(e.peak_memory_bytes_max)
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

        fn animation_frame_encoder(
            self,
        ) -> Result<JxlAnimationFrameEncoder, At<zencodec::CodecError>> {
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

        fn resolve_jxl_color(
            &self,
            layout: PixelLayout,
        ) -> Result<JxlColorCarrier<'_>, At<JxlError>> {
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

        fn encode(
            mut self,
            pixels: PixelView<'_>,
        ) -> Result<EncodeOutput, At<zencodec::CodecError>> {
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
                    let encoded =
                        self.encode_with_metadata(&rgb, width, height, PixelLayout::Rgb8)?;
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
                let total = previous.checked_add(num_rows).ok_or_else(|| {
                    whereat::at!(JxlError::InvalidInput("row count overflow".into()))
                })?;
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
                    limits.check_memory(bytes).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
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
                        let raw = rows.to_contiguous_bytes().map_err(|error| {
                            whereat::at!(JxlError::OutOfMemory(error.to_string()))
                        })?;
                        let mut rgb = alloc::vec::Vec::with_capacity(
                            (width as usize) * (num_rows as usize) * 3,
                        );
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
        ) -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, At<zencodec::CodecError>>
        {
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

                let encoded =
                    self.encoder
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

    // ── JxlAnimationFrameEncoder ──────────────────────────────────────────────

    /// Animation JPEG XL encoder.
    ///
    /// Buffers input frames with exact rational clock planning (`tps_numerator`
    /// `1..=2^30`, `tps_denominator` `1..=1024`), cumulative admission checks
    /// (`max_frames`, `max_total_pixels`, `max_animation_ms`, `max_memory`,
    /// `max_output_bytes`), and per-row stop polling, then encodes through
    /// `jxl-encoder`'s `EncodeRequest::encode_animation` with full color
    /// signaling (CICP/ICC), HDR (`hCdR`/intensity target), EXIF/XMP metadata,
    /// subtracted memory budget, and combined job/call cancellation.
    pub struct JxlAnimationFrameEncoder {
        encoder: JxlEncoder,
        declaration: Option<(u32, u32, PixelFormat, Option<u32>)>,
        loop_count: Option<u32>,
        /// Duration per frame in ticks of `tps_numerator / tps_denominator`.
        frames: Vec<u32>,
        tps_numerator: u32,
        tps_denominator: u32,
        timing: zencodec::animation::TimingQuantizer,
        /// Raw pixel data for each frame (owned tightly packed copies).
        pixel_data: Vec<Vec<u8>>,
        /// Total accumulated pixel data in bytes (for memory limit checking).
        accumulated_bytes: u64,
        width: u32,
        height: u32,
        layout: Option<PixelLayout>,
        first_format: Option<PixelFormat>,
        first_origin: Option<zenpixels::ColorOrigin>,
        first_hdr: HdrMetadata,
    }

    impl JxlAnimationFrameEncoder {
        fn from_encoder(encoder: JxlEncoder, loop_count: Option<u32>) -> Self {
            Self {
                encoder,
                declaration: None,
                loop_count,
                frames: Vec::new(),
                tps_numerator: 1,
                tps_denominator: 1,
                timing: zencodec::animation::TimingQuantizer::new(1000, u64::from(u32::MAX))
                    .expect("valid millisecond clock"),
                pixel_data: Vec::new(),
                accumulated_bytes: 0,
                width: 0,
                height: 0,
                layout: None,
                first_format: None,
                first_origin: None,
                first_hdr: HdrMetadata::default(),
            }
        }

        /// Choose an exact native clock fitting the bitstream (`tps_numerator`
        /// in `1..=2^30`, `tps_denominator` in `1..=1024`, frame duration in
        /// `1..=u32::MAX`). Plans all rescaling atomically before accepting input.
        /// Zero denotes a native helper frame and is rejected for displayed frames.
        fn plan_clock(
            &self,
            duration: zencodec::animation::FrameDuration,
        ) -> Option<(u32, u32, u32, u32)> {
            fn gcd(mut a: u128, mut b: u128) -> u128 {
                while b != 0 {
                    (a, b) = (b, a % b);
                }
                a
            }
            if duration.numerator() == 0 {
                return None;
            }
            let incoming_den = u128::from(duration.denominator());
            let (common_den, old_num, incoming_num, common_num) = if self.frames.is_empty() {
                let numerator = u128::from(duration.numerator());
                (incoming_den, numerator, numerator, numerator)
            } else {
                let old_den = u128::from(self.tps_numerator);
                let common_den =
                    (old_den / gcd(old_den, incoming_den)).checked_mul(incoming_den)?;
                let old_num = u128::from(self.tps_denominator).checked_mul(common_den / old_den)?;
                let incoming_num =
                    u128::from(duration.numerator()).checked_mul(common_den / incoming_den)?;
                (
                    common_den,
                    old_num,
                    incoming_num,
                    gcd(old_num, incoming_num),
                )
            };
            let reduce = gcd(common_num, common_den);
            let clock_num = common_den / reduce;
            if clock_num == 0 || clock_num > (1u128 << 30) {
                return None;
            }
            // Split a large tick period into a representable denominator
            // (`1..=1024`) and more ticks, admitting durations > `u32::MAX` s.
            let period_num = common_num / reduce;
            let clock_den = (1..=period_num.min(1024))
                .rev()
                .find(|d| period_num.is_multiple_of(*d))?;
            let tick_units = clock_den * reduce;
            let factor = u32::try_from(old_num / tick_units).ok()?;
            for &ticks in &self.frames {
                ticks.checked_mul(factor)?;
            }
            let incoming_ticks = u32::try_from(incoming_num / tick_units).ok()?;
            if incoming_ticks == 0 {
                return None;
            }
            Some((clock_num as u32, clock_den as u32, factor, incoming_ticks))
        }

        fn push_frame_planned(
            &mut self,
            pixels: PixelView<'_>,
            clock_plan: (u32, u32, u32, u32),
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), At<zencodec::CodecError>> {
            let (clock_num, clock_den, previous_factor, ticks) = clock_plan;
            (move || -> Result<(), At<JxlError>> {
                let combined_stop;
                let active_stop: Option<&dyn Stop> = match (self.encoder.pulse.as_ref(), pulse) {
                    (Some(retained), Some(step)) => {
                        combined_stop = zencodec::how_far::WithStop::borrowed(step, retained);
                        Some(&combined_stop)
                    }
                    (Some(retained), None) => Some(retained),
                    (None, Some(step)) => Some(step),
                    (None, None) => None,
                };
                let check_stop = || -> Result<(), At<JxlError>> {
                    if let Some(s) = active_stop {
                        s.check()
                            .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
                    }
                    Ok(())
                };
                check_stop()?;

                if let Some((width, height, format, count)) = &self.declaration
                    && (pixels.width() != *width
                        || pixels.height() != *height
                        || pixels.format() != format
                        || count.is_some_and(|n| self.frames.len() >= n as usize))
                {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "frame differs from the animation declaration".into()
                    )));
                }

                let desc = pixels.format();
                let w = pixels.width();
                let h = pixels.height();
                if w == 0
                    || h == 0
                    || desc
                        .color()
                        .range()
                        .is_some_and(|r| r != zenpixels::SignalRange::Full)
                    || desc.color().alpha() == zenpixels::AlphaMode::Premultiplied
                    || (matches!(self.encoder.mode, JxlEncMode::Lossless(_))
                        && desc.layout().sample() == SampleType::F32)
                {
                    return Err(whereat::at!(JxlError::UnsupportedOperation(
                        UnsupportedOperation::PixelFormat
                    )));
                }
                if matches!(desc.color(), ColorSpace::Untagged { .. })
                    || desc.color().transfer() == Some(Transfer::Unknown)
                {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "animation input needs an explicit color interpretation".into(),
                    )));
                }

                let pf = desc.layout().order();
                let strip_padding = desc.layout().sample() == SampleType::U8
                    && matches!(pf, ChannelOrder::Rgbx | ChannelOrder::Bgrx);
                let layout = if strip_padding {
                    PixelLayout::Rgb8
                } else {
                    JxlEncoder::descriptor_to_layout(desc)?
                };

                if self.pixel_data.is_empty() {
                    if let Some(ref limits) = self.encoder.limits {
                        limits.check_dimensions(w, h).map_err(|e| {
                            whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                        })?;
                    }
                } else if w != self.width || h != self.height {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "animation frame dimensions must match first frame".into(),
                    )));
                } else if self.layout != Some(layout) {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "animation frame pixel layout must match first frame".into(),
                    )));
                } else if self.first_format.as_ref() != Some(desc)
                    || self.first_origin.as_ref() != pixels.origin()
                    || self.first_hdr != pixels.hdr()
                {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "animation frames must share precision and color interpretation".into(),
                    )));
                }

                let count = u32::try_from(self.frames.len())
                    .ok()
                    .and_then(|n| n.checked_add(1))
                    .ok_or_else(|| {
                        whereat::at!(JxlError::InvalidInput(
                            "animation frame count overflow".into()
                        ))
                    })?;
                if let Some(ref limits) = self.encoder.limits {
                    limits.check_frames(count).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
                    limits
                        .check_total_pixels(
                            u64::from(w)
                                .saturating_mul(u64::from(h))
                                .saturating_mul(u64::from(count)),
                        )
                        .map_err(|e| {
                            whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                        })?;
                    let total_ticks: u128 = self
                        .frames
                        .iter()
                        .map(|&v| u128::from(v) * u128::from(previous_factor))
                        .sum::<u128>()
                        + u128::from(ticks);
                    let total_ms = (total_ticks * u128::from(clock_den) * 1000)
                        .div_ceil(u128::from(clock_num));
                    limits
                        .check_animation_ms(u64::try_from(total_ms).unwrap_or(u64::MAX))
                        .map_err(|e| {
                            whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                        })?;
                }

                let frame_bytes = u64::from(w)
                    .checked_mul(u64::from(h))
                    .and_then(|px| px.checked_mul(layout.bytes_per_pixel() as u64))
                    .ok_or_else(|| {
                        whereat::at!(JxlError::InvalidInput("animation size overflow".into()))
                    })?;
                let accumulated_bytes = self
                    .accumulated_bytes
                    .checked_add(frame_bytes)
                    .ok_or_else(|| {
                        whereat::at!(JxlError::InvalidInput("animation size overflow".into()))
                    })?;
                // Check accumulated memory BEFORE allocating the frame buffer.
                if let Some(ref limits) = self.encoder.limits {
                    limits.check_memory(accumulated_bytes).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
                }

                // Atomically validate first-frame color signaling and HDR envelope
                // before mutating encoder state or allocating frame storage.
                if self.pixel_data.is_empty() {
                    let prev_color = self.encoder.pixels_color.replace(desc.color().clone());
                    let prev_origin = self.encoder.pixels_origin.clone();
                    let prev_hdr = self.encoder.pixels_hdr.clone();
                    self.encoder.pixels_origin = pixels.origin().cloned();
                    self.encoder.pixels_hdr = pixels.hdr();
                    let color_check = self.encoder.resolve_jxl_color(layout).map(|_| ());
                    let hdr = self.encoder.metadata.as_ref().map_or_else(
                        || self.encoder.pixels_hdr.clone(),
                        |meta| {
                            HdrMetadata::new(
                                meta.content_light_level
                                    .or(self.encoder.pixels_hdr.content_light_level),
                                meta.mastering_display.or(self.encoder.pixels_hdr.mastering),
                            )
                        },
                    );
                    let hdr_ok = crate::hdr::encode(hdr).is_some();
                    if color_check.is_err() || !hdr_ok {
                        self.encoder.pixels_color = prev_color;
                        self.encoder.pixels_origin = prev_origin;
                        self.encoder.pixels_hdr = prev_hdr;
                        color_check?;
                        return Err(whereat::at!(JxlError::InvalidInput(
                            "HDR mastering display is outside the hCdR grid".into(),
                        )));
                    }
                }

                let frame_bytes_usize = usize::try_from(frame_bytes).map_err(|_| {
                    whereat::at!(JxlError::InvalidInput("frame byte size overflow".into()))
                })?;
                let mut frame_data = Vec::new();
                frame_data
                    .try_reserve_exact(frame_bytes_usize)
                    .map_err(|_| {
                        whereat::at!(JxlError::OutOfMemory("animation allocation failed".into()))
                    })?;
                for y in 0..h {
                    check_stop()?;
                    let row = pixels.row(y);
                    if strip_padding {
                        if matches!(pf, ChannelOrder::Rgbx) {
                            for px in row.as_chunks::<4>().0 {
                                frame_data.extend_from_slice(&px[..3]);
                            }
                        } else {
                            for px in row.as_chunks::<4>().0 {
                                frame_data.extend_from_slice(&[px[2], px[1], px[0]]);
                            }
                        }
                    } else {
                        frame_data.extend_from_slice(row);
                    }
                }
                self.frames.try_reserve(1).map_err(|_| {
                    whereat::at!(JxlError::OutOfMemory("animation allocation failed".into()))
                })?;
                self.pixel_data.try_reserve(1).map_err(|_| {
                    whereat::at!(JxlError::OutOfMemory("animation allocation failed".into()))
                })?;

                self.accumulated_bytes = accumulated_bytes;
                self.width = w;
                self.height = h;
                if self.layout.is_none() {
                    self.layout = Some(layout);
                    self.first_format = Some(desc.clone());
                    self.first_origin = pixels.origin().cloned();
                    self.first_hdr = pixels.hdr();
                }
                for previous in &mut self.frames {
                    *previous *= previous_factor;
                }
                self.pixel_data.push(frame_data);
                self.frames.push(ticks);
                self.tps_numerator = clock_num;
                self.tps_denominator = clock_den;
                Ok(())
            })()
            .map_err(zencodec::CodecError::of)
        }
    }

    impl zencodec::encode::AnimationFrameEncoder for JxlAnimationFrameEncoder {
        type Error = At<zencodec::CodecError>;

        fn reject(op: UnsupportedOperation) -> At<zencodec::CodecError> {
            JxlError::from(op).into()
        }

        fn begin(
            &mut self,
            width: u32,
            height: u32,
            format: PixelFormat,
            frame_count: Option<u32>,
        ) -> Result<zencodec::encode::AnimationOutputTiming, Self::Error> {
            (|| -> Result<_, At<JxlError>> {
                if let Some(pulse) = &self.encoder.pulse {
                    pulse
                        .check()
                        .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
                }
                if self.declaration.is_some() || !self.frames.is_empty() {
                    return Err(whereat::at!(JxlError::InvalidState(
                        "animation already started".into()
                    )));
                }
                if width == 0 || height == 0 || frame_count == Some(0) {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "empty animation".into()
                    )));
                }
                if format.layout().sample() != SampleType::U8
                    || !matches!(
                        format.layout().order(),
                        ChannelOrder::Rgbx | ChannelOrder::Bgrx
                    )
                {
                    JxlEncoder::descriptor_to_layout(&format)?;
                }
                if let Some(limits) = &self.encoder.limits {
                    limits
                        .check_dimensions(width, height)
                        .and_then(|()| limits.check_frames(frame_count.unwrap_or(1)))
                        .map_err(|e| {
                            whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                        })?;
                }
                self.declaration = Some((width, height, format, frame_count));
                Ok(zencodec::encode::AnimationOutputTiming::AT_FINISH)
            })()
            .map_err(zencodec::CodecError::of)
        }

        fn push_frame(
            &mut self,
            pixels: PixelView<'_>,
            duration: zencodec::animation::FrameDuration,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<zencodec::animation::FrameDuration, Self::Error> {
            let mut timing = self.timing.clone();
            let encoded = timing
                .quantize(duration)
                .map_err(|_| Self::reject(UnsupportedOperation::AnimationTiming))?;
            self.push_frame_exact(pixels, encoded, pulse)?;
            self.timing = timing;
            Ok(encoded)
        }

        fn push_frame_exact(
            &mut self,
            pixels: PixelView<'_>,
            duration: zencodec::animation::FrameDuration,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), Self::Error> {
            let plan = self
                .plan_clock(duration)
                .ok_or_else(|| Self::reject(UnsupportedOperation::AnimationTiming))?;
            self.push_frame_planned(pixels, plan, pulse)
        }

        fn finish(
            self,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<EncodeOutput, At<zencodec::CodecError>> {
            (move || -> Result<EncodeOutput, At<JxlError>> {
                let combined_stop;
                let active_stop: Option<&dyn Stop> = match (self.encoder.pulse.as_ref(), pulse) {
                    (Some(retained), Some(step)) => {
                        combined_stop = zencodec::how_far::WithStop::borrowed(step, retained);
                        Some(&combined_stop)
                    }
                    (Some(retained), None) => Some(retained),
                    (None, Some(step)) => Some(step),
                    (None, None) => None,
                };
                if let Some(stop) = active_stop {
                    stop.check()
                        .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
                }
                if let Some((_, _, _, Some(count))) = &self.declaration
                    && self.frames.len() != *count as usize
                {
                    return Err(whereat::at!(JxlError::InvalidInput(
                        "animation frame count differs from the declaration".into()
                    )));
                }

                // Calling `finish()` before any frames were pushed is an
                // out-of-sequence call, not a bad parameter value.
                let layout = self.layout.ok_or_else(|| {
                    whereat::at!(JxlError::InvalidState("no frames pushed".into()))
                })?;

                let animation = AnimationParams {
                    tps_numerator: self.tps_numerator,
                    tps_denominator: self.tps_denominator,
                    num_loops: self.loop_count.unwrap_or(0),
                    ..AnimationParams::default()
                };

                let anim_frames: Vec<AnimationFrame<'_>> = self
                    .pixel_data
                    .iter()
                    .zip(&self.frames)
                    .map(|(data, &duration)| AnimationFrame::new(data, duration))
                    .collect();

                // Subtract already-retained frame buffers from the caller's
                // memory cap before forwarding remaining headroom to jxl-encoder.
                let mut remaining_limits = self.encoder.limits;
                if let Some(limits) = &mut remaining_limits
                    && let Some(bytes) = limits.max_memory_bytes
                {
                    limits.max_memory_bytes = Some(bytes.saturating_sub(self.accumulated_bytes));
                }
                let jxl_limits = to_jxl_encode_limits(&remaining_limits);

                let carrier = self.encoder.resolve_jxl_color(layout)?;
                let icc = match &carrier {
                    JxlColorCarrier::Icc(icc) => Some(icc.as_ref()),
                    _ => None,
                };
                let hdr = self.encoder.metadata.as_ref().map_or_else(
                    || self.encoder.pixels_hdr.clone(),
                    |meta| {
                        HdrMetadata::new(
                            meta.content_light_level
                                .or(self.encoder.pixels_hdr.content_light_level),
                            meta.mastering_display.or(self.encoder.pixels_hdr.mastering),
                        )
                    },
                );
                let (hdr_bytes, hdr_len) = crate::hdr::encode(hdr.clone()).ok_or_else(|| {
                    whereat::at!(JxlError::InvalidInput(
                        "HDR mastering display is outside the hCdR grid".into()
                    ))
                })?;
                let jxl_meta = self
                    .encoder
                    .build_jxl_metadata(icc, &hdr_bytes[..hdr_len], hdr);

                let total_pixels = (u64::from(self.width) * u64::from(self.height))
                    .saturating_mul(self.frames.len() as u64);
                let mode = self
                    .encoder
                    .mode
                    .for_pixels(self.encoder.effort_request, total_pixels);
                let encode_req =
                    |req: jxl_encoder::EncodeRequest<'_>| -> Result<Vec<u8>, At<JxlError>> {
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
                        let req = if let Some(stop) = active_stop {
                            req.with_stop(stop)
                        } else {
                            req
                        };
                        req.encode_animation(&animation, &anim_frames)
                            .map_err_at(JxlError::Encode)
                    };
                let encoded = match mode.as_ref() {
                    JxlEncMode::Lossy(cfg) => {
                        encode_req(cfg.encode_request(self.width, self.height, layout))?
                    }
                    JxlEncMode::Lossless(cfg) => {
                        encode_req(cfg.encode_request(self.width, self.height, layout))?
                    }
                };

                let encoded = self.encoder.maybe_attach_gain_map(encoded)?;
                self.encoder.check_encoded_output_size(&encoded)?;

                Ok(EncodeOutput::new(encoded, ImageFormat::Jxl)
                    .with_mime_type("image/jxl")
                    .with_extension("jxl"))
            })()
            .map_err(zencodec::CodecError::of)
        }
    }
}

// ── Decoding ────────────────────────────────────────────────────────────────

#[cfg(feature = "decode")]
pub(crate) mod decoding {
    use super::*;
    use alloc::borrow::Cow;
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::num::NonZeroU64;

    use alloc::string::ToString;

    use jxl::api::{
        JxlCodestreamLevel, JxlDecoder as NativeJxlDecoder, JxlDecoderOptions, JxlOutputBuffer,
        ProcessingResult, states as jxl_states,
    };
    use zencodec::decode::{
        AnimationFrame, BatchMeta, DecodeCapabilities, DecodeDetails, DecodeOutput, DecodePolicy,
        OutputInfo, OwnedAnimationFrame, RowMetadata, SinkError, StripDimensions, Unsupported,
    };
    use zencodec::errors::CategorizedError;
    use zencodec::{ImageInfo, Orientation, OrientationHint, ResourceLimits, UnsupportedOperation};
    use zenpixels::{ByteStorageMut, Cicp, PixelBuf};

    use enough::Stop;

    use crate::decode::{
        CmsProvider, CodestreamAdmission, DecodedHeaderMeta, HeaderAdmission, JxlInfo, JxlLimits,
        adopt_pixels, alloc_pixel_storage, clamp_f32_buf, clamp_f32_strided,
        configure_decoder_header, decode_frame_to_storage, decode_with_still_admission_and_cms,
        direct_output_buffer_compatible, finish_decoded_frame, hdr_metadata, map_err, probe,
        probe_output_with_cms, probe_output_with_cms_and_loops, read_header_with_stop,
        still_output_orientation,
    };

    #[inline]
    fn is_jxl_stop(err: &At<JxlError>) -> bool {
        matches!(err.error(), JxlError::Cancelled(_))
    }

    /// Determine the decoder `parallel` flag from limits.
    pub(crate) fn policy_to_parallel(limits: &Option<ResourceLimits>) -> Option<bool> {
        limits.as_ref().map(|l| l.threading().is_parallel())
    }

    /// Populate `ImageInfo::gain_map` from a parsed `jhgm` bundle when present,
    /// or `GainMapPresence::Absent` when trailer parsing finished without one.
    pub(crate) fn apply_gain_map_presence(
        info: ImageInfo,
        bundle: Option<&jxl::api::GainMapBundle>,
        container_finished: bool,
    ) -> ImageInfo {
        use zencodec::gainmap::GainMapPresence;
        if let Some(gm) = bundle {
            let gm_info = bundle_to_gain_map_info(gm);
            info.with_gain_map(GainMapPresence::Available(Box::new(gm_info)))
        } else if container_finished {
            info.with_gain_map(GainMapPresence::Absent)
        } else {
            info
        }
    }

    fn bundle_to_gain_map_info(bundle: &jxl::api::GainMapBundle) -> zencodec::gainmap::GainMapInfo {
        use zencodec::gainmap::GainMapInfo;
        let params = zenmeta::gainmap::parse_iso21496_metadata(
            &bundle.metadata,
            zenmeta::gainmap::Iso21496Format::JxlJhgm,
        )
        .unwrap_or_else(|_| {
            zencodec::gainmap::GainMapMetadata::sdr_to_hdr_stops(1.0)
                .expect("1-stop SDR-to-HDR fallback is valid")
        });
        let (width, height, channels) = if let Ok(gm_info) = probe(&bundle.gain_map_codestream) {
            let ch = if gm_info.is_gray { 1u8 } else { 3u8 };
            (gm_info.width, gm_info.height, ch)
        } else {
            (0, 0, 1)
        };
        GainMapInfo::new(params, width, height, channels)
    }

    /// Convert a jxl-rs [`GainMapBundle`] into a zencodec [`GainMapSource`].
    ///
    /// Parses the ISO 21496-1 binary metadata and probes the gain map
    /// codestream for dimensions. Falls back to default metadata / zero
    /// dimensions when parsing or probing fails — the raw codestream is
    /// still preserved for downstream decode.
    fn bundle_to_gain_map_source(
        bundle: jxl::api::GainMapBundle,
    ) -> zencodec::gainmap::GainMapSource {
        let metadata = bundle_to_gain_map_info(&bundle);
        zencodec::gainmap::GainMapSource::new(
            bundle.gain_map_codestream,
            ImageFormat::Jxl,
            metadata,
        )
    }

    /// Attach `GainMapSource` (and, when `surface_components` is true, the
    /// decoded [`zencodec::decode::DecodedGainMap`]) onto [`DecodeDetails`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach_gain_map_extras(
        details: &mut DecodeDetails,
        gm: jxl::api::GainMapBundle,
        surface_components: bool,
        native_limits: Option<&JxlLimits>,
        parallel: Option<bool>,
        stop_arc: Option<Arc<dyn Stop>>,
        step_stop: Option<&dyn Stop>,
        alloc_pref: zencodec::resources::AllocPreference,
        cms: &CmsProvider,
    ) -> Result<(), At<JxlError>> {
        if surface_components {
            let gm_result = decode_with_still_admission_and_cms(
                &gm.gain_map_codestream,
                native_limits,
                &[],
                parallel,
                stop_arc,
                step_stop,
                true,
                false,
                alloc_pref,
                None,
                cms,
            )?;
            let params = zenmeta::gainmap::parse_iso21496_metadata(
                &gm.metadata,
                zenmeta::gainmap::Iso21496Format::JxlJhgm,
            )
            .map_err(|e| whereat::at!(JxlError::MalformedImage(e.to_string())))?;
            let mut source = bundle_to_gain_map_source(gm);
            source.metadata.params = params;
            let mut gm_info = source.metadata.clone();
            let order = gm_result.pixels.format().layout().order();
            let channels = match order {
                zenpixels::ChannelOrder::Gray => 1,
                zenpixels::ChannelOrder::Rgb => 3,
                _ => {
                    return Err(whereat::at!(JxlError::MalformedImage(
                        "jhgm: expected gray or RGB gain samples".into()
                    )));
                }
            };
            gm_info.bit_depth = gm_result.info.bit_depth.unwrap_or(8);
            let gain_pixels = gm_result
                .pixels
                .relabel_color(zenpixels::ColorSpace::untagged(
                    channels,
                    zenpixels::AlphaMode::None,
                ))
                .map_err(|e| whereat::at!(JxlError::MalformedImage(e.to_string())))?;
            let gain = zencodec::decode::DecodedGainMap::try_new(gain_pixels, gm_info)
                .map_err(|e| whereat::at!(JxlError::MalformedImage(e.to_string())))?;
            details.extensions.insert(gain);
            details.extensions.insert(source);
        } else {
            details.extensions.insert(bundle_to_gain_map_source(gm));
        }
        Ok(())
    }

    /// Exact `#![no_std]` `2^stops` in `f32` (bit-exact at integer stops,
    /// `< 1e-7` relative error elsewhere).
    #[cfg(feature = "reconstruct-hdr")]
    pub(super) fn exp2_f32(stops: f32) -> f32 {
        if !stops.is_finite() {
            return if stops.is_sign_positive() {
                f32::INFINITY
            } else {
                0.0
            };
        }
        if stops >= 128.0 {
            return f32::INFINITY;
        }
        if stops <= -150.0 {
            return 0.0;
        }
        let s = f64::from(stops);
        let mut k = s as i32;
        if f64::from(k) > s {
            k -= 1;
        }
        let f = s - f64::from(k);
        let pow2_k = f64::from_bits(((k + 1023) as u64) << 52);
        if f == 0.0 {
            return pow2_k as f32;
        }
        // Degree-10 Taylor polynomial of exp(f * ln(2)) on f in [0, 1):
        // truncation error <= ln(2)^11 / 11! < 4.5e-10 (< 0.004 f32 ULP).
        let x = f * core::f64::consts::LN_2;
        let p = 1.0
            + x * (1.0
                + x * (0.5
                    + x * (1.0 / 6.0
                        + x * (1.0 / 24.0
                            + x * (1.0 / 120.0
                                + x * (1.0 / 720.0
                                    + x * (1.0 / 5040.0
                                        + x * (1.0 / 40320.0
                                            + x * (1.0 / 362_880.0
                                                + x * (1.0 / 3_628_800.0))))))))));
        (pow2_k * p) as f32
    }

    /// Apply a jhgm gain map to the decoded base (`GainMapRender::ReconstructHdr`).
    ///
    /// jhgm bundles come in two directions (ISO 21496-1 headrooms decide):
    /// the JXL-typical HDR-base bundle (alternate is SDR) needs nothing — the
    /// decoded base already IS the HDR rendition with its own signaling — while
    /// an SDR-base bundle (Adobe-style) gets the gain map applied via
    /// `zenpixels-convert` (`gainmap` feature) into linear f32 (or f16 when
    /// preferred) RGBA.
    /// `None` target reconstructs at the gain map's encoded maximum
    /// (`alternate_hdr_headroom` is log2 of the alternate/SDR peak ratio).
    /// Malformed metadata or an unsupported gain-map form is an error — the
    /// caller asked for an HDR rendition, and silently returning SDR would
    /// misrepresent the image.
    #[cfg(feature = "reconstruct-hdr")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reconstruct_hdr_base(
        base: zenpixels::PixelBuf,
        mut info: ImageInfo,
        bundle: &jxl::api::GainMapBundle,
        target_headroom: Option<f32>,
        preferred: &[PixelFormat],
        native_limits: Option<&JxlLimits>,
        parallel: Option<bool>,
        stop: &dyn Stop,
        alloc_pref: zencodec::resources::AllocPreference,
        cms: &CmsProvider,
    ) -> Result<(zenpixels::PixelBuf, ImageInfo), At<JxlError>> {
        use zenpixels_convert::gainmap::{
            GainMapApplier, GainMapApplyConfig, GainMapOrientation, apply_gain_map_with,
            full_reconstruction_headroom_stops,
        };
        use zenpixels_convert::{
            Accelerators, AsStopReason, ConvertError, ConvertPolicy, StopOnly,
        };

        let white = zenpixels::DiffuseWhite::BT2408;

        // `bundle.metadata` is the raw `jhgm` box bytes the decoder extracted
        // from the JXL container, not a caller-supplied parameter — a parse
        // failure here is image-bytes-origin (malformed embedded metadata),
        // not a caller-request fault.
        let params = zenmeta::gainmap::parse_iso21496_metadata(
            &bundle.metadata,
            zenmeta::gainmap::Iso21496Format::JxlJhgm,
        )
        .map_err(|_| {
            whereat::at!(JxlError::MalformedImage(
                "ReconstructHdr: jhgm ISO 21496-1 metadata failed to parse".into()
            ))
        })?;

        if target_headroom.is_some_and(|target| !target.is_finite() || target <= 0.0) {
            return Err(whereat::at!(JxlError::InvalidInput(
                "ReconstructHdr: target headroom must be positive and finite".into()
            )));
        }
        if params.backward_direction() == Some(true)
            || params.direction() == Some(zencodec::gainmap::GainMapDirection::Reverse)
        {
            let base_linear = exp2_f32(params.base_hdr_headroom().to_f32());
            if target_headroom.is_some_and(|target| target < base_linear) {
                // The lower-display path needs a verified HDR-base EOTF and
                // gain-application basis before accepting the request.
                return Err(whereat::at!(JxlError::UnsupportedOperation(
                    UnsupportedOperation::DecodePolicy
                )));
            }
            return Ok((base, info));
        }
        if params.application_space() != zencodec::gainmap::GainMapColorSpace::Base {
            return Err(whereat::at!(JxlError::UnsupportedOperation(
                UnsupportedOperation::PixelFormat
            )));
        }
        if base.format().color().alpha() == zenpixels::AlphaMode::Premultiplied {
            return Err(whereat::at!(JxlError::InvalidInput(
                "ReconstructHdr: gain-map reconstruction requires straight or opaque alpha".into()
            )));
        }

        // SDR-base bundle: decode the gain-map codestream (same resource
        // limits + allocation preference as the base decode) and apply it.
        // `adjust_orientation = true`, `reject_progressive = false` matches
        // `decode_with_options`.
        let gm_result = decode_with_still_admission_and_cms(
            &bundle.gain_map_codestream,
            native_limits,
            &[],
            parallel,
            None,
            Some(stop),
            true,
            false,
            alloc_pref,
            None,
            cms,
        )?;
        let gm_pixels = gm_result.pixels;
        let channels = match (
            gm_pixels.format().layout().order(),
            gm_pixels.format().layout().sample(),
        ) {
            (zenpixels::ChannelOrder::Gray, zenpixels::SampleType::U8) => 1u8,
            (zenpixels::ChannelOrder::Rgb, zenpixels::SampleType::U8) => 3u8,
            _ => {
                return Err(whereat::at!(JxlError::InvalidInput(
                    "ReconstructHdr: gain-map codestream must decode to gray8 or rgb8".into()
                )));
            }
        };
        // Gain-map groups require numeric `ColorSpace::Untagged` on the map layer.
        let gm_pixels = gm_pixels
            .relabel_color(zenpixels::ColorSpace::untagged(
                channels,
                zenpixels::AlphaMode::None,
            ))
            .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;

        let base_view = base
            .as_view()
            .with_orientation(zenpixels::Orientation::Identity);
        let gm_view = gm_pixels
            .as_view()
            .with_orientation(zenpixels::Orientation::Identity);
        let registration = if base_view.size() == gm_view.size() {
            zenpixels::GridRegistration::CoSited
        } else {
            zenpixels::GridRegistration::Proportional
        };
        let groups = [zenpixels::PlaneGroupView::new(
            zenpixels::GroupRole::gain_map(params.clone(), None),
            registration,
            gm_view,
        )];
        let dual = zenpixels::ImageView::with_groups(base_view, &groups).map_err(|e| {
            whereat::at!(JxlError::InvalidInput(alloc::format!(
                "ReconstructHdr: invalid dual-layer gain-map view: {e}"
            )))
        })?;

        // Output form: honor an f16 preference; default linear f32 RGBA.
        let wants_f16 = preferred
            .iter()
            .any(|d| d.layout().sample() == zenpixels::SampleType::F16);
        let dst_layout = if wants_f16 {
            zenpixels::SampleLayout::RGBAF16
        } else {
            zenpixels::SampleLayout::RGBAF32
        };
        let dst_alpha = if base.format().layout().order().has_alpha_slot() {
            base.format().color().alpha()
        } else {
            zenpixels::AlphaMode::Straight
        };

        let map_convert_err = |e: whereat::At<ConvertError>| -> At<JxlError> {
            if let Some(reason) = e.error().as_stop_reason() {
                whereat::at!(JxlError::Cancelled(reason))
            } else if matches!(e.error(), ConvertError::AllocationFailed) {
                whereat::at!(JxlError::OutOfMemory(e.to_string()))
            } else {
                whereat::at!(JxlError::InvalidInput(alloc::format!(
                    "ReconstructHdr: gain-map apply failed: {e}"
                )))
            }
        };

        let mut config = match target_headroom {
            None => GainMapApplyConfig::alternate_rendition(),
            Some(boost) => GainMapApplyConfig::from_display_boost_linear(boost.max(1.0)),
        }
        .with_orientation(GainMapOrientation::RequireIdentity)
        .with_policy(ConvertPolicy::working_linear().with_accelerators(Accelerators::ALL));

        let dst_color = match base.format().color() {
            zenpixels::ColorSpace::Rgb { primaries, .. }
                if *primaries != zenpixels::Primaries::Unknown =>
            {
                zenpixels::ColorSpace::rgb(
                    *primaries,
                    zenpixels::Transfer::Linear,
                    zenpixels::SignalRange::Full,
                    dst_alpha,
                    Some(white),
                )
            }
            zenpixels::ColorSpace::RgbCustom { primaries, .. } => {
                zenpixels::ColorSpace::rgb_custom_arc(
                    primaries.clone(),
                    zenpixels::Transfer::Linear,
                    zenpixels::SignalRange::Full,
                    dst_alpha,
                    Some(white),
                )
            }
            _ => {
                let probe = GainMapApplier::for_view(&dual, &config).map_err(map_convert_err)?;
                probe
                    .destination_format()
                    .color()
                    .clone()
                    .with_alpha(dst_alpha)
                    .with_diffuse_white(white)
            }
        };
        let dst_spec = PixelFormat::new(dst_layout, dst_color)
            .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
        config = config.with_destination_format(dst_spec);

        let pulse = StopOnly::borrowed(stop);
        let hdr = apply_gain_map_with(&dual, &config, Some(&pulse)).map_err(map_convert_err)?;

        let capacity = exp2_f32(full_reconstruction_headroom_stops(&params));

        // CTA-861 / H.274 MaxCLL and MaxFALL measure MaxRGB in the output's
        // native primaries. The mastering peak is the nominal alternate-image
        // capacity and is independent of both the measured raster and target.
        use zenpixels_convert::measure::{LightLevelMethod, measure_content_light_level};
        let cll =
            measure_content_light_level(&hdr.as_view(), white, None, LightLevelMethod::MaxRgb)
                .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?;
        let Some(primaries) = hdr.format().color().effective_custom_primaries() else {
            return Err(whereat::at!(JxlError::UnsupportedOperation(
                UnsupportedOperation::PixelFormat
            )));
        };
        let (r, g, b) = primaries.chromaticity();
        let xy = |(x, y)| [x, y];
        let mastering = zenpixels::hdr::MasteringDisplay::new(
            [xy(r), xy(g), xy(b)],
            xy(primaries.white_point().xy()),
            white.nits() * capacity,
            0.0,
        );
        info.source_color.content_light_level = Some(cll);
        info.source_color.mastering_display = Some(mastering);
        info.source_color.diffuse_white = Some(white);
        let color = hdr.format().color().clone().with_diffuse_white(white);
        let hdr = hdr
            .relabel_color(color)
            .map_err(|e| whereat::at!(JxlError::InvalidInput(e.to_string())))?
            .with_origin(base.origin().clone())
            .with_hdr(zenpixels::HdrMetadata::new(Some(cll), Some(mastering)));
        stop.check()
            .map_err(|e| whereat::at!(JxlError::Cancelled(e)))?;
        Ok((hdr, info))
    }

    // ── Capabilities ────────────────────────────────────────────────────

    static JXL_DECODE_CAPS: DecodeCapabilities = {
        let caps = DecodeCapabilities::new()
            .with_incremental(true)
            .with_icc(true)
            .with_cicp(true)
            .with_hdr(true)
            .with_exif(true)
            .with_xmp(true)
            .with_gain_map(true)
            .with_inventory(cfg!(feature = "inventory"))
            .with_native_gray(true)
            .with_native_16bit(true)
            .with_native_f32(true)
            .with_native_alpha(true)
            .with_animation(true)
            .with_cheap_probe(true)
            .with_enforces_max_pixels(true)
            .with_enforces_max_memory(true)
            .with_enforces_max_input_bytes(true)
            .with_stop(true)
            .with_threads_supported_range(
                1,
                if cfg!(feature = "threads") {
                    u16::MAX
                } else {
                    1
                },
            );
        #[cfg(feature = "reconstruct-hdr")]
        let caps = caps.with_reconstructs_hdr(true);
        caps
    };

    /// Supported pixel descriptors for decoding.
    ///
    /// jxl-rs can decode to U8/U16/F32 × Gray/GrayAlpha/RGB/RGBA.
    static JXL_DECODE_DESCRIPTORS: &[PixelFormat] = &[
        // 8-bit
        PixelFormat::RGB8_SRGB,
        PixelFormat::RGBA8_SRGB,
        PixelFormat::GRAY8_SRGB,
        PixelFormat::GRAYA8_SRGB,
        // 16-bit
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
        // f32 linear
        PixelFormat::RGBF32_LINEAR,
        PixelFormat::RGBAF32_LINEAR,
        PixelFormat::GRAYF32_LINEAR,
        zenpixels::PixelFormat::new_const(
            zenpixels::SampleLayout::new(
                zenpixels::SampleType::F32,
                zenpixels::ChannelOrder::GrayAlpha,
            ),
            GRAY_LINEAR_ALPHA,
        ),
    ];

    // ── JxlDecoderConfig ────────────────────────────────────────────────

    /// JPEG XL decoder configuration.
    ///
    /// Implements [`zencodec::decode::DecoderConfig`].
    #[derive(Clone, Debug, Default)]
    pub struct JxlDecoderConfig {
        max_still_codestream_level: JxlCodestreamLevel,
        animation_frame_headers: Option<NonZeroU64>,
        cms: CmsProvider,
    }

    impl JxlDecoderConfig {
        pub fn new() -> Self {
            Self::default()
        }

        /// Select the maximum codestream level for primary still probes and
        /// pixel decoding. The default is Level 5.
        ///
        /// Level 10 permits higher sample precision and wider Modular bounds.
        /// Still canvas and preview retain Level 5 axis, area and ICC bounds,
        /// and tighter request limits still apply. Animation admission is
        /// configured separately. Recursive auxiliary codestreams retain Level 5.
        #[must_use]
        pub fn with_max_still_codestream_level(mut self, level: JxlCodestreamLevel) -> Self {
            self.max_still_codestream_level = level;
            self
        }

        /// Admit Level 10 animations with a finite native frame-header budget.
        ///
        /// This opts into Level 10 temporal rules. The budget counts completed
        /// frame-header parses per opened handle, including hidden frames and
        /// replays. It does not measure displayed frames or pixel work. Tighter
        /// limits still apply. Stills and recursive auxiliary codestreams keep
        /// their own admission policy.
        #[must_use]
        pub fn with_level10_animation(mut self, max_frame_headers: NonZeroU64) -> Self {
            self.animation_frame_headers = Some(max_frame_headers);
            self
        }

        /// Install a custom color-management provider (`JxlCms`) for ICC and
        /// CMYK transforms on coalesced decode operations.
        ///
        /// By default (with the `cms` feature enabled), pure-Rust Little CMS
        /// ([`crate::Lcms`]) is installed.
        #[must_use]
        pub fn with_cms<C: jxl::api::JxlCms + Sync + 'static>(mut self, cms: C) -> Self {
            self.cms = CmsProvider::Custom(Arc::new(cms));
            self
        }

        /// Disable color-management transforms (ICC / CMYK CMS stage).
        ///
        /// Standard sRGB / P3 / BT.2020 / grayscale images without CMS
        /// conversion remain unaffected.
        #[must_use]
        pub fn without_cms(mut self) -> Self {
            self.cms = CmsProvider::Disabled;
            self
        }

        /// Fail-fast validation of the configured decoder parameters.
        ///
        /// Both selectable conformance levels are valid decoder settings.
        /// The method exists so callers can write the same
        /// `cfg.validate()?` pattern across encoder and decoder configs in
        /// generic batch code.
        pub fn validate(&self) -> Result<(), crate::ValidationError> {
            Ok(())
        }
    }

    impl zencodec::decode::DecoderConfig for JxlDecoderConfig {
        // Envelope (Pattern B) — see the `EncoderConfig` impl. No fallible
        // methods here; the bridge carries `JxlError` at the `DecodeJob`
        // boundaries.
        type Error = At<zencodec::CodecError>;
        type Job<'a> = JxlDecodeJob;

        fn formats() -> &'static [ImageFormat] {
            &[ImageFormat::Jxl]
        }

        fn supported_pixel_formats() -> &'static [PixelFormat] {
            JXL_DECODE_DESCRIPTORS
        }

        fn capabilities() -> &'static DecodeCapabilities {
            &JXL_DECODE_CAPS
        }

        fn estimate_decode_resources(
            &self,
            image: &zencodec::estimate::ImageCharacteristics,
            compute: &zencodec::estimate::ComputeEnvironment,
        ) -> zencodec::estimate::ResourceEstimate {
            use zencodec::estimate::{ResourceEstimate, ThreadingInformation};
            // jxl-encoder ships a calibrated *encode* heuristic; the
            // zenjxl-decoder dependency exposes no decode estimate, so model
            // it here (output buffer + VarDCT/modular working set + fixed
            // overhead). Reported SERIAL: jxl-rs can thread, but the wrapper
            // does not characterize a scaling knee, so the estimate does not
            // promise core scaling.
            let out_bpp = image.pixel_format().layout().bytes_per_pixel() as u8;
            match estimate_jxl_decode(image.width(), image.height(), out_bpp) {
                Some((peak, wall_ms)) => ResourceEstimate::new(peak, wall_ms)
                    .with_threading(ThreadingInformation::SERIAL)
                    .at_cores(compute.cores()),
                None => ResourceEstimate::conservative(image).at_cores(compute.cores()),
            }
        }

        fn job<'a>(self) -> Self::Job<'a> {
            JxlDecodeJob {
                limits: None,
                policy: DecodePolicy::none(),
                pulse: None,
                max_still_codestream_level: self.max_still_codestream_level,
                animation_frame_headers: self.animation_frame_headers,
                start_frame_index: 0,
                extract_gain_map: false,
                gain_map_render: zencodec::gainmap::GainMapRender::default(),
                orientation: OrientationHint::Preserve,
                cms: self.cms,
            }
        }
    }

    /// Estimate `(peak_memory_bytes, wall_ms)` for a JXL decode of a
    /// `width × height` image producing `out_bpp` bytes per output pixel.
    ///
    /// Returns `None` only on dimension overflow (a forged header), in which
    /// case the caller falls back to
    /// [`ResourceEstimate::conservative`](zencodec::estimate::ResourceEstimate::conservative).
    ///
    /// Model (a rough envelope, not a measured calibration — JXL decode peak
    /// is content-dependent on the VarDCT vs modular path):
    /// * **peak** = output buffer (`W·H·out_bpp`) + a VarDCT/modular working
    ///   set + a fixed entropy/context overhead. The working set is taken as
    ///   `WORKING_BYTES_PER_PX` per pixel — the decoder carries the image as
    ///   internal f32 planes (≈ 3·4 B/px for XYB/RGB) plus LF/HF coefficient
    ///   and upsampling buffers, the largest live set across the passes.
    /// * **wall_ms** = pixels / throughput, at a conservative
    ///   `DECODE_MPIX_PER_S` (JXL decode is markedly slower per pixel than
    ///   PNG/JPEG).
    #[must_use]
    fn estimate_jxl_decode(width: u32, height: u32, out_bpp: u8) -> Option<(u64, u64)> {
        // Internal working set beyond the output buffer: f32 color planes plus
        // coefficient / upsampling scratch — the dominant live allocation on
        // the VarDCT path.
        const WORKING_BYTES_PER_PX: u64 = 24;
        // Entropy tables, context model, frame header scratch — size-independent.
        const FIXED_OVERHEAD_BYTES: u64 = 16 * 1024 * 1024;
        // Conservative JXL decode throughput (megapixels / second).
        const DECODE_MPIX_PER_S: f64 = 60.0;

        let pixels = (width as u64).checked_mul(height as u64)?;
        let output_bytes = pixels.checked_mul(out_bpp as u64)?;
        let working = pixels.checked_mul(WORKING_BYTES_PER_PX)?;
        let peak = output_bytes
            .checked_add(working)?
            .checked_add(FIXED_OVERHEAD_BYTES)?;
        let wall_ms = (pixels as f64 / (DECODE_MPIX_PER_S * 1_000.0)).ceil() as u64;
        Some((peak, wall_ms))
    }

    // ── JxlDecodeJob ────────────────────────────────────────────────────

    /// Per-operation decode job for JPEG XL.
    pub struct JxlDecodeJob {
        pub(crate) limits: Option<ResourceLimits>,
        pub(crate) policy: DecodePolicy,
        pub(crate) pulse: Option<zencodec::SharedPulse>,
        pub(crate) max_still_codestream_level: JxlCodestreamLevel,
        pub(crate) animation_frame_headers: Option<NonZeroU64>,
        pub(crate) start_frame_index: u32,
        pub(crate) extract_gain_map: bool,
        /// Gain-map rendition intent. `Components` (and `ReconstructHdr` when
        /// `reconstruct-hdr` is off) decodes the `jhgm` gain-map codestream
        /// into a [`zencodec::decode::DecodedGainMap`]. Default `BaseOnly`.
        pub(crate) gain_map_render: zencodec::gainmap::GainMapRender,
        /// How to handle the image's stored EXIF/container orientation.
        ///
        /// Default [`OrientationHint::Preserve`] — the zencodec ecosystem
        /// default. Under `Preserve` the JXL decoder does **not** bake the
        /// orientation: pixels are emitted in their stored orientation and
        /// [`ImageInfo`] reports the coded dimensions plus the intrinsic EXIF
        /// [`Orientation`]. Under [`Correct`](OrientationHint::Correct) the
        /// decoder bakes the stored orientation natively (display dims,
        /// `Identity` residual). [`CorrectAndTransform`] and
        /// [`ExactTransform`] additionally apply the requested transform on top
        /// of the decoder's native bake.
        ///
        /// [`CorrectAndTransform`]: OrientationHint::CorrectAndTransform
        /// [`ExactTransform`]: OrientationHint::ExactTransform
        pub(crate) orientation: OrientationHint,
        pub(crate) cms: CmsProvider,
    }

    impl JxlDecodeJob {
        /// Enable extraction of the HDR gain map (ISO 21496-1 `jhgm` box).
        ///
        /// When `true`, a [`GainMapSource`](zencodec::gainmap::GainMapSource) is
        /// attached to the [`DecodeOutput`](zencodec::decode::DecodeOutput) as a
        /// typed extension (retrievable via `extras::<GainMapSource>()`).
        /// The source contains the raw JXL codestream and parsed ISO 21496-1
        /// metadata, ready for downstream decode.
        ///
        /// Defaults to `false` — gain map data is skipped even when present.
        /// [`GainMapPresence`](zencodec::gainmap::GainMapPresence) on [`ImageInfo`] is
        /// populated on full and incremental decodes (`Unknown` on header-only
        /// container probes where trailing `jhgm` boxes have not been parsed).
        pub fn with_extract_gain_map(mut self, extract: bool) -> Self {
            self.extract_gain_map = extract;
            self
        }

        /// Gain-map rendition intent for jhgm bundles.
        ///
        /// With the `reconstruct-hdr` feature (`reconstructs_hdr()` is
        /// `true`), `ReconstructHdr` applies natively: an SDR-base bundle
        /// gets the gain map applied via `zenpixels-convert` (`gainmap`
        /// feature) into linear f32/f16 RGBA with a content-light-level /
        /// mastering-display envelope; an
        /// HDR-base bundle (JXL-typical) returns the base, which already
        /// carries its own HDR signaling. Without the feature,
        /// `ReconstructHdr` downgrades to surfacing
        /// [`zencodec::gainmap::GainMapRender::Components`] — the base stays honestly
        /// labeled and the caller applies one layer up.
        pub fn with_gain_map_render(mut self, render: zencodec::gainmap::GainMapRender) -> Self {
            self.gain_map_render = render;
            self
        }

        /// Build a concrete native incremental (sans-I/O) JPEG XL decoder
        /// without [`zencodec::decode::FusedIncrementalDecoder`] erasure.
        #[must_use]
        pub fn incremental_decoder(
            self,
            preferred: &[PixelFormat],
        ) -> crate::JxlIncrementalDecoder {
            crate::JxlIncrementalDecoder::new(self, preferred)
        }

        /// Strip metadata fields from an `ImageInfo` according to the decode policy.
        pub(crate) fn apply_policy(info: ImageInfo, policy: &DecodePolicy) -> ImageInfo {
            let mut info = info;
            if !policy.resolve_icc(true) {
                info.source_color.icc_profile = None;
            }
            if !policy.resolve_exif(true) {
                info.embedded_metadata.exif = None;
            }
            if !policy.resolve_xmp(true) {
                info.embedded_metadata.xmp = None;
            }
            info
        }

        /// Convert native JxlInfo into zencodec ImageInfo.
        pub(crate) fn jxl_info_to_image_info(info: &JxlInfo) -> ImageInfo {
            let mut image_info = ImageInfo::new(info.width, info.height, ImageFormat::Jxl)
                .with_alpha(info.has_alpha)
                .with_bit_depth(info.bit_depth.unwrap_or(8))
                .with_channel_count(match (info.is_gray, info.has_alpha) {
                    (true, false) => 1,
                    (true, true) => 2,
                    (false, false) => 3,
                    (false, true) => 4,
                });

            if info.has_animation {
                image_info = image_info.with_sequence(zencodec::ImageSequence::Animation {
                    frame_count: None,
                    loop_count: None,
                    random_access: false,
                });
            }

            // `info.orientation` is the *residual* EXIF orientation of the
            // emitted pixels (mode-aware): Identity when the JXL decoder baked
            // the stored orientation (Correct path, `adjust_orientation = true`),
            // and the intrinsic stored orientation when it did not (Preserve
            // path). Reporting the residual — not the intrinsic tag — is what
            // avoids the double-rotation hazard: paired with `info.width`/
            // `info.height` (also the emitted geometry), a consumer that applies
            // the reported orientation lands upright exactly once. The extra
            // transform of `CorrectAndTransform`/`ExactTransform` is applied (and
            // the report rewritten to Identity) by `apply_orientation_to_output`
            // / `report_probe_for_hint` after this base conversion.
            image_info = image_info
                .with_orientation(Orientation::from_exif(info.orientation).unwrap_or_default());

            if let Some((cp, tc, mc, fr)) = info.cicp {
                image_info = image_info
                    .with_cicp(Cicp::new(cp, tc, mc, fr))
                    .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
            }

            if let Some(ref icc) = info.icc_profile {
                image_info = image_info.with_icc_profile(icc.clone());
            }

            if let Some(ref exif) = info.exif {
                image_info = image_info.with_exif(exif.clone());
            }

            if let Some(ref xmp) = info.xmp {
                image_info = image_info.with_xmp(xmp.clone());
            }

            image_info.source_color.content_light_level = info.hdr.content_light_level;
            image_info.source_color.mastering_display = info.hdr.mastering;

            image_info
        }

        /// Convert ResourceLimits to native JxlLimits.
        pub(crate) fn to_native_limits(limits: &Option<ResourceLimits>) -> Option<JxlLimits> {
            limits.as_ref().map(|l| JxlLimits {
                max_pixels: l.max_pixels,
                max_memory_bytes: l.max_memory_bytes,
            })
        }

        fn probe_primary(&self, data: &[u8]) -> Result<(JxlInfo, PixelFormat), At<JxlError>> {
            let admission = HeaderAdmission {
                mode: CodestreamAdmission::Still(self.max_still_codestream_level),
                limits: self.limits.as_ref(),
                orientation: self.orientation,
            };
            let stop = self
                .pulse
                .clone()
                .map(|pulse| Arc::new(pulse) as Arc<dyn Stop>);
            probe_output_with_cms(
                data,
                Self::decoder_adjust_orientation(self.orientation),
                Some(admission),
                stop,
                &self.cms,
            )
        }
    }

    // ── Orientation handling ─────────────────────────────────────────────
    //
    // The JXL decoder can bake the image's *intrinsic* (stored) orientation
    // natively via `JxlDecoderOptions::adjust_orientation`. The zencodec
    // `OrientationHint` is richer — it can also request an arbitrary extra
    // transform on top — so we split each hint into two parts:
    //
    //   1. the decoder's `adjust_orientation` flag (does the decoder bake the
    //      intrinsic orientation, or emit stored pixels?), and
    //   2. an *extra* post-decode [`Orientation`] applied to the decoder's
    //      output (Identity for the common cases; a real transform only for
    //      `ExactTransform`/`CorrectAndTransform`).
    //
    // This leans on the decoder's native bake for `Correct` (the common case)
    // — no pixel copy at all — and only falls back to an explicit buffer
    // transform when the caller asks for a transform the codestream can't
    // express on its own.
    impl JxlDecodeJob {
        /// Whether `hint` bakes the pixels at all (transform → report `Identity`)
        /// vs. leaves them in their stored orientation (`Preserve`).
        ///
        /// This is the local equivalent of `OrientationHint::bakes()` — inlined so
        /// the adapter does not require an unreleased zencodec (published 0.1.21
        /// lacks `bakes()`; it is committed for 0.1.22 at `6136ff6`). [`Preserve`]
        /// is the only hint that leaves pixels untouched; every other hint bakes.
        ///
        /// Unlike codecs that bake every transform themselves, zenjxl splits the
        /// work: the JXL decoder bakes the intrinsic orientation natively
        /// ([`decoder_adjust_orientation`](Self::decoder_adjust_orientation)) and we
        /// apply only the residual transform
        /// ([`extra_orientation`](Self::extra_orientation)). So those two precise
        /// predicates — not this coarse one — drive the decode path; `hint_bakes` is
        /// kept as the single source of truth for "is this the preserve path?"
        /// (used in debug assertions and as the documented gate).
        ///
        /// [`Preserve`]: OrientationHint::Preserve
        fn hint_bakes(hint: OrientationHint) -> bool {
            !matches!(hint, OrientationHint::Preserve)
        }

        /// The `adjust_orientation` flag to pass to the JXL decoder for `hint`.
        ///
        /// `true` makes the decoder bake the stored orientation natively (so for
        /// [`Correct`](OrientationHint::Correct) and
        /// [`CorrectAndTransform`](OrientationHint::CorrectAndTransform) the pixels
        /// come back already EXIF-corrected). `false` emits stored pixels
        /// untransformed — used by [`Preserve`](OrientationHint::Preserve) and by
        /// [`ExactTransform`](OrientationHint::ExactTransform), which ignores EXIF
        /// and applies its literal transform to the raw stored pixels.
        ///
        /// Invariant: on the preserve path ([`hint_bakes`](Self::hint_bakes) is
        /// `false`) the result is always `false` and
        /// [`extra_orientation`](Self::extra_orientation) is `Identity` — i.e. the
        /// pixels are emitted exactly as stored.
        pub(crate) fn decoder_adjust_orientation(hint: OrientationHint) -> bool {
            match hint {
                OrientationHint::Preserve => false,
                OrientationHint::Correct => true,
                OrientationHint::CorrectAndTransform(_) => true,
                OrientationHint::ExactTransform(_) => false,
                // `OrientationHint` is `#[non_exhaustive]`; a future variant is
                // treated as preserve (no native bake) — the extra-transform
                // resolver below also returns Identity for it, so the net effect is
                // "leave pixels stored", the safest default.
                _ => false,
            }
        }

        /// The extra [`Orientation`] to apply to the decoder's output for `hint`,
        /// on top of whatever the decoder did natively (per
        /// [`decoder_adjust_orientation`]).
        ///
        /// - [`Preserve`](OrientationHint::Preserve): nothing extra (decoder emitted
        ///   stored pixels; we surface them as-is) → [`Identity`](Orientation::Identity).
        /// - [`Correct`](OrientationHint::Correct): the decoder already baked the
        ///   intrinsic orientation → [`Identity`](Orientation::Identity).
        /// - [`CorrectAndTransform(t)`](OrientationHint::CorrectAndTransform): the
        ///   decoder baked the intrinsic correction; apply `t` on top.
        /// - [`ExactTransform(t)`](OrientationHint::ExactTransform): the decoder
        ///   emitted stored pixels (EXIF ignored); apply `t` literally.
        pub(crate) fn extra_orientation(hint: OrientationHint) -> Orientation {
            match hint {
                OrientationHint::Preserve | OrientationHint::Correct => Orientation::Identity,
                OrientationHint::CorrectAndTransform(t) | OrientationHint::ExactTransform(t) => t,
                // Future `#[non_exhaustive]` variant: no extra transform.
                _ => Orientation::Identity,
            }
        }

        /// Rewrite a probe [`ImageInfo`] so it agrees with what `decode` will emit
        /// for `hint`.
        ///
        /// The base `info` comes from a probe whose `adjust_orientation` already
        /// matched [`decoder_adjust_orientation`], so its dims + reported
        /// orientation are correct for the decoder-native part:
        ///
        /// - On the **preserve path** ([`hint_bakes`](Self::hint_bakes) is `false`)
        ///   the info is returned untouched — stored dims + the intrinsic tag the
        ///   caller must still apply.
        /// - On a **bake path** the pixels are declared final, so the reported
        ///   orientation becomes [`Identity`](Orientation::Identity) (even when the
        ///   net transform is Identity, e.g. `ExactTransform(Identity)` or `Correct`
        ///   on an upright image — a consumer must never re-apply a stale tag). The
        ///   *extra* transform's axis-swap is folded into the reported dims.
        pub(crate) fn report_probe_for_hint(
            mut info: ImageInfo,
            hint: OrientationHint,
        ) -> ImageInfo {
            if !Self::hint_bakes(hint) {
                return info;
            }
            let extra = Self::extra_orientation(hint);
            let (ow, oh) = extra.output_dimensions(info.width, info.height);
            info.width = ow;
            info.height = oh;
            info.with_orientation(Orientation::Identity)
        }

        /// Apply the extra orientation transform for `hint` to a decoded pixel
        /// buffer + its [`ImageInfo`], rewriting the reported geometry + orientation
        /// to match what the caller asked for.
        ///
        /// The decoder already handled the intrinsic-orientation bake (per
        /// [`decoder_adjust_orientation`]); this applies only the residual transform
        /// of `ExactTransform`/`CorrectAndTransform`:
        ///
        /// - On the **preserve path** the inputs are returned untouched (stored
        ///   pixels, intrinsic tag).
        /// - On a **bake path** the reported orientation becomes
        ///   [`Identity`](Orientation::Identity) (the pixels are final). The pixel
        ///   *copy* is performed only when the extra transform is non-Identity; when
        ///   it is Identity (e.g. `Correct`, or `ExactTransform(Identity)`) the
        ///   buffer is kept as-is and only the tag is normalized to Identity.
        ///
        /// Operating on `(PixelBuf, ImageInfo)` rather than a built
        /// [`DecodeOutput`] keeps the source-encoding details and any gain-map
        /// extensions intact — those are reattached by the caller after this
        /// transform.
        pub(crate) fn apply_orientation_to_pixels(
            pixels: PixelBuf,
            mut info: ImageInfo,
            hint: OrientationHint,
        ) -> Result<(PixelBuf, ImageInfo), At<JxlError>> {
            if !Self::hint_bakes(hint) {
                // Preserve: stored pixels, intrinsic tag — leave both untouched.
                return Ok((pixels, info));
            }
            let extra = Self::extra_orientation(hint);
            if extra.is_identity() {
                // Bake path with no net transform (Correct, or
                // ExactTransform(Identity)): the decoder already produced the final
                // pixels; just declare them final so no stale tag is re-applied.
                info = info.with_orientation(Orientation::Identity);
                return Ok((pixels, info));
            }
            // Pixel-exact orientation transform — no resampling, no rounding.
            let baked = zenpixels_convert::orient::apply_orientation(&pixels.as_view(), extra)
                .map_err(|error| {
                    if matches!(
                        error.error(),
                        zenpixels_convert::ConvertError::AllocationFailed
                    ) {
                        whereat::at!(JxlError::OutOfMemory(error.to_string()))
                    } else {
                        whereat::at!(JxlError::InvalidInput(error.to_string()))
                    }
                })?;
            // `ImageInfo` has no dimension setter; the fields are public. Report the
            // baked buffer's geometry + Identity (pixels are now final, so no
            // consumer can double-apply a stale tag).
            info.width = baked.width();
            info.height = baked.height();
            info = info.with_orientation(Orientation::Identity);
            Ok((baked, info))
        }
    }

    impl<'a> zencodec::decode::DecodeJob<'a> for JxlDecodeJob {
        type Error = At<zencodec::CodecError>;
        type Dec = JxlDecoder<'a>;
        type StreamDec = Unsupported<At<zencodec::CodecError>>;
        type AnimationFrameDec = JxlAnimationFrameDecoder;

        fn with_pulse(mut self, pulse: zencodec::SharedPulse) -> Self {
            self.pulse = Some(pulse);
            self
        }

        fn with_limits(mut self, limits: ResourceLimits) -> Self {
            self.limits = Some(limits);
            self
        }

        fn with_start_frame_index(mut self, index: u32) -> Self {
            self.start_frame_index = index;
            self
        }

        fn with_gain_map_render(self, render: zencodec::gainmap::GainMapRender) -> Self {
            // Delegate to the inherent builder (also reachable without the
            // trait import); keeps the dyn `set_gain_map_render` parity path
            // working instead of falling through to the provided no-op.
            JxlDecodeJob::with_gain_map_render(self, render)
        }

        fn try_set_policy(&mut self, policy: DecodePolicy) -> Result<(), UnsupportedOperation> {
            let mut admitted = DecodePolicy::none();
            admitted.allow_icc = policy.allow_icc;
            admitted.allow_exif = policy.allow_exif;
            admitted.allow_xmp = policy.allow_xmp;
            admitted.allow_progressive = policy.allow_progressive;
            admitted.allow_animation = policy.allow_animation;
            if policy.allow_truncated == Some(false) {
                admitted.allow_truncated = Some(false);
            }
            // `strict`, `allow_truncated: Some(true)`, and any future fields are not enforced.
            if admitted != policy {
                return Err(UnsupportedOperation::DecodePolicy);
            }
            self.policy = policy;
            Ok(())
        }

        fn with_orientation(mut self, hint: OrientationHint) -> Self {
            self.orientation = hint;
            self
        }

        /// Container-level structural inventory (see `docs/INVENTORY.md`).
        ///
        /// Dispositions describe this job's one-shot `Decode` path: Exif/XMP
        /// follow the decode policy, `jhgm` follows the gain-map settings.
        #[cfg(feature = "inventory")]
        fn inventory(
            &self,
            data: &[u8],
        ) -> Result<zencodec::inventory::Inventory, At<zencodec::CodecError>> {
            (move || -> Result<zencodec::inventory::Inventory, At<zencodec::CodecError>> {
                if let Some(ref limits) = self.limits {
                    limits.check_input_size(data.len() as u64).map_err(|e| {
                        zencodec::CodecError::of(whereat::at!(JxlError::LimitExceeded(
                            e.to_string(),
                            e.kind()
                        )))
                    })?;
                }
                let cfg = crate::inventory::WalkConfig {
                    exif: self.policy.resolve_exif(true),
                    xmp: self.policy.resolve_xmp(true),
                    gain_map: match self.gain_map_render {
                        zencodec::gainmap::GainMapRender::BaseOnly if !self.extract_gain_map => {
                            crate::inventory::GainMapMode::Off
                        }
                        zencodec::gainmap::GainMapRender::BaseOnly => {
                            crate::inventory::GainMapMode::Surface
                        }
                        #[cfg(feature = "reconstruct-hdr")]
                        zencodec::gainmap::GainMapRender::ReconstructHdr { .. } => {
                            crate::inventory::GainMapMode::Reconstruct
                        }
                        _ => crate::inventory::GainMapMode::Components,
                    },
                    max_memory: self.limits.as_ref().and_then(|l| l.max_memory_bytes),
                };
                let stop = self.pulse.as_ref().map(|p| p as &dyn Stop);
                crate::inventory::walk(data, cfg, stop).map_err(|e| match e {
                    crate::inventory::WalkError::Parts(e) => {
                        use zencodec::errors::CategorizedError;
                        whereat::at!(zencodec::CodecError::from_parts(
                            Some("zenjxl"),
                            e.category(),
                            alloc::boxed::Box::new(e)
                        ))
                    }
                    crate::inventory::WalkError::Stopped(r) => {
                        zencodec::CodecError::of(whereat::at!(JxlError::Cancelled(r)))
                    }
                    crate::inventory::WalkError::Limit(m) => {
                        zencodec::CodecError::of(whereat::at!(JxlError::LimitExceeded(
                            m,
                            zencodec::errors::LimitKind::Memory
                        )))
                    }
                })
            })()
        }

        fn probe(&self, data: &[u8]) -> Result<ImageInfo, At<zencodec::CodecError>> {
            (move || -> Result<ImageInfo, At<JxlError>> {
                // Probe in the same orientation mode the decode will use, so the
                // reported dims + orientation match what `decode` emits.
                let (info, _) = self.probe_primary(data)?;
                let image_info =
                    Self::jxl_info_to_image_info(&info).with_source_encoding_details(info);
                // Fold in the extra transform's dims/Identity for the bake hints
                // that the decoder can't express natively.
                let image_info = Self::report_probe_for_hint(image_info, self.orientation);
                Ok(Self::apply_policy(image_info, &self.policy))
            })()
            .map_err(zencodec::CodecError::of)
        }

        fn output_info(&self, data: &[u8]) -> Result<OutputInfo, At<zencodec::CodecError>> {
            (move || -> Result<OutputInfo, At<JxlError>> {
                // Probe in the chosen orientation mode so `info` carries the emitted
                // (decoder-native) geometry; the extra transform is folded in below.
                let (info, native_desc) = self.probe_primary(data)?;
                // Final emitted geometry = decoder-native geometry with the extra
                // transform's axis-swap folded in.
                let extra = Self::extra_orientation(self.orientation);
                let (ow, oh) = extra.output_dimensions(info.width, info.height);
                // Total orientation the pipeline applies to the *stored* pixels —
                // the decoder's native bake (intrinsic on the bake path, Identity on
                // preserve) composed with the extra transform. Reported so the
                // framework's "remaining for caller" arithmetic stays correct.
                let applied =
                    still_output_orientation(self.orientation, info.intrinsic_orientation);
                Ok(OutputInfo::full_decode(ow, oh, native_desc)
                    .with_alpha(info.has_alpha)
                    .with_orientation_applied(applied))
            })()
            .map_err(zencodec::CodecError::of)
        }

        fn decoder(
            self,
            data: Cow<'a, [u8]>,
            preferred: &[PixelFormat],
        ) -> Result<JxlDecoder<'a>, At<zencodec::CodecError>> {
            (move || -> Result<JxlDecoder<'a>, At<JxlError>> {
                // Enforce input size limit before decoding.
                if let Some(ref limits) = self.limits {
                    limits.check_input_size(data.len() as u64).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
                }
                Ok(JxlDecoder {
                    data,
                    limits: self.limits,
                    policy: self.policy,
                    pulse: self.pulse,
                    max_still_codestream_level: self.max_still_codestream_level,
                    preferred: preferred.to_vec(),
                    extract_gain_map: self.extract_gain_map,
                    gain_map_render: self.gain_map_render,
                    orientation: self.orientation,
                    cms: self.cms,
                })
            })()
            .map_err(zencodec::CodecError::of)
        }

        fn streaming_decoder(
            self,
            _data: Cow<'a, [u8]>,
            _preferred: &[PixelFormat],
        ) -> Result<Unsupported<At<zencodec::CodecError>>, At<zencodec::CodecError>> {
            Err(JxlError::from(UnsupportedOperation::RowLevelDecode).into())
        }

        fn wrap_sink_error(err: SinkError) -> At<zencodec::CodecError> {
            JxlError::Sink(err).into()
        }

        fn push_decoder(
            self,
            data: Cow<'a, [u8]>,
            sink: &mut dyn zencodec::decode::DecodeRowSink,
            preferred: &[PixelFormat],
        ) -> Result<OutputInfo, At<zencodec::CodecError>> {
            (move || -> Result<OutputInfo, At<JxlError>> {
                if let Some(ref limits) = self.limits {
                    limits.check_input_size(data.len() as u64).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
                }
                let extra = Self::extra_orientation(self.orientation);
                let reconstruct_in_stored_order = cfg!(feature = "reconstruct-hdr")
                    && matches!(
                        self.gain_map_render,
                        zencodec::gainmap::GainMapRender::ReconstructHdr { .. }
                    );

                // Direct-write fast path: single header parse, decode straight
                // into compatible caller-owned single-slab sink storage without
                // allocating or copying an intermediate raster.
                if sink.prefers_direct_write()
                    && extra.is_identity()
                    && !reconstruct_in_stored_order
                {
                    let native_limits = Self::to_native_limits(&self.limits);
                    let parallel = policy_to_parallel(&self.limits);
                    let alloc_pref = self
                        .limits
                        .as_ref()
                        .map(|l| l.prefer_fallible_allocations)
                        .unwrap_or_default();
                    let report_pulse = self
                        .pulse
                        .as_ref()
                        .map(|p| p as &dyn zencodec::Pulse)
                        .filter(|p| zencodec::how_far::Report::may_report(*p));
                    // When reporting via staged Pulse phases, pass the active
                    // stage handle as the per-call stop/pulse rather than also
                    // installing `options.stop`, avoiding double-polling.
                    let stop_arc: Option<Arc<dyn Stop>> = if report_pulse.is_some() {
                        None
                    } else {
                        self.pulse.clone().map(|p| Arc::new(p) as Arc<dyn Stop>)
                    };
                    let reject_progressive = !self.policy.resolve_progressive(true);
                    let adjust_orientation = Self::decoder_adjust_orientation(self.orientation);
                    let admission = HeaderAdmission {
                        mode: CodestreamAdmission::Still(self.max_still_codestream_level),
                        limits: self.limits.as_ref(),
                        orientation: self.orientation,
                    };
                    let cms = self.cms.clone();
                    let make_options = || {
                        let mut options = JxlDecoderOptions::default()
                            .with_adjust_orientation(adjust_orientation)
                            .with_reject_progressive(reject_progressive);
                        cms.apply(&mut options);
                        if let Some(p) = parallel {
                            options = options.with_parallel(p);
                        }
                        if let Some(stop) = &stop_arc {
                            options = options.with_stop(stop.clone());
                        }
                        options
                    };
                    let mut input: &[u8] = &data;
                    let decode_direct = |decoder: jxl::api::JxlDecoder<
                        jxl::api::states::WithImageInfo,
                    >,
                                         input: &mut &[u8],
                                         meta: &crate::decode::DecodedHeaderMeta,
                                         sink: &mut dyn zencodec::decode::DecodeRowSink,
                                         decode_pulse: Option<&dyn zencodec::Pulse>|
                     -> Result<
                        jxl::api::JxlDecoder<jxl::api::states::WithImageInfo>,
                        At<JxlError>,
                    > {
                        let decoder = match match decode_pulse {
                            Some(p) => decoder.process_with_pulse(input, p),
                            None => decoder.process(input),
                        }
                        .map_err(|e| e.map_error(map_err))?
                        {
                            ProcessingResult::Complete { result } => result,
                            ProcessingResult::NeedsMoreInput { .. } => {
                                return Err(whereat::at!(JxlError::UnexpectedEof(
                                    "JXL: insufficient data for frame".into(),
                                )));
                            }
                        };
                        if let Some(p) = decode_pulse {
                            let (units, is_last) = decoder.frame_work_units();
                            let total = if is_last {
                                zencodec::how_far::Total::Exact(units)
                            } else {
                                zencodec::how_far::Total::Estimated(units)
                            };
                            let _ = p.set_total(total);
                        }
                        let hdr = hdr_metadata(&data, meta.intensity_target);
                        let mut row_meta = RowMetadata::default();
                        if meta.origin != zenpixels::ColorOrigin::assumed() {
                            row_meta.origin = Some(meta.origin.clone());
                        }
                        row_meta.hdr = hdr.clone();

                        sink.begin(meta.width, meta.height, meta.spec.clone())
                            .map_err(|e| whereat::at!(JxlError::Sink(e)))?;

                        if sink.max_buffer_rows().get() >= meta.height {
                            let mut view = sink
                                .provide_buffer_with_metadata(
                                    BatchMeta::final_rows(0),
                                    StripDimensions::new(meta.width, meta.height),
                                    &meta.spec,
                                    &row_meta,
                                )
                                .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
                            if view.width() != meta.width
                                || view.height() != meta.height
                                || view.format() != &meta.spec
                            {
                                return Err(whereat::at!(JxlError::Sink(
                                    "sink returned a buffer with a different geometry or descriptor"
                                        .into(),
                                )));
                            }
                            if let Some((slab, stride)) = view.as_strided_mut()
                                && direct_output_buffer_compatible(
                                    slab,
                                    stride,
                                    meta.height as usize,
                                    meta.bytes_per_row,
                                    meta.chosen.channel_type,
                                )
                            {
                                let output = JxlOutputBuffer::new_with_stride(
                                    slab,
                                    meta.height as usize,
                                    meta.bytes_per_row,
                                    stride,
                                );
                                let done = match match decode_pulse {
                                    Some(p) => decoder.process_with_pulse(input, &mut [output], p),
                                    None => decoder.process(input, &mut [output]),
                                }
                                .map_err(|e| e.map_error(map_err))?
                                {
                                    ProcessingResult::Complete { result } => result,
                                    ProcessingResult::NeedsMoreInput { .. } => {
                                        return Err(whereat::at!(JxlError::UnexpectedEof(
                                            "JXL: insufficient data for pixels".into(),
                                        )));
                                    }
                                };
                                if meta.should_clamp_f32(&hdr) {
                                    clamp_f32_strided(
                                        slab,
                                        meta.height as usize,
                                        meta.bytes_per_row,
                                        stride,
                                    );
                                }
                                Ok(done)
                            } else {
                                let mut buf = alloc_pixel_storage(
                                    meta.chosen.channel_type,
                                    alloc_pref,
                                    meta.buf_size,
                                )?;
                                let output = JxlOutputBuffer::new(
                                    buf.as_bytes_mut(),
                                    meta.height as usize,
                                    meta.bytes_per_row,
                                );
                                let done = match match decode_pulse {
                                    Some(p) => decoder.process_with_pulse(input, &mut [output], p),
                                    None => decoder.process(input, &mut [output]),
                                }
                                .map_err(|e| e.map_error(map_err))?
                                {
                                    ProcessingResult::Complete { result } => result,
                                    ProcessingResult::NeedsMoreInput { .. } => {
                                        return Err(whereat::at!(JxlError::UnexpectedEof(
                                            "JXL: insufficient data for pixels".into(),
                                        )));
                                    }
                                };
                                if meta.should_clamp_f32(&hdr) {
                                    clamp_f32_buf(buf.as_bytes_mut());
                                }
                                let src = zenpixels::ByteStorage::as_bytes(&buf);
                                for y in 0..meta.height {
                                    let start = y as usize * meta.bytes_per_row;
                                    view.row_mut(y)
                                        .copy_from_slice(&src[start..start + meta.bytes_per_row]);
                                }
                                Ok(done)
                            }
                        } else {
                            let mut buf = alloc_pixel_storage(
                                meta.chosen.channel_type,
                                alloc_pref,
                                meta.buf_size,
                            )?;
                            let output = JxlOutputBuffer::new(
                                buf.as_bytes_mut(),
                                meta.height as usize,
                                meta.bytes_per_row,
                            );
                            let done = match match decode_pulse {
                                Some(p) => decoder.process_with_pulse(input, &mut [output], p),
                                None => decoder.process(input, &mut [output]),
                            }
                            .map_err(|e| e.map_error(map_err))?
                            {
                                ProcessingResult::Complete { result } => result,
                                ProcessingResult::NeedsMoreInput { .. } => {
                                    return Err(whereat::at!(JxlError::UnexpectedEof(
                                        "JXL: insufficient data for pixels".into(),
                                    )));
                                }
                            };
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
                            .with_hdr(hdr);
                            crate::decode::measure_integer_depth(&mut pixels);
                            sink.push_rows(BatchMeta::final_rows(0), pixels.as_view())
                                .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
                            Ok(done)
                        }
                    };

                    let finish_direct = |final_decoder: jxl::api::JxlDecoder<
                        jxl::api::states::WithImageInfo,
                    >,
                                         input: &mut &[u8],
                                         meta: crate::decode::DecodedHeaderMeta,
                                         sink: &mut dyn zencodec::decode::DecodeRowSink,
                                         finalize_stop: Option<&dyn Stop>|
                     -> Result<OutputInfo, At<JxlError>> {
                        // Drain trailing boxes so stop/limit errors surface consistently.
                        let trailing = match finalize_stop {
                            Some(s) => final_decoder
                                .process_with_pulse(input, &jxl::api::StopOnly::borrowed(s)),
                            None => final_decoder.process(input),
                        };
                        match trailing {
                            Ok(_) => {}
                            Err(error)
                                if error.error().stop_reason().is_some()
                                    || error.error().kind()
                                        == jxl::api::ErrorClass::LimitExceeded =>
                            {
                                return Err(error.map_error(map_err));
                            }
                            Err(_) => {}
                        }
                        if let Some(stop) = &stop_arc {
                            stop.check()
                                .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
                        }
                        if let Some(stop) = finalize_stop {
                            stop.check()
                                .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
                        }
                        sink.finish().map_err(|e| whereat::at!(JxlError::Sink(e)))?;

                        let applied =
                            still_output_orientation(self.orientation, meta.intrinsic_orientation);
                        let has_alpha = meta.spec.layout().order().has_alpha_slot();
                        Ok(OutputInfo::full_decode(meta.width, meta.height, meta.spec)
                            .with_alpha(has_alpha)
                            .with_orientation_applied(applied))
                    };

                    if let Some(pulse) = report_pulse {
                        use zencodec::how_far::{Complete, PhaseSpec, Report, Stages, Total};
                        let (stages, [header_k, decode_k, finalize_k]) = Stages::define(
                            pulse,
                            [
                                PhaseSpec::new("header", 1, Total::Exact(1)),
                                PhaseSpec::new("decode", 18, Total::Unknown).units("group passes"),
                                PhaseSpec::new("finalize", 1, Total::Exact(1)),
                            ],
                        );
                        return stages.complete_with_classified(is_jxl_stop, |stages| {
                            let (decoder, meta) = stages.begin(header_k).complete_with_classified(
                                is_jxl_stop,
                                |stage| {
                                    let mut decoder = read_header_with_stop(
                                        &mut input,
                                        make_options,
                                        Some(admission),
                                        Some(stage),
                                    )?;
                                    let meta = configure_decoder_header(
                                        &mut decoder,
                                        preferred,
                                        native_limits.as_ref(),
                                        cms.has_cms(),
                                        true,
                                    )?;
                                    stage.advance(1);
                                    Ok((decoder, meta))
                                },
                            )?;
                            let final_decoder = stages.begin(decode_k).complete_with_classified(
                                is_jxl_stop,
                                |stage| {
                                    decode_direct(decoder, &mut input, &meta, sink, Some(stage))
                                },
                            )?;
                            stages.begin(finalize_k).complete_with_classified(
                                is_jxl_stop,
                                |stage| {
                                    let info = finish_direct(
                                        final_decoder,
                                        &mut input,
                                        meta,
                                        sink,
                                        Some(stage),
                                    )?;
                                    stage.advance(1);
                                    Ok(info)
                                },
                            )
                        });
                    }

                    let mut decoder =
                        read_header_with_stop(&mut input, make_options, Some(admission), None)?;
                    let meta = configure_decoder_header(
                        &mut decoder,
                        preferred,
                        native_limits.as_ref(),
                        cms.has_cms(),
                        true,
                    )?;
                    let final_decoder = decode_direct(decoder, &mut input, &meta, sink, None)?;
                    return finish_direct(final_decoder, &mut input, meta, sink, None);
                }

                // Forwarding sinks (`!prefers_direct_write()`), extra orientation
                // transforms, or HDR gain-map reconstruction: decode once via the
                // shared native decoder and lend the completed view via `push_rows`.
                let orientation_hint = self.orientation;
                let dec = JxlDecoder {
                    data,
                    limits: self.limits,
                    policy: self.policy,
                    pulse: self.pulse,
                    max_still_codestream_level: self.max_still_codestream_level,
                    preferred: preferred.to_vec(),
                    extract_gain_map: self.extract_gain_map,
                    gain_map_render: self.gain_map_render,
                    orientation: orientation_hint,
                    cms: self.cms,
                };
                let (output, intrinsic_orientation) = dec.decode_inner()?;
                let ps = output.pixels();
                let desc = ps.format().clone();
                let w = ps.width();
                let h = ps.height();
                sink.begin(w, h, desc.clone())
                    .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
                sink.push_rows(BatchMeta::final_rows(0), ps)
                    .map_err(|e| whereat::at!(JxlError::Sink(e)))?;
                sink.finish().map_err(|e| whereat::at!(JxlError::Sink(e)))?;
                let applied = still_output_orientation(orientation_hint, intrinsic_orientation);
                Ok(OutputInfo::full_decode(w, h, desc.clone())
                    .with_alpha(desc.layout().order().has_alpha_slot())
                    .with_orientation_applied(applied))
            })()
            .map_err(zencodec::CodecError::of)
        }

        /// Native incremental (sans-I/O) decode backed directly by
        /// [`jxl::api::low_level::JxlDecoderInner`].
        fn dyn_incremental_decoder(
            self,
            preferred: &[PixelFormat],
        ) -> Result<
            alloc::boxed::Box<zencodec::decode::DynIncrementalDecoder>,
            zencodec::decode::BoxedError,
        > {
            Ok(zencodec::decode::erase_incremental(
                self.incremental_decoder(preferred),
            ))
        }

        fn animation_frame_decoder(
            self,
            data: Cow<'a, [u8]>,
            preferred: &[PixelFormat],
        ) -> Result<JxlAnimationFrameDecoder, At<zencodec::CodecError>> {
            (move || -> Result<JxlAnimationFrameDecoder, At<JxlError>> {
                if !self.policy.resolve_animation(true) {
                    return Err(whereat::at!(JxlError::UnsupportedOperation(
                        UnsupportedOperation::AnimationDecode,
                    )));
                }
                let mode = CodestreamAdmission::Animation(self.animation_frame_headers);
                let admission = HeaderAdmission {
                    mode,
                    limits: self.limits.as_ref(),
                    orientation: self.orientation,
                };
                let stop = self
                    .pulse
                    .clone()
                    .map(|pulse| Arc::new(pulse) as Arc<dyn Stop>);
                // Populate info() and loop_count() without starting frame-header discovery.
                let (info, _, loop_count) = probe_output_with_cms_and_loops(
                    &data,
                    Self::decoder_adjust_orientation(self.orientation),
                    Some(admission),
                    stop,
                    &self.cms,
                )?;
                let image_info = Self::report_probe_for_hint(
                    Self::jxl_info_to_image_info(&info),
                    self.orientation,
                );
                let image_info = Arc::new(Self::apply_policy(image_info, &self.policy));
                Ok(JxlAnimationFrameDecoder {
                    data: data.into_owned(),
                    limits: self.limits,
                    policy: self.policy,
                    pulse: self.pulse,
                    preferred: preferred.to_vec(),
                    mode,
                    orientation: self.orientation,
                    cms: self.cms,
                    state: None,
                    failure: None,
                    image_info: Some(image_info),
                    loop_count,
                    current: None,
                    start_frame_index: self.start_frame_index,
                })
            })()
            .map_err(zencodec::CodecError::of)
        }
    }

    // ── JxlDecoder ──────────────────────────────────────────────────────

    /// Single-image JPEG XL decoder.
    pub struct JxlDecoder<'a> {
        data: Cow<'a, [u8]>,
        limits: Option<ResourceLimits>,
        policy: DecodePolicy,
        pulse: Option<zencodec::SharedPulse>,
        max_still_codestream_level: JxlCodestreamLevel,
        preferred: Vec<PixelFormat>,
        extract_gain_map: bool,
        gain_map_render: zencodec::gainmap::GainMapRender,
        /// Orientation handling inherited from the [`JxlDecodeJob`].
        orientation: OrientationHint,
        cms: CmsProvider,
    }

    impl JxlDecoder<'_> {
        fn decode_inner(self) -> Result<(DecodeOutput, u8), At<JxlError>> {
            let native_limits = JxlDecodeJob::to_native_limits(&self.limits);
            let parallel = policy_to_parallel(&self.limits);
            let alloc_pref = self
                .limits
                .as_ref()
                .map(|l| l.prefer_fallible_allocations)
                .unwrap_or_default();
            let reject_progressive = !self.policy.resolve_progressive(true);
            let adjust_orientation = JxlDecodeJob::decoder_adjust_orientation(self.orientation);
            // A subsampled gain map lives on the stored base image's grid.
            // Apply the caller's combined transform to the reconstructed pixels.
            let reconstruct_in_stored_order = cfg!(feature = "reconstruct-hdr")
                && matches!(
                    self.gain_map_render,
                    zencodec::gainmap::GainMapRender::ReconstructHdr { .. }
                );
            let (surface_components, reconstruct_target): (bool, Option<Option<f32>>) =
                match self.gain_map_render {
                    zencodec::gainmap::GainMapRender::BaseOnly => (false, None),
                    zencodec::gainmap::GainMapRender::Components => (true, None),
                    #[cfg(feature = "reconstruct-hdr")]
                    zencodec::gainmap::GainMapRender::ReconstructHdr { target_headroom } => {
                        (false, Some(target_headroom))
                    }
                    #[cfg(not(feature = "reconstruct-hdr"))]
                    zencodec::gainmap::GainMapRender::ReconstructHdr { .. } => (true, None),
                    _ => {
                        return Err(whereat::at!(JxlError::InvalidInput(
                            "unrecognized GainMapRender mode".into()
                        )));
                    }
                };
            #[cfg(not(feature = "reconstruct-hdr"))]
            let _ = reconstruct_target;

            let finalize_output = |result: crate::decode::JxlDecodeOutput,
                                   stop_for_sub: Option<Arc<dyn Stop>>,
                                   step_stop: Option<&dyn Stop>|
             -> Result<(DecodeOutput, u8), At<JxlError>> {
                let intrinsic_orientation = result.info.intrinsic_orientation;
                let mut info = JxlDecodeJob::apply_policy(
                    JxlDecodeJob::jxl_info_to_image_info(&result.info),
                    &self.policy,
                );
                info = apply_gain_map_presence(info, result.gain_map.as_ref(), true);
                let pixels = result.pixels;

                #[cfg(feature = "reconstruct-hdr")]
                let (pixels, info) = match (reconstruct_target, result.gain_map.as_ref()) {
                    (Some(target), Some(gm)) => {
                        let stop_ref: &dyn Stop = match (step_stop, &stop_for_sub) {
                            (Some(s), _) => s,
                            (None, Some(s)) => &**s,
                            (None, None) => &enough::Unstoppable,
                        };
                        reconstruct_hdr_base(
                            pixels,
                            info,
                            gm,
                            target,
                            &self.preferred,
                            native_limits.as_ref(),
                            parallel,
                            stop_ref,
                            alloc_pref,
                            &self.cms,
                        )?
                    }
                    _ => (pixels, info),
                };

                let hint = if reconstruct_in_stored_order && adjust_orientation {
                    OrientationHint::ExactTransform(still_output_orientation(
                        self.orientation,
                        intrinsic_orientation,
                    ))
                } else {
                    self.orientation
                };
                let (pixels, info) = JxlDecodeJob::apply_orientation_to_pixels(pixels, info, hint)?;

                let mut details = DecodeDetails::new(info);
                details.source_encoding = Some(Box::new(result.info));
                if (self.extract_gain_map || surface_components)
                    && let Some(gm) = result.gain_map
                {
                    attach_gain_map_extras(
                        &mut details,
                        gm,
                        surface_components,
                        native_limits.as_ref(),
                        parallel,
                        stop_for_sub,
                        step_stop,
                        alloc_pref,
                        &self.cms,
                    )?;
                }
                Ok((
                    DecodeOutput::from_parts(pixels, details),
                    intrinsic_orientation,
                ))
            };

            let admission = HeaderAdmission {
                mode: CodestreamAdmission::Still(self.max_still_codestream_level),
                limits: self.limits.as_ref(),
                orientation: self.orientation,
            };

            if let Some(pulse) = self
                .pulse
                .as_ref()
                .map(|p| p as &dyn zencodec::Pulse)
                .filter(|p| zencodec::how_far::Report::may_report(*p))
            {
                use zencodec::how_far::{Complete, PhaseSpec, Report, Stages, Total};
                let cms = &self.cms;
                let make_options = || {
                    let mut options = JxlDecoderOptions::default()
                        .with_adjust_orientation(adjust_orientation && !reconstruct_in_stored_order)
                        .with_reject_progressive(reject_progressive);
                    cms.apply(&mut options);
                    if let Some(p) = parallel {
                        options = options.with_parallel(p);
                    }
                    options
                };
                let mut input: &[u8] = &self.data;
                let (stages, [header_k, decode_k, finalize_k]) = Stages::define(
                    pulse,
                    [
                        PhaseSpec::new("header", 1, Total::Exact(1)),
                        PhaseSpec::new("decode", 18, Total::Unknown).units("group passes"),
                        PhaseSpec::new("finalize", 1, Total::Exact(1)),
                    ],
                );
                return stages.complete_with_classified(is_jxl_stop, |stages| {
                    let (decoder, meta) =
                        stages
                            .begin(header_k)
                            .complete_with_classified(is_jxl_stop, |stage| {
                                let mut decoder = read_header_with_stop(
                                    &mut input,
                                    make_options,
                                    Some(admission),
                                    Some(stage),
                                )?;
                                let meta = configure_decoder_header(
                                    &mut decoder,
                                    &self.preferred,
                                    native_limits.as_ref(),
                                    cms.has_cms(),
                                    true,
                                )?;
                                stage.advance(1);
                                Ok((decoder, meta))
                            })?;
                    let (buf, final_decoder) =
                        stages
                            .begin(decode_k)
                            .complete_with_classified(is_jxl_stop, |stage| {
                                decode_frame_to_storage(
                                    decoder,
                                    &mut input,
                                    &meta,
                                    alloc_pref,
                                    None,
                                    Some(stage),
                                )
                            })?;
                    stages
                        .begin(finalize_k)
                        .complete_with_classified(is_jxl_stop, |stage| {
                            let base_opts = make_options();
                            let trailing_options = jxl::api::JxlDecoderOptions::default()
                                .with_scan_frames_only(true)
                                .with_limits(base_opts.limits().clone())
                                .with_pulse(base_opts.pulse().clone())
                                .with_adjust_orientation(base_opts.adjust_orientation());
                            let result = finish_decoded_frame(
                                final_decoder,
                                &mut input,
                                Some((&self.data, trailing_options)),
                                buf,
                                meta,
                                None,
                                Some(stage),
                            )?;
                            let out = finalize_output(result, None, Some(stage))?;
                            stage.advance(1);
                            Ok(out)
                        })
                });
            }

            let stop_arc: Option<Arc<dyn Stop>> = self.pulse.map(|p| Arc::new(p) as Arc<dyn Stop>);
            let stop_for_sub = stop_arc.clone();
            let result = decode_with_still_admission_and_cms(
                &self.data,
                native_limits.as_ref(),
                &self.preferred,
                parallel,
                stop_arc,
                None,
                adjust_orientation && !reconstruct_in_stored_order,
                reject_progressive,
                alloc_pref,
                Some(admission),
                &self.cms,
            )?;
            finalize_output(result, stop_for_sub, None)
        }
    }

    impl zencodec::decode::Decode for JxlDecoder<'_> {
        type Error = At<zencodec::CodecError>;

        fn decode(self) -> Result<DecodeOutput, At<zencodec::CodecError>> {
            self.decode_inner()
                .map(|(output, _)| output)
                .map_err(zencodec::CodecError::of)
        }
    }

    // ── JxlAnimationFrameDecoder ──────────────────────────────────────────────

    /// Animation JPEG XL decoder (fully composited, O(1)-canvas streaming frames).
    ///
    /// On the first call to `render_next_frame*()`, performs a zero-pixel
    /// header-only admission scan (`scan_frames_only`) to validate frame
    /// headers, cumulative frame/pixel/duration limits, and trailing container
    /// metadata without allocating per-frame pixel buffers. Subsequent calls
    /// decode one composited frame at a time into a single output buffer,
    /// keeping memory bounded to O(1) canvases instead of buffering all frames.
    ///
    /// An attempted native scan or decode that fails leaves this handle failed.
    /// Preflight stop checks refuse without mutating state so retries with a
    /// live pulse succeed. Native scanning and decoding poll both the borrowed
    /// per-call render pulse (without requiring `Pulse::share`) and the
    /// retained job pulse.
    pub struct JxlAnimationFrameDecoder {
        data: Vec<u8>,
        limits: Option<ResourceLimits>,
        policy: DecodePolicy,
        pulse: Option<zencodec::SharedPulse>,
        preferred: Vec<PixelFormat>,
        mode: CodestreamAdmission,
        orientation: OrientationHint,
        cms: CmsProvider,
        /// Persistent streaming decoder state (lazily initialized on first render).
        state: Option<AnimationStreamState>,
        failure: Option<AnimationFailure>,
        /// Image info, populated at open and updated with trailing metadata/frame count.
        image_info: Option<Arc<ImageInfo>>,
        /// Loop count from the image header (`None` for stills), available immediately at open.
        loop_count: Option<u32>,
        /// Current frame for borrowed access via `render_next_frame` (dropped before next decode).
        current: Option<OwnedAnimationFrame>,
        /// Number of displayed frames to skip from the front.
        start_frame_index: u32,
    }

    struct AnimationStreamState {
        decoder: Option<NativeJxlDecoder<jxl_states::WithImageInfo>>,
        offset: usize,
        meta: DecodedHeaderMeta,
        hdr: zenpixels::HdrMetadata,
        clamp: bool,
        base_image_info: ImageInfo,
        alloc_pref: zencodec::resources::AllocPreference,
        durations: Vec<zencodec::animation::FrameDuration>,
        total_frames: u32,
        loop_count: Option<u32>,
        next_frame_index: u32,
        ended: bool,
        declared_total: bool,
    }

    #[derive(Clone, Debug)]
    struct AnimationFailure(Arc<At<JxlError>>);

    impl AnimationFailure {
        fn to_codec_error(&self) -> At<zencodec::CodecError> {
            whereat::at!(zencodec::CodecError::from_parts(
                Some("zenjxl"),
                self.0.error().category(),
                Box::new(self.clone()),
            ))
        }
    }

    impl core::fmt::Display for AnimationFailure {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            self.0.fmt(f)
        }
    }

    // Keep the original located error as a typed cause on every failed render.
    impl core::error::Error for AnimationFailure {
        fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    impl JxlAnimationFrameDecoder {
        fn check_stop(&self, pulse: Option<&dyn zencodec::Pulse>) -> Result<(), At<JxlError>> {
            for control in [
                self.pulse.as_ref().map(|job| job as &dyn zencodec::Pulse),
                pulse,
            ]
            .into_iter()
            .flatten()
            {
                control
                    .check()
                    .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
            }
            Ok(())
        }

        /// Lazily run zero-pixel header-only admission (`scan_frames_only`) and
        /// initialize the persistent O(1)-canvas streaming decoder.
        fn initialize_streaming(
            &mut self,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), At<JxlError>> {
            let alloc_pref = self
                .limits
                .as_ref()
                .map(|l| l.prefer_fallible_allocations)
                .unwrap_or_default();
            let native_limits = JxlDecodeJob::to_native_limits(&self.limits);
            // Combine retained job pulse and borrowed per-call pulse cleanly
            // without duplicating the retained stop into `options.stop`.
            let combined_pulse;
            let active_pulse: Option<&dyn zencodec::Pulse> = match (self.pulse.as_ref(), pulse) {
                (Some(retained), Some(step)) => {
                    combined_pulse = zencodec::how_far::WithStop::borrowed(step, retained);
                    Some(&combined_pulse)
                }
                (Some(retained), None) => Some(retained),
                (None, Some(step)) => Some(step),
                (None, None) => None,
            };
            let active_stop: Option<&dyn Stop> = active_pulse.map(|p| p as &dyn Stop);
            let adjust_orientation = JxlDecodeJob::decoder_adjust_orientation(self.orientation);
            let cms = self.cms.clone();

            let make_options = || {
                let mut options = JxlDecoderOptions::default()
                    .with_adjust_orientation(adjust_orientation)
                    .with_reject_progressive(!self.policy.resolve_progressive(true));
                cms.apply(&mut options);
                if let Some(parallel) = policy_to_parallel(&self.limits) {
                    options = options.with_parallel(parallel);
                }
                options
            };
            let admission = HeaderAdmission {
                mode: self.mode,
                limits: self.limits.as_ref(),
                orientation: self.orientation,
            };

            // Pass 1: header-only scan (`scan_frames_only`) allocates zero
            // per-frame pixel buffers while enforcing `max_frame_headers`,
            // `max_frames`, `max_total_pixels`, `max_animation_ms`, and
            // truncation checks before delivering frame 0.
            let mut scan_input: &[u8] = &self.data;
            let mut scan_decoder = read_header_with_stop(
                &mut scan_input,
                || make_options().with_scan_frames_only(true),
                Some(admission),
                active_stop,
            )?;

            let basic_info = scan_decoder.basic_info();
            let animation_clock = basic_info
                .animation
                .as_ref()
                .map(|a| (a.tps_numerator, a.tps_denominator));
            if animation_clock.is_some_and(|(n, d)| n == 0 || d == 0) {
                return Err(whereat::at!(JxlError::MalformedImage(
                    "invalid animation clock".into()
                )));
            }
            let loop_count = basic_info.animation.as_ref().map(|a| a.num_loops);

            let meta = configure_decoder_header(
                &mut scan_decoder,
                &self.preferred,
                native_limits.as_ref(),
                cms.has_cms(),
                true,
            )?;
            // Gate O(1) single-canvas output memory upfront before allocating
            // any pixel buffer.
            if let Some(ref limits) = self.limits {
                limits
                    .check_memory(meta.buf_size as u64)
                    .map_err(|e| whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind())))?;
            }

            let hdr = hdr_metadata(&self.data, meta.intensity_target);
            let clamp = meta.should_clamp_f32(&hdr);
            let base_jxl_info = meta.to_jxl_info(hdr.clone(), None, None);
            let base_image_info = JxlDecodeJob::apply_policy(
                JxlDecodeJob::jxl_info_to_image_info(&base_jxl_info),
                &self.policy,
            );

            let mut durations = Vec::new();
            let mut total_frames = 0u32;
            let mut total_ticks: u128 = 0;

            loop {
                self.check_stop(pulse)?;
                let next_count = total_frames.checked_add(1).ok_or_else(|| {
                    whereat::at!(JxlError::InvalidInput(
                        "animation frame count overflow".into(),
                    ))
                })?;
                if let Some(ref limits) = self.limits {
                    limits.check_frames(next_count).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
                    let total_pixels = u64::from(meta.width)
                        .saturating_mul(u64::from(meta.height))
                        .saturating_mul(u64::from(next_count));
                    limits.check_total_pixels(total_pixels).map_err(|e| {
                        whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                    })?;
                }

                let result = match active_pulse {
                    Some(p) => scan_decoder.process_with_pulse(&mut scan_input, p),
                    None => scan_decoder.process(&mut scan_input),
                }
                .map_err(|e| e.map_error(map_err))?;
                let scan_fi = match result {
                    ProcessingResult::Complete { result } => result,
                    ProcessingResult::NeedsMoreInput { .. } => {
                        return Err(whereat::at!(JxlError::UnexpectedEof(
                            "JXL: insufficient data for animation frame header".into(),
                        )));
                    }
                };
                self.check_stop(pulse)?;

                let duration = if let Some((numerator, denominator)) = animation_clock {
                    let frame = scan_fi
                        .scanned_frames()
                        .get(total_frames as usize)
                        .ok_or_else(|| {
                            whereat::at!(JxlError::InvalidState(
                                "missing animation frame timing".into()
                            ))
                        })?;
                    total_ticks = total_ticks.saturating_add(u128::from(frame.duration_ticks));
                    if let Some(ref limits) = self.limits {
                        let ms = (total_ticks
                            .saturating_mul(u128::from(denominator))
                            .saturating_mul(1000))
                        .div_ceil(u128::from(numerator));
                        limits
                            .check_animation_ms(u64::try_from(ms).unwrap_or(u64::MAX))
                            .map_err(|e| {
                                whereat::at!(JxlError::LimitExceeded(e.to_string(), e.kind()))
                            })?;
                    }
                    zencodec::animation::FrameDuration::new(
                        u64::from(frame.duration_ticks) * u64::from(denominator),
                        numerator,
                    )
                    .map_err(|_| {
                        whereat::at!(JxlError::MalformedImage("invalid animation clock".into()))
                    })?
                } else {
                    zencodec::animation::FrameDuration::from_millis(0)
                };
                durations.push(duration);

                let skip_result = match active_pulse {
                    Some(p) => scan_fi.skip_frame_with_pulse(&mut scan_input, p),
                    None => scan_fi.skip_frame(&mut scan_input),
                }
                .map_err(|e| e.map_error(map_err))?;
                let next_scan = match skip_result {
                    ProcessingResult::Complete { result } => result,
                    ProcessingResult::NeedsMoreInput { .. } => {
                        return Err(whereat::at!(JxlError::UnexpectedEof(
                            "JXL: insufficient data for frame pixels".into(),
                        )));
                    }
                };

                total_frames = next_count;
                if !next_scan.has_more_frames() {
                    scan_decoder = next_scan;
                    break;
                }
                scan_decoder = next_scan;
            }

            let mut exif = scan_decoder.take_exif();
            let mut xmp = scan_decoder.take_xmp();
            macro_rules! merge_trailing {
                ($d:expr) => {{
                    let mut d = $d;
                    exif = d.take_exif().or(exif.take());
                    xmp = d.take_xmp().or(xmp.take());
                }};
            }
            let trailing = match active_pulse {
                Some(p) => scan_decoder.process_with_pulse(&mut scan_input, p),
                None => scan_decoder.process(&mut scan_input),
            };
            match trailing {
                Ok(ProcessingResult::Complete { result }) => merge_trailing!(result),
                Ok(ProcessingResult::NeedsMoreInput { fallback, .. }) => {
                    merge_trailing!(fallback)
                }
                Err(error)
                    if error.error().stop_reason().is_some()
                        || error.error().kind() == jxl::api::ErrorClass::LimitExceeded =>
                {
                    return Err(error.map_error(map_err));
                }
                Err(_) => {}
            }
            self.check_stop(pulse)?;

            // Pass 2 setup: open a persistent streaming decoder positioned
            // right after the image header, ready to decode one composited
            // frame per `render_next_frame*` call.
            let mut stream_input: &[u8] = &self.data;
            let mut stream_decoder = read_header_with_stop(
                &mut stream_input,
                make_options,
                Some(admission),
                active_stop,
            )?;
            let _ = configure_decoder_header(
                &mut stream_decoder,
                &self.preferred,
                native_limits.as_ref(),
                cms.has_cms(),
                true,
            )?;
            let offset = self.data.len() - stream_input.len();

            let jxl_info = meta.to_jxl_info(hdr.clone(), exif, xmp);
            let mut image_info = JxlDecodeJob::report_probe_for_hint(
                JxlDecodeJob::jxl_info_to_image_info(&jxl_info),
                self.orientation,
            );
            if jxl_info.has_animation {
                image_info = image_info.with_sequence(zencodec::ImageSequence::Animation {
                    frame_count: Some(total_frames),
                    loop_count,
                    random_access: false,
                });
            }
            let image_info = Arc::new(JxlDecodeJob::apply_policy(image_info, &self.policy));

            self.image_info = Some(image_info);
            self.state = Some(AnimationStreamState {
                decoder: Some(stream_decoder),
                offset,
                meta,
                hdr,
                clamp,
                base_image_info,
                alloc_pref,
                durations,
                total_frames,
                loop_count,
                next_frame_index: 0,
                ended: false,
                declared_total: false,
            });

            Ok(())
        }

        fn decode_one_visible_frame(
            &mut self,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<Option<OwnedAnimationFrame>, At<JxlError>> {
            let combined_pulse;
            let active_pulse: Option<&dyn zencodec::Pulse> = match (self.pulse.as_ref(), pulse) {
                (Some(retained), Some(step)) => {
                    combined_pulse = zencodec::how_far::WithStop::borrowed(step, retained);
                    Some(&combined_pulse)
                }
                (Some(retained), None) => Some(retained),
                (None, Some(step)) => Some(step),
                (None, None) => None,
            };

            loop {
                if let Some(p) = active_pulse {
                    p.check()
                        .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
                }
                let state = self
                    .state
                    .as_mut()
                    .expect("animation stream initialized before frame decode");
                if state.ended {
                    return Ok(None);
                }
                let decoder = state.decoder.take().ok_or_else(|| {
                    whereat::at!(JxlError::InvalidState(
                        "animation decoder not active".into(),
                    ))
                })?;
                let mut input: &[u8] = &self.data[state.offset..];
                let result = match active_pulse {
                    Some(p) => decoder.process_with_pulse(&mut input, p),
                    None => decoder.process(&mut input),
                }
                .map_err(|e| e.map_error(map_err))?;
                let decoder_fi = match result {
                    ProcessingResult::Complete { result } => result,
                    ProcessingResult::NeedsMoreInput { .. } => {
                        return Err(whereat::at!(JxlError::UnexpectedEof(
                            "JXL: insufficient data for animation frame header".into(),
                        )));
                    }
                };
                if !state.declared_total
                    && let Some(p) = active_pulse
                    && zencodec::how_far::Report::may_report(p)
                {
                    state.declared_total = true;
                    let (units, is_last) = decoder_fi.frame_work_units();
                    let total = if state.total_frames == 1 && is_last {
                        zencodec::how_far::Total::Exact(units)
                    } else {
                        zencodec::how_far::Total::Estimated(
                            units.saturating_mul(u64::from(state.total_frames)),
                        )
                    };
                    let _ = p.set_total(total);
                }
                if let Some(p) = active_pulse {
                    p.check()
                        .map_err(|reason| whereat::at!(JxlError::Cancelled(reason)))?;
                }

                let frame_index = state.next_frame_index;
                let duration = state
                    .durations
                    .get(frame_index as usize)
                    .copied()
                    .ok_or_else(|| {
                        whereat::at!(JxlError::InvalidState(
                            "missing animation frame timing".into(),
                        ))
                    })?;

                let mut buf = alloc_pixel_storage(
                    state.meta.chosen.channel_type,
                    state.alloc_pref,
                    state.meta.buf_size,
                )?;
                let output = JxlOutputBuffer::new(
                    buf.as_bytes_mut(),
                    state.meta.height as usize,
                    state.meta.bytes_per_row,
                );

                let result = match active_pulse {
                    Some(p) => decoder_fi.process_with_pulse(&mut input, &mut [output], p),
                    None => decoder_fi.process(&mut input, &mut [output]),
                }
                .map_err(|e| e.map_error(map_err))?;
                let next_decoder = match result {
                    ProcessingResult::Complete { result } => result,
                    ProcessingResult::NeedsMoreInput { .. } => {
                        return Err(whereat::at!(JxlError::UnexpectedEof(
                            "JXL: insufficient data for frame pixels".into(),
                        )));
                    }
                };

                state.offset = self.data.len() - input.len();
                state.next_frame_index = frame_index.saturating_add(1);
                let has_more = next_decoder.has_more_frames();
                state.ended = !has_more;
                state.decoder = Some(next_decoder);

                // Frames before `start_frame_index` are still decoded so
                // reference/blend state stays exact, then immediately dropped
                // to keep peak memory O(1).
                if frame_index < self.start_frame_index {
                    continue;
                }

                if state.clamp {
                    clamp_f32_buf(buf.as_bytes_mut());
                }
                let pixel_buf = adopt_pixels(
                    buf,
                    state.meta.width,
                    state.meta.height,
                    state.meta.bytes_per_row,
                    state.meta.spec.clone(),
                )?
                .with_origin(state.meta.origin.clone())
                .with_hdr(state.hdr.clone());
                let (pixel_buf, _) = JxlDecodeJob::apply_orientation_to_pixels(
                    pixel_buf,
                    state.base_image_info.clone(),
                    self.orientation,
                )?;
                return Ok(Some(OwnedAnimationFrame::with_duration(
                    pixel_buf,
                    duration,
                    frame_index,
                )));
            }
        }

        fn decode_next_frame(
            &mut self,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<Option<OwnedAnimationFrame>, At<zencodec::CodecError>> {
            if let Some(failure) = &self.failure {
                return Err(failure.to_codec_error());
            }
            // Preflight stop refuses without mutating handle state or consuming
            // the next frame, so retries with a live pulse succeed.
            self.check_stop(pulse).map_err(zencodec::CodecError::of)?;
            if self.state.is_none()
                && let Err(error) = self.initialize_streaming(pulse)
            {
                // Do not restart native header-work accounting on a render retry.
                let failure = AnimationFailure(Arc::new(error));
                let error = failure.to_codec_error();
                self.failure = Some(failure);
                return Err(error);
            }
            // Drop any previously borrowed frame before allocating the next
            // canvas so peak output storage stays strictly O(1).
            self.current = None;
            match self.decode_one_visible_frame(pulse) {
                Ok(frame) => Ok(frame),
                Err(error) => {
                    if let Some(state) = self.state.as_mut() {
                        state.decoder = None;
                    }
                    let failure = AnimationFailure(Arc::new(error));
                    let error = failure.to_codec_error();
                    self.failure = Some(failure);
                    Err(error)
                }
            }
        }
    }

    impl zencodec::decode::AnimationFrameDecoder for JxlAnimationFrameDecoder {
        type Error = At<zencodec::CodecError>;

        fn wrap_sink_error(err: SinkError) -> At<zencodec::CodecError> {
            JxlError::Sink(err).into()
        }

        fn info(&self) -> &ImageInfo {
            self.image_info
                .as_ref()
                .expect("info() called before initialization")
        }

        fn frame_count(&self) -> Option<u32> {
            self.state.as_ref().map(|s| s.total_frames)
        }

        fn loop_count(&self) -> Option<u32> {
            self.state
                .as_ref()
                .map_or(self.loop_count, |s| s.loop_count)
        }

        fn render_next_frame(
            &mut self,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<Option<AnimationFrame<'_>>, At<zencodec::CodecError>> {
            self.current = self.decode_next_frame(pulse)?;
            Ok(self.current.as_ref().map(|f| f.as_animation_frame()))
        }

        fn render_next_frame_to_sink(
            &mut self,
            pulse: Option<&dyn zencodec::Pulse>,
            sink: &mut dyn zencodec::decode::DecodeRowSink,
        ) -> Result<Option<OutputInfo>, At<zencodec::CodecError>> {
            // Drives O(1)-canvas `render_next_frame` + `wrap_sink_error` and
            // avoids invoking `sink.begin()` if frame decoding fails or stops.
            zencodec::helpers::copy_frame_to_sink(self, pulse, sink)
        }

        fn render_next_frame_owned(
            &mut self,
            pulse: Option<&dyn zencodec::Pulse>,
        ) -> Result<Option<OwnedAnimationFrame>, At<zencodec::CodecError>> {
            self.decode_next_frame(pulse)
        }
    }
}

// ── Re-exports ──────────────────────────────────────────────────────────────

#[cfg(feature = "encode")]
pub use encoding::{
    GainMapData, JxlAnimationFrameEncoder, JxlCustomParams, JxlEncodeJob, JxlEncoder,
    JxlEncoderConfig, JxlRowEncoder,
};

#[cfg(all(feature = "encode", feature = "__expert"))]
pub use encoding::{DistanceSource, JxlEncodePlan, LosslessPlan, LossyPlan};

#[cfg(feature = "decode")]
pub use decoding::{JxlAnimationFrameDecoder, JxlDecodeJob, JxlDecoder, JxlDecoderConfig};

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "encode", feature = "decode"))]
    use super::*;
    #[cfg(feature = "decode")]
    use alloc::borrow::Cow;
    #[cfg(any(feature = "encode", feature = "decode"))]
    use alloc::vec;
    #[cfg(feature = "encode")]
    use alloc::vec::Vec;

    #[cfg(feature = "encode")]
    #[test]
    fn encoder_config_defaults() {
        use zencodec::encode::EncoderConfig;
        let config = JxlEncoderConfig::new();
        assert_eq!(JxlEncoderConfig::format(), ImageFormat::Jxl);
        assert!(!JxlEncoderConfig::supported_pixel_formats().is_empty());
        assert!(config.resolved_target_fidelity().is_none());
        assert!(config.generic_effort().is_none());
        assert!(config.lossy_config().is_some());
    }

    #[cfg(feature = "encode")]
    #[test]
    fn encoder_config_quality_effort() {
        use zencodec::encode::{EncoderConfig, Fidelity};
        let config = JxlEncoderConfig::new()
            .with_fidelity(Fidelity::codec_quality(85.0))
            .with_generic_effort(7);
        assert_eq!(
            config.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(85.0))
        );
        assert_eq!(config.generic_effort(), Some(7));
    }

    #[cfg(feature = "encode")]
    #[test]
    fn encoder_config_lossless() {
        use zencodec::encode::{EncoderConfig, Fidelity};
        let config = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
        assert_eq!(config.resolved_target_fidelity(), Some(Fidelity::Lossless));
        assert!(config.lossless_config().is_some());
        assert!(config.lossy_config().is_none());
    }

    #[cfg(feature = "encode")]
    #[test]
    fn fidelity_targets_roundtrip() {
        use zencodec::encode::{EncoderConfig, Fidelity};

        // Native modular lossless.
        let ll = JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless);
        assert_eq!(ll.resolved_target_fidelity(), Some(Fidelity::Lossless));
        assert!(ll.lossless_config().is_some());

        // Native VarDCT butteraugli distance round-trips as itself.
        let bt = JxlEncoderConfig::new().with_fidelity(Fidelity::butteraugli(2.0));
        assert_eq!(
            bt.resolved_target_fidelity(),
            Some(Fidelity::butteraugli(2.0))
        );
        assert!(bt.lossy_config().is_some());

        // Codec quality dial round-trips as itself.
        let cq = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(80.0));
        assert_eq!(
            cq.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(80.0))
        );

        // No native SSIM2 in jxl: the score maps onto the quality dial and is
        // reported as codec_quality (honest that no SSIM2 convergence happened).
        let s2 = JxlEncoderConfig::new().with_fidelity(Fidelity::ssim2(90.0));
        assert_eq!(
            s2.resolved_target_fidelity(),
            Some(Fidelity::codec_quality(90.0))
        );
    }

    #[cfg(feature = "encode")]
    #[test]
    fn quality_sets_correct_distance() {
        use zencodec::encode::{EncoderConfig, Fidelity};
        // Generic quality 90 is calibrated to JXL-native ~84.2,
        // which maps to butteraugli distance via quality_to_distance().
        let config = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(90.0));
        let calibrated = calibrated_jxl_quality(90.0);
        let expected_distance = quality_to_distance(calibrated);
        let lossy = config.lossy_config().unwrap();
        assert!(
            (lossy.distance() - expected_distance).abs() < 0.001,
            "expected distance {expected_distance}, got {}",
            lossy.distance()
        );
    }

    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn roundtrip_rgb8() {
        use zencodec::decode::Decode;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 64u32;
        let height = 64u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgb { r: v, g: v, b: v }
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        assert!(!output.data().is_empty());
        assert_eq!(output.format(), ImageFormat::Jxl);

        // Decode back
        use zencodec::decode::{DecodeJob, DecoderConfig};
        let dec_config = JxlDecoderConfig::new();
        let decoder = dec_config
            .job()
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        let decoded = decoder.decode().unwrap();
        assert_eq!(decoded.width(), width);
        assert_eq!(decoded.height(), height);
    }

    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn roundtrip_rgba8() {
        use zencodec::decode::Decode;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 32u32;
        let height = 32u32;
        let pixels: Vec<rgb::Rgba<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgba {
                    r: v,
                    g: v,
                    b: v,
                    a: 255,
                }
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgba<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGBA8_SRGB,
        )
        .unwrap();

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        assert!(!output.data().is_empty());

        use zencodec::decode::{DecodeJob, DecoderConfig};
        let dec_config = JxlDecoderConfig::new();
        let decoder = dec_config
            .job()
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        let decoded = decoder.decode().unwrap();
        assert_eq!(decoded.width(), width);
        assert_eq!(decoded.height(), height);
    }

    #[cfg(feature = "encode")]
    #[test]
    fn supported_descriptors_includes_rgbx_and_bgrx() {
        use zencodec::encode::EncoderConfig;
        let desc = JxlEncoderConfig::supported_pixel_formats();
        assert!(
            desc.contains(&zenpixels::PixelFormat::RGBX8_SRGB),
            "RGBX8_SRGB must be in supported_pixel_formats"
        );
        assert!(
            desc.contains(&zenpixels::PixelFormat::BGRX8_SRGB),
            "BGRX8_SRGB must be in supported_pixel_formats"
        );
    }

    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn encode_rgbx8_roundtrip() {
        use zencodec::decode::Decode;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zenpixels::PixelView;

        let w = 16u32;
        let h = 16u32;
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&[255, 128, 0, 0x13]);
        }
        let slice = PixelView::new(
            &buf,
            w,
            h,
            (w * 4) as usize,
            &zenpixels::formats::RGBX8_SRGB,
        )
        .unwrap();

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(slice).unwrap();
        assert!(!output.data().is_empty());

        // Verify decode back to RGB (no alpha channel expected).
        use zencodec::decode::{DecodeJob, DecoderConfig};
        let dec = JxlDecoderConfig::new();
        let decoder = dec
            .job()
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        let decoded = decoder.decode().unwrap();
        assert_eq!(decoded.width(), w);
        assert_eq!(decoded.height(), h);
    }

    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn encode_bgrx8_roundtrip() {
        use zencodec::decode::Decode;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zenpixels::PixelView;

        let w = 16u32;
        let h = 16u32;
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            // BGR order with padding: B=0, G=128, R=255, pad
            buf.extend_from_slice(&[0, 128, 255, 0x42]);
        }
        let slice = PixelView::new(
            &buf,
            w,
            h,
            (w * 4) as usize,
            &zenpixels::formats::BGRX8_SRGB,
        )
        .unwrap();

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(slice).unwrap();
        assert!(!output.data().is_empty());

        use zencodec::decode::{DecodeJob, DecoderConfig};
        let dec = JxlDecoderConfig::new();
        let decoder = dec
            .job()
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        let decoded = decoder.decode().unwrap();
        assert_eq!(decoded.width(), w);
        assert_eq!(decoded.height(), h);
    }

    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn encode_rgbx8_smaller_than_rgba() {
        // RGBX8 encodes as 3-channel RGB; an RGBA8 encode of the same data
        // with non-opaque alpha bytes stored in byte 3 would be larger or
        // different. Confirm RGBX output matches RGB output byte-for-byte.
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zenpixels::PixelView;

        let w = 16u32;
        let h = 16u32;
        let mut rgbx = Vec::with_capacity((w * h * 4) as usize);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for i in 0..(w * h) {
            let r = (i & 0xff) as u8;
            let g = ((i >> 1) & 0xff) as u8;
            let b = ((i >> 2) & 0xff) as u8;
            rgbx.extend_from_slice(&[r, g, b, 0x55]);
            rgb.extend_from_slice(&[r, g, b]);
        }

        let rgbx_slice = PixelView::new(
            &rgbx,
            w,
            h,
            (w * 4) as usize,
            &zenpixels::formats::RGBX8_SRGB,
        )
        .unwrap();
        let rgb_slice =
            PixelView::new(&rgb, w, h, (w * 3) as usize, &zenpixels::formats::RGB8_SRGB).unwrap();

        let rgbx_out = JxlEncoderConfig::new()
            .with_fidelity(zencodec::encode::Fidelity::Lossless)
            .job()
            .encoder()
            .unwrap()
            .encode(rgbx_slice)
            .unwrap();
        let rgb_out = JxlEncoderConfig::new()
            .with_fidelity(zencodec::encode::Fidelity::Lossless)
            .job()
            .encoder()
            .unwrap()
            .encode(rgb_slice)
            .unwrap();

        assert_eq!(
            rgbx_out.data(),
            rgb_out.data(),
            "RGBX8 must encode identically to RGB8 (padding byte stripped)"
        );
    }

    #[cfg(feature = "decode")]
    #[test]
    fn probe_returns_info() {
        // Encode a minimal image to probe
        #[cfg(feature = "encode")]
        {
            use zencodec::decode::{DecodeJob, DecoderConfig};
            use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

            let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 4];
            let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
                pixels,
                2,
                2,
                zenpixels::PixelFormat::RGB8_SRGB,
            )
            .unwrap();

            let config =
                JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
            let encoder = config.job().encoder().unwrap();
            let output = encoder.encode(buf.as_view()).unwrap();

            let dec_config = JxlDecoderConfig::new();
            let job = dec_config.job();
            let info = job.probe(output.data()).unwrap();
            assert_eq!(info.width, 2);
            assert_eq!(info.height, 2);
            assert_eq!(info.format, ImageFormat::Jxl);
        }
    }

    #[cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]
    #[test]
    fn metadata_cicp_round_trips_via_enum_color() {
        use zencodec::decode::{DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zencodec::{Cicp, Metadata};

        let width = 16u32;
        let height = 16u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgb {
                    r: v,
                    g: 0,
                    b: 255 - v,
                }
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        // Encode with a Display-P3 CICP in the metadata (no ICC). It must drive
        // the codestream enum color encoding (the JXL CICP fix).
        let meta = Metadata::none().with_cicp(Cicp::DISPLAY_P3);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .encoder()
            .unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        // The P3 CICP must survive via the codestream enum color.
        let info = JxlDecoderConfig::new().job().probe(output.data()).unwrap();
        assert_eq!(
            info.source_color.cicp,
            Some(Cicp::DISPLAY_P3),
            "Display-P3 CICP should round-trip through the JXL codestream enum color"
        );
    }

    #[cfg(all(feature = "encode", feature = "decode", feature = "zencodec"))]
    #[test]
    fn cicp_p3_and_pq_headers_use_relative_intent() {
        use jxl::api::{JxlColorEncoding, JxlColorProfile, JxlDecoder, JxlDecoderOptions};
        use jxl::api::{ProcessingResult, states};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zencodec::{Cicp, Metadata};

        for cicp in [Cicp::DISPLAY_P3, Cicp::new(12, 16, 0, true)] {
            let pixels = vec![rgb::Rgb::new(17u8, 93, 211); 4];
            let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
                pixels,
                2,
                2,
                zenpixels::PixelFormat::RGB8_SRGB,
            )
            .unwrap();
            let encoder = JxlEncoderConfig::new()
                .with_fidelity(zencodec::encode::Fidelity::Lossless)
                .job()
                .with_unfiltered_metadata(zenmeta::metadata::filter(
                    &Metadata::none().with_cicp(cicp),
                    &zencodec::MetadataPolicy::PreserveExact,
                ))
                .encoder()
                .unwrap();
            let output = encoder.encode(buf.as_view()).unwrap();
            let mut input = output.data();
            let mut decoder = JxlDecoder::<states::Initialized>::new(JxlDecoderOptions::default());
            let header = loop {
                match decoder.process(&mut input).unwrap() {
                    ProcessingResult::Complete { result } => break result,
                    ProcessingResult::NeedsMoreInput { fallback, .. } => {
                        assert!(!input.is_empty(), "incomplete color header");
                        decoder = fallback;
                    }
                }
            };
            let JxlColorProfile::Simple(JxlColorEncoding::RgbColorSpace {
                rendering_intent, ..
            }) = header.embedded_color_profile()
            else {
                panic!("expected RGB enum color encoding");
            };
            assert_eq!(*rendering_intent as u8, 1, "Relative intent for {cicp:?}");
            let decoded = crate::decode(output.data(), None, &[]).unwrap();
            assert_eq!(
                decoded.pixels.into_vec::<u8>().unwrap(),
                [17u8, 93, 211].repeat(4)
            );
        }
    }

    /// A BT.2100-PQ source re-tags the decode descriptor with PQ transfer +
    /// BT.2020 primaries (native HDR signaling) at both probe (`output_info`)
    /// and full-decode level. The decoder renders into the signaled encoding,
    /// so the descriptor must stop claiming sRGB for HDR streams.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn decode_descriptor_carries_cicp_pq_hdr() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zencodec::{Cicp, Metadata};
        use zenpixels::{Primaries, Transfer};

        let width = 16u32;
        let height = 16u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgb { r: v, g: v, b: v }
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let meta = Metadata::none().with_cicp(Cicp::BT2100_PQ_RGB);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .encoder()
            .unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        // Probe level: output_info's native format carries PQ + BT.2020.
        let oi = JxlDecoderConfig::new()
            .job()
            .output_info(output.data())
            .unwrap();
        assert!(matches!(
            oi.native_format.color(),
            zenpixels::ColorSpace::Rgb {
                transfer: Transfer::Pq,
                primaries: Primaries::Bt2020,
                ..
            }
        ));

        // Full decode: the buffer descriptor carries PQ + BT.2020 (the
        // decoder rendered into the signaled encoding).
        let decoded = JxlDecoderConfig::new()
            .job()
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap()
            .decode()
            .unwrap();
        let buf = decoded.into_buffer();
        assert!(matches!(
            buf.format().color(),
            zenpixels::ColorSpace::Rgb {
                transfer: Transfer::Pq,
                primaries: Primaries::Bt2020,
                ..
            }
        ));
    }

    #[cfg(feature = "decode")]
    #[test]
    fn streaming_decoder_unsupported() {
        use zencodec::decode::{DecodeJob, DecoderConfig};
        use zencodec::{CodecErrorExt, UnsupportedOperation};

        let dec_config = JxlDecoderConfig::new();
        let job = dec_config.job();
        let result = job.streaming_decoder(Cow::Borrowed(&[0xFF]), &[]);
        match result {
            Err(err) => {
                assert_eq!(
                    err.error().unsupported_operation(),
                    Some(&UnsupportedOperation::RowLevelDecode)
                );
            }
            Ok(_) => panic!("expected error"),
        }
    }

    /// Forcing test for the **envelope** error pattern (Pattern B): driving the
    /// decoder through `DynDecoderConfig` erases the error to `BoxedError`
    /// (`Box<dyn Error + Send + Sync>`), yet a generic consumer still recovers the
    /// codec-agnostic [`ErrorCategory`] *and* the originating codec name from the
    /// [`CodecError`] envelope. Under Pattern A (`type Error = At<JxlError>`) both
    /// recoveries would be `None` after erasure — there would be no `CodecError`
    /// to downcast to. This is the whole reason the trait impls return the
    /// envelope rather than the typed error.
    #[cfg(feature = "decode")]
    #[test]
    fn dyn_dispatch_preserves_category_and_codec_through_erasure() {
        use zencodec::decode::DynDecoderConfig;
        use zencodec::errors::{CodecError, CodecErrorExt, ErrorCategory, ImageError};

        // Bad JXL magic, long enough to clear any "insufficient data for header"
        // guard: the decoder reads the (invalid) signature and rejects the
        // bitstream as malformed rather than asking for more input.
        let malformed = [0xABu8; 256];

        let dyn_cfg: &dyn DynDecoderConfig = &JxlDecoderConfig::new();
        let erased = dyn_cfg
            .dyn_job()
            .probe(&malformed)
            .expect_err("malformed JXL must fail to probe");

        // The coarse category survives erasure to a plain `Box<dyn Error>`.
        assert_eq!(
            erased.error_category(),
            Some(ErrorCategory::Image(ImageError::Malformed)),
            "bad JXL magic must categorize as Image(Malformed) through dyn dispatch"
        );
        // ...and so does the codec name, so a consumer can tell codecs apart.
        assert_eq!(
            erased.codec_error().and_then(CodecError::codec),
            Some("zenjxl"),
            "the originating codec must be recoverable through dyn dispatch"
        );
    }

    #[cfg(feature = "encode")]
    #[test]
    fn capabilities_correct() {
        use zencodec::encode::EncoderConfig;
        let caps = JxlEncoderConfig::capabilities();
        assert!(caps.lossy());
        assert!(caps.lossless());
        assert!(caps.hdr());
        assert!(caps.native_gray());
        assert!(caps.native_alpha());
        assert!(caps.native_16bit(), "native_16bit should be reported");
        assert!(caps.native_f32());
        assert!(
            caps.push_rows(),
            "push_rows should be reported since push_rows/finish are implemented"
        );
        assert!(caps.animation());
        assert!(caps.enforces_max_pixels());
        assert!(caps.enforces_max_memory());
        assert!(caps.stop());
        assert!(caps.gain_map());
        assert_eq!(caps.threads_supported_range(), (1, u16::MAX));
    }

    #[cfg(feature = "decode")]
    #[test]
    fn decode_capabilities_correct() {
        use zencodec::decode::DecoderConfig;
        let caps = JxlDecoderConfig::capabilities();
        assert!(caps.icc());
        assert!(caps.cicp());
        assert!(caps.hdr());
        assert!(caps.native_gray());
        assert!(caps.native_16bit());
        assert!(caps.native_f32());
        assert!(caps.native_alpha());
        assert!(caps.animation());
        assert!(caps.cheap_probe());
        assert!(caps.enforces_max_pixels());
        assert!(
            caps.enforces_max_memory(),
            "enforces_max_memory should be reported"
        );
        let expected_max = if cfg!(feature = "threads") {
            u16::MAX
        } else {
            1
        };
        assert_eq!(caps.threads_supported_range(), (1, expected_max));
        assert!(caps.exif());
        assert!(caps.xmp());
        assert!(caps.gain_map());
    }

    #[cfg(feature = "encode")]
    #[test]
    fn encode_descriptors_cover_all_layouts() {
        use zencodec::encode::EncoderConfig;
        let descs = JxlEncoderConfig::supported_pixel_formats();
        // Should include RGB, RGBA, BGRA, Gray, GrayAlpha across U8/U16/F32
        assert!(descs.len() >= 13);
    }

    #[cfg(feature = "decode")]
    #[test]
    fn decode_descriptors_cover_all_layouts() {
        use zencodec::decode::DecoderConfig;
        let descs = JxlDecoderConfig::supported_pixel_formats();
        // Should include RGB, RGBA, Gray, GrayAlpha across U8/U16/F32
        assert!(descs.len() >= 12);
    }

    /// Encode with SingleThread threading policy and verify output is valid.
    #[cfg(feature = "encode")]
    #[test]
    fn encode_single_thread() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zencodec::{ResourceLimits, ThreadingPolicy};

        let width = 16u32;
        let height = 16u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgb { r: v, g: v, b: v }
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().with_limits(limits).encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        assert!(!output.data().is_empty());
        assert_eq!(output.format(), ImageFormat::Jxl);
    }

    /// Roundtrip encode+decode with SingleThread threading policy.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn roundtrip_single_thread() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zencodec::{ResourceLimits, ThreadingPolicy};

        let width = 16u32;
        let height = 16u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgb { r: v, g: v, b: v }
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);

        // Encode with single thread
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().with_limits(limits).encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();
        assert!(!output.data().is_empty());

        // Decode with single thread
        let dec_config = JxlDecoderConfig::new();
        let decoder = dec_config
            .job()
            .with_limits(limits)
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        let decoded = decoder.decode().unwrap();
        assert_eq!(decoded.width(), width);
        assert_eq!(decoded.height(), height);
    }

    /// Verify codec quality round-trips as the original value, not the calibrated one.
    #[cfg(feature = "encode")]
    #[test]
    fn generic_quality_roundtrips() {
        use zencodec::encode::{EncoderConfig, Fidelity};
        for q in [0.0, 10.0, 25.0, 50.0, 75.0, 85.0, 90.0, 95.0, 100.0] {
            let config = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(q));
            assert_eq!(
                config.resolved_target_fidelity(),
                Some(Fidelity::codec_quality(q)),
                "resolved_target_fidelity() should return original value {q}, not calibrated"
            );
        }
    }

    /// Verify calibrated quality is used internally for distance.
    #[cfg(feature = "encode")]
    #[test]
    fn calibrated_quality_used_for_distance() {
        use zencodec::encode::{EncoderConfig, Fidelity};
        // Generic quality 50 calibrates to ~48.5, which gives distance ~4.15
        let config = JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(50.0));
        let calibrated = calibrated_jxl_quality(50.0);
        let expected_distance = quality_to_distance(calibrated);
        let lossy = config.lossy_config().unwrap();
        assert!(
            (lossy.distance() - expected_distance).abs() < 0.01,
            "distance should reflect calibrated quality, not raw generic quality"
        );
        // The calibrated distance should differ from non-calibrated
        let naive_distance = quality_to_distance(50.0);
        assert!(
            (expected_distance - naive_distance).abs() > 0.01,
            "calibration should change the distance (got same value)"
        );
    }

    /// Verify info() works before render_next_frame is called.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn animation_frame_decoder_info_before_render() {
        use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        // Encode a minimal image.
        let width = 4u32;
        let height = 4u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![
            rgb::Rgb {
                r: 128,
                g: 64,
                b: 32
            };
            16
        ];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        // Create a full frame decoder but do NOT call render_next_frame yet.
        let dec_config = JxlDecoderConfig::new();
        let ffd = dec_config
            .job()
            .animation_frame_decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();

        // info() should return valid data without panicking.
        let info = ffd.info();
        assert_eq!(info.width, width);
        assert_eq!(info.height, height);
        assert_eq!(info.format, ImageFormat::Jxl);
    }

    /// H2 (audit): animation decode must gate accumulated retained-frame
    /// memory against ResourceLimits.max_memory_bytes.
    ///
    /// We encode a 4-frame animation, then ask the animation decoder to
    /// render under a memory cap that's too tight to hold even the first
    /// decoded frame. The first call to `render_next_frame` must error.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn animation_decode_respects_max_memory_bytes() {
        use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
        use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
        use zencodec::{ResourceLimits, ThreadingPolicy};
        use zenpixels::PixelView;

        // Encode a 4-frame 8x8 RGB animation with lossless to keep deps low.
        let width = 8u32;
        let height = 8u32;
        let stride = (width as usize) * 3;
        let frame_pixels = stride * height as usize;
        let make_frame = |seed: u8| -> Vec<u8> {
            (0..frame_pixels)
                .map(|i| seed.wrapping_add(i as u8))
                .collect()
        };
        let limits_for_encode = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let mut enc = config
            .job()
            .with_limits(limits_for_encode)
            .animation_frame_encoder()
            .unwrap();
        for seed in 0u8..4 {
            let frame = make_frame(seed * 17);
            let slice = PixelView::new(
                &frame,
                width,
                height,
                stride,
                &zenpixels::formats::RGB8_SRGB,
            )
            .unwrap();
            enc.push_frame(
                slice,
                zencodec::animation::FrameDuration::from_millis(100),
                None,
            )
            .unwrap();
        }
        let encoded = AnimationFrameEncoder::finish(enc, None).unwrap();

        // Decode with a max_memory_bytes cap below one frame's retained bytes
        // (8 * 8 * 4 = 256 for RGBA8 native output; cap at 128).
        let dec_limits = ResourceLimits::none()
            .with_threading(ThreadingPolicy::Sequential)
            .with_max_memory(128);
        let dec_config = JxlDecoderConfig::new();
        let mut ffd = dec_config
            .job()
            .with_limits(dec_limits)
            .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
            .unwrap();

        // First render call triggers decode_all_frames and must fail with
        // a LimitExceeded error from the new accumulated_bytes gate.
        let result = ffd.render_next_frame(None);
        assert!(
            result.is_err(),
            "animation render under tight memory cap must error, got Ok"
        );
    }

    /// H2 (audit): animation decode must also gate frame count via
    /// ResourceLimits.max_frames. Encode 3 frames, cap to 2, expect error.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn animation_decode_respects_max_frames() {
        use zencodec::decode::{AnimationFrameDecoder, DecodeJob, DecoderConfig};
        use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
        use zencodec::{ResourceLimits, ThreadingPolicy};
        use zenpixels::PixelView;

        let width = 4u32;
        let height = 4u32;
        let stride = (width as usize) * 3;
        let frame_pixels = stride * height as usize;
        let make_frame = |seed: u8| -> Vec<u8> {
            (0..frame_pixels)
                .map(|i| seed.wrapping_add(i as u8))
                .collect()
        };
        let enc_limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let mut enc = config
            .job()
            .with_limits(enc_limits)
            .animation_frame_encoder()
            .unwrap();
        for seed in 0u8..3 {
            let frame = make_frame(seed * 23);
            let slice = PixelView::new(
                &frame,
                width,
                height,
                stride,
                &zenpixels::formats::RGB8_SRGB,
            )
            .unwrap();
            enc.push_frame(
                slice,
                zencodec::animation::FrameDuration::from_millis(50),
                None,
            )
            .unwrap();
        }
        let encoded = AnimationFrameEncoder::finish(enc, None).unwrap();

        let dec_limits = ResourceLimits::none()
            .with_threading(ThreadingPolicy::Sequential)
            .with_max_frames(2);
        let dec_config = JxlDecoderConfig::new();
        let mut ffd = dec_config
            .job()
            .with_limits(dec_limits)
            .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
            .unwrap();
        let result = ffd.render_next_frame(None);
        assert!(
            result.is_err(),
            "animation render with 3 frames under max_frames=2 must error"
        );
    }

    /// Animation EXIF/XMP: the adapter wraps the animation codestream with
    /// jxl-encoder's `wrap_in_container`, in libjxl's box order (the
    /// codestream header in the first `jxlp` box, then Exif and XMP, then the
    /// frames, and no box after them). Assert that order, that the metadata
    /// round-trips through a real decode and that every frame still renders,
    /// for 8-bit and for 16-bit lossless (which jxl-encoder returns as a
    /// level-10 container, which the wrap used to nest whole).
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn animation_exif_xmp_roundtrip() {
        use core::num::NonZeroU64;
        use zencodec::animation::FrameDuration;
        use zencodec::decode::{AnimationFrameDecoder, Decode, DecodeJob, DecoderConfig};
        use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
        use zencodec::{ResourceLimits, ThreadingPolicy};
        use zenpixels::{PixelFormat, PixelView};

        /// Top-level box types of a container.
        fn box_types(data: &[u8]) -> Vec<[u8; 4]> {
            let mut out = Vec::new();
            let mut pos = 0;
            while pos + 8 <= data.len() {
                let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                out.push(data[pos + 4..pos + 8].try_into().unwrap());
                pos += if size == 0 { data.len() - pos } else { size };
            }
            out
        }

        let width = 4u32;
        let height = 4u32;
        let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x02";
        let xmp_data: &[u8] = b"<xmp>anim</xmp>";

        for (descriptor, bytes_per_sample, layout) in [
            (PixelFormat::RGB8_SRGB, 1usize, vec![*b"JXL ", *b"ftyp"]),
            (
                PixelFormat::RGB16_SRGB,
                2,
                vec![*b"JXL ", *b"ftyp", *b"jxll"],
            ),
        ] {
            let stride = (width as usize) * 3 * bytes_per_sample;
            let frame_bytes = stride * height as usize;
            let make_frame = |seed: u8| -> Vec<u8> {
                (0..frame_bytes)
                    .map(|i| seed.wrapping_add(i as u8))
                    .collect()
            };
            let meta = zencodec::Metadata::none()
                .with_exif(exif_data)
                .with_xmp(xmp_data);

            let enc_limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
            let config =
                JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
            let mut enc = config
                .job()
                .with_limits(enc_limits)
                .with_unfiltered_metadata(zenmeta::metadata::filter(
                    &meta,
                    &zencodec::MetadataPolicy::PreserveExact,
                ))
                .animation_frame_encoder()
                .unwrap();
            for seed in 0u8..2 {
                let frame = make_frame(seed.wrapping_mul(41));
                let slice = PixelView::new(&frame, width, height, stride, &descriptor).unwrap();
                enc.push_frame(
                    slice,
                    zencodec::animation::FrameDuration::from_millis(50),
                    None,
                )
                .unwrap();
            }
            let encoded = AnimationFrameEncoder::finish(enc, None).unwrap();

            // libjxl's box order: the header part, Exif, XMP, then the frames.
            let mut expected = layout;
            expected.extend([*b"jxlp", *b"Exif", *b"xml ", *b"jxlp"]);
            assert_eq!(box_types(encoded.data()), expected, "{descriptor:?}");

            let dec_limits = ResourceLimits::none().with_threading(ThreadingPolicy::Sequential);
            let defaults = JxlDecoderConfig::new();
            let dec_config = if bytes_per_sample == 1 {
                let first = crate::decode::decode(encoded.data(), None, &[]).unwrap();
                assert_eq!(first.info.exif.as_deref(), Some(exif_data));
                assert_eq!(first.info.xmp.as_deref(), Some(xmp_data));
                defaults
            } else {
                let assert_modular_limit = |error: &At<zencodec::CodecError>| {
                    assert!(
                        matches!(
                            zencodec::find_cause::<JxlError>(error),
                            Some(JxlError::Decode(jxl::api::Error::LimitExceeded {
                                resource: "modular buffer bits",
                                actual: 32,
                                limit: 16,
                            }))
                        ),
                        "{error:?}"
                    );
                };
                for strict in [
                    defaults.clone(),
                    defaults
                        .clone()
                        .with_max_still_codestream_level(crate::JxlCodestreamLevel::Level10),
                ] {
                    let error = strict
                        .job()
                        .animation_frame_decoder(Cow::Borrowed(encoded.data()), &[])
                        .err()
                        .unwrap();
                    assert_modular_limit(&error);
                }
                let animation = defaults.with_level10_animation(NonZeroU64::new(2).unwrap());
                let error = animation
                    .clone()
                    .job()
                    .decoder(Cow::Borrowed(encoded.data()), &[])
                    .unwrap()
                    .decode()
                    .unwrap_err();
                assert_modular_limit(&error);
                let error = crate::probe_still_with_level(
                    encoded.data(),
                    crate::JxlCodestreamLevel::Level10,
                )
                .unwrap_err();
                assert!(matches!(
                    error.error(),
                    JxlError::Decode(jxl::api::Error::LimitExceeded {
                        resource: "modular buffer bits",
                        actual: 32,
                        limit: 16,
                    })
                ));
                animation
            };
            let mut ffd = dec_config
                .job()
                .with_limits(dec_limits)
                .animation_frame_decoder(
                    Cow::Borrowed(encoded.data()),
                    core::slice::from_ref(&descriptor),
                )
                .unwrap();
            for i in 0u8..2 {
                let frame = ffd
                    .render_next_frame(None)
                    .unwrap()
                    .unwrap_or_else(|| panic!("frame {i} should render ({descriptor:?})"));
                assert_eq!(frame.duration(), FrameDuration::from_millis(50));
                let pixels = frame.pixels();
                assert_eq!((pixels.width(), pixels.height()), (width, height));
                assert_eq!(
                    pixels.to_contiguous_bytes().unwrap().as_ref(),
                    make_frame(i.wrapping_mul(41))
                );
            }
            assert!(ffd.render_next_frame(None).unwrap().is_none());
            assert_eq!(
                ffd.info().embedded_metadata.exif.as_deref(),
                Some(exif_data),
                "EXIF should roundtrip through the animation container wrap"
            );
            assert_eq!(
                ffd.info().embedded_metadata.xmp.as_deref(),
                Some(xmp_data),
                "XMP should roundtrip through the animation container wrap"
            );
        }
    }

    /// Wave-4 (codec memory plan): the encode memory cap is enforced by
    /// jxl-encoder's calibrated pre-flight, not the old `w*h*bpp`
    /// input-buffer check. A 256×256 RGB8 input buffer is 196,608 bytes —
    /// under a 300,000-byte cap, so the OLD check ADMITTED it — but the
    /// core's honest single-threaded peak estimate (tens of bytes per pixel
    /// plus fixed overhead) exceeds the cap, so the encode must now be
    /// rejected as a zencodec memory-limit error with the core's override
    /// hint preserved. Proves the delegation.
    #[cfg(feature = "encode")]
    #[test]
    fn encode_memory_cap_delegates_to_core_estimate() {
        use zencodec::ResourceLimits;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zencodec::errors::{CategorizedError, ErrorCategory, LimitKind, ResourceError};

        let width = 256u32;
        let height = 256u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| rgb::Rgb {
                r: (i % 256) as u8,
                g: ((i / 3) % 256) as u8,
                b: ((i / 7) % 256) as u8,
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        // 300 KB: above the input-buffer bytes (the old check's whole model),
        // far below the honest peak working-set estimate.
        let limits = ResourceLimits::none().with_max_memory(300_000);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().with_limits(limits).encoder().unwrap();
        let err = encoder
            .encode(buf.as_view())
            .expect_err("tight memory cap must reject via the core's honest pre-flight");

        assert_eq!(
            err.category(),
            ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory)),
            "core LimitExceeded must surface as the zencodec memory-limit kind, got {err:?}"
        );
        let msg = alloc::format!("{err:?}");
        assert!(
            msg.contains("Limits::with_max_memory_bytes"),
            "the core's raise-the-cap override hint must be preserved, got {msg}"
        );
    }

    /// `to_jxl_encode_limits` mapping (wave-4): a `Fallible` allocation
    /// preference ALONE must produce a `jxl_encoder::Limits` with
    /// `fallible_alloc = true` (previously nothing was forwarded unless
    /// `max_memory_bytes` was also set); an explicit budget forwards
    /// `max_memory_bytes`; default `ResourceLimits` map to `None` so the
    /// core keeps its path-aware default caps.
    #[cfg(feature = "encode")]
    #[test]
    fn encode_limits_mapping_forwards_budget_and_alloc_preference() {
        use super::encoding::to_jxl_encode_limits;
        use zencodec::resources::{AllocPreference, ResourceLimits};

        assert!(to_jxl_encode_limits(&None).is_none());
        assert!(
            to_jxl_encode_limits(&Some(ResourceLimits::none())).is_none(),
            "no budget + CodecDefault → no Limits object (core defaults apply)"
        );

        let fallible_only = to_jxl_encode_limits(&Some(
            ResourceLimits::none().with_prefer_fallible_allocations(AllocPreference::Fallible),
        ))
        .expect("Fallible preference alone must reach the encoder");
        assert!(fallible_only.fallible_alloc());
        assert_eq!(fallible_only.max_memory_bytes(), None);

        let budget_only =
            to_jxl_encode_limits(&Some(ResourceLimits::none().with_max_memory(123_456)))
                .expect("budget must reach the encoder");
        assert!(!budget_only.fallible_alloc());
        assert_eq!(budget_only.max_memory_bytes(), Some(123_456));

        let both = to_jxl_encode_limits(&Some(
            ResourceLimits::none()
                .with_max_memory(7_000_000)
                .with_prefer_fallible_allocations(AllocPreference::Fallible),
        ))
        .unwrap();
        assert!(both.fallible_alloc());
        assert_eq!(both.max_memory_bytes(), Some(7_000_000));

        // Infallible is non-default → an explicit Limits object is built,
        // selecting the core's infallible path (behaviourally the same as
        // the core default — just explicit).
        let infallible = to_jxl_encode_limits(&Some(
            ResourceLimits::none().with_prefer_fallible_allocations(AllocPreference::Infallible),
        ))
        .unwrap();
        assert!(!infallible.fallible_alloc());
        assert_eq!(infallible.max_memory_bytes(), None);
    }

    /// A moderate explicit budget admits a normal encode: the core's
    /// pre-flight accepts (walking threads down internally if needed — the
    /// thread choice is the core's tested behaviour, not asserted here) and
    /// the encode completes. Guards the delegation against over-rejection.
    #[cfg(feature = "encode")]
    #[test]
    fn encode_moderate_memory_budget_succeeds() {
        use zencodec::ResourceLimits;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 128u32;
        let height = 128u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| rgb::Rgb {
                r: (i % 256) as u8,
                g: ((i / 5) % 256) as u8,
                b: ((i / 11) % 256) as u8,
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        // 1 GiB comfortably covers the honest 128×128 estimate.
        let limits = ResourceLimits::none().with_max_memory(1024 * 1024 * 1024);
        let config = JxlEncoderConfig::new()
            .with_fidelity(zencodec::encode::Fidelity::Lossless)
            .with_generic_effort(1);
        let encoder = config.job().with_limits(limits).encoder().unwrap();
        let output = encoder
            .encode(buf.as_view())
            .expect("moderate budget must admit a normal encode");
        assert!(!output.data().is_empty());
        assert_eq!(output.format(), ImageFormat::Jxl);
    }

    /// Wave-4: the ANIMATION encode path forwards the memory budget too.
    /// Two 256×256 RGB frames accumulate 393,216 input bytes — under a
    /// 500,000-byte cap, so the adapter's own input-accumulation gate in
    /// `push_frame` admits them — but the core's honest per-frame estimate
    /// exceeds the cap, so `finish()` must reject (previously the animation
    /// path forwarded NO limits at all and encoded happily under any cap).
    #[cfg(feature = "encode")]
    #[test]
    fn animation_encode_memory_cap_delegates_to_core() {
        use zencodec::ResourceLimits;
        use zencodec::encode::{AnimationFrameEncoder, EncodeJob, EncoderConfig};
        use zencodec::errors::{CategorizedError, ErrorCategory, LimitKind, ResourceError};
        use zenpixels::PixelView;

        let width = 256u32;
        let height = 256u32;
        let stride = (width as usize) * 3;
        let frame_bytes = stride * height as usize;
        let make_frame = |seed: u8| -> Vec<u8> {
            (0..frame_bytes)
                .map(|i| seed.wrapping_add(i as u8))
                .collect()
        };

        let limits = ResourceLimits::none().with_max_memory(500_000);
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let mut enc = config
            .job()
            .with_limits(limits)
            .animation_frame_encoder()
            .unwrap();
        for seed in 0u8..2 {
            let frame = make_frame(seed * 31);
            let slice = PixelView::new(
                &frame,
                width,
                height,
                stride,
                &zenpixels::formats::RGB8_SRGB,
            )
            .unwrap();
            enc.push_frame(
                slice,
                zencodec::animation::FrameDuration::from_millis(100),
                None,
            )
            .expect("accumulated input bytes are under the cap — push_frame must admit");
        }
        let err = AnimationFrameEncoder::finish(enc, None)
            .expect_err("animation finish under a tight cap must reject via the core pre-flight");

        assert_eq!(
            err.category(),
            ErrorCategory::Resource(ResourceError::Limits(LimitKind::Memory)),
            "animation core LimitExceeded must surface as the memory-limit kind, got {err:?}"
        );
        let msg = alloc::format!("{err:?}");
        assert!(
            msg.contains("Limits::with_max_memory_bytes"),
            "the core's override hint must be preserved on the animation path, got {msg}"
        );
    }

    /// Encode with gain map via zencodec trait → decode → verify gain map roundtrips.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn gain_map_roundtrip_via_trait() {
        use crate::GainMapBundle;
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        // Build a small base image.
        let width = 8u32;
        let height = 8u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgb { r: v, g: v, b: v }
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        // Build a fake gain map bundle.
        // The gain map codestream doesn't need to be valid JXL for this test —
        // the decoder just stores the raw bytes without parsing them.
        let fake_metadata = vec![0x01, 0x02, 0x03, 0x04];
        let fake_gain_map_codestream = vec![0xFF, 0x0A, 0xDE, 0xAD, 0xBE, 0xEF];
        let bundle = GainMapBundle {
            metadata: fake_metadata.clone(),
            color_encoding: None,
            alt_icc_compressed: None,
            gain_map_codestream: fake_gain_map_codestream.clone(),
        };
        let jhgm_payload = bundle.serialize();

        // Encode with gain map attached.
        let config = JxlEncoderConfig::new()
            .with_fidelity(zencodec::encode::Fidelity::Lossless)
            .with_gain_map(jhgm_payload);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        // The output should be in container format (not bare codestream).
        assert!(
            jxl_encoder::is_container(output.data()),
            "output with gain map should be in container format"
        );

        // Decode with jxl-rs and verify gain map roundtripped.
        let decode_result = crate::decode::decode(output.data(), None, &[]).unwrap();
        let decoded_gm = decode_result
            .gain_map
            .expect("decoded output should contain a gain map");
        assert_eq!(
            decoded_gm.metadata, fake_metadata,
            "gain map metadata should roundtrip"
        );
        assert_eq!(
            decoded_gm.gain_map_codestream, fake_gain_map_codestream,
            "gain map codestream should roundtrip"
        );
        assert!(
            decoded_gm.color_encoding.is_none(),
            "color_encoding should be None"
        );
        assert!(
            decoded_gm.alt_icc_compressed.is_none(),
            "alt_icc should be None"
        );
    }

    /// Encode with gain map via native encode API → decode → verify gain map roundtrips.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn gain_map_roundtrip_native() {
        use crate::GainMapBundle;
        use imgref::Img;

        // Build a small base image.
        let width = 8u32;
        let height = 8u32;
        let pixels: Vec<rgb::Rgb<u8>> = (0..width * height)
            .map(|i| {
                let v = (i % 256) as u8;
                rgb::Rgb { r: v, g: v, b: v }
            })
            .collect();
        let img = Img::new(pixels, width as usize, height as usize);

        // Encode losslessly (produces bare codestream).
        let config = jxl_encoder::LosslessConfig::default();
        let encoded =
            jxl_encoder::convenience::encode_rgb8_lossless(img.as_ref(), &config).unwrap();

        // Build a gain map bundle and append it.
        let bundle = GainMapBundle {
            metadata: vec![0xAA, 0xBB],
            // Structured linear RGB from the libjxl v0.13.0 gain-map golden.
            color_encoding: Some(vec![0x50, 0xB4, 0x00]),
            alt_icc_compressed: None,
            gain_map_codestream: vec![0xFF, 0x0A, 0x01, 0x02],
        };
        let with_gm = jxl_encoder::append_gain_map_box(&encoded, &bundle.serialize()).unwrap();

        // Should now be container format.
        assert!(jxl_encoder::is_container(&with_gm));

        // Decode and verify gain map.
        let decode_result = crate::decode::decode(&with_gm, None, &[]).unwrap();
        let decoded_gm = decode_result
            .gain_map
            .expect("decoded output should contain a gain map");
        assert_eq!(decoded_gm.metadata, vec![0xAA, 0xBB]);
        assert_eq!(decoded_gm.color_encoding, Some(vec![0x50, 0xB4, 0x00]));
        assert!(decoded_gm.alt_icc_compressed.is_none());
        assert_eq!(decoded_gm.gain_map_codestream, vec![0xFF, 0x0A, 0x01, 0x02]);

        let malformed = GainMapBundle {
            color_encoding: Some(vec![0xCC, 0xDD]),
            ..bundle
        };
        let with_gm = jxl_encoder::append_gain_map_box(&encoded, &malformed.serialize()).unwrap();
        let error = crate::decode::decode(&with_gm, None, &[]).unwrap_err();
        assert!(matches!(
            error.error(),
            JxlError::Decode(jxl::api::Error::InvalidEnum(46, field)) if field == "ColorSpace"
        ));
    }

    /// Encoding without gain map should not produce container format.
    #[cfg(feature = "encode")]
    #[test]
    fn no_gain_map_stays_bare_codestream() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 4u32;
        let height = 4u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        // No gain map, no metadata → bare codestream.
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        assert!(
            !jxl_encoder::is_container(output.data()),
            "output without gain map should be a bare codestream"
        );
    }

    /// GainMapBundle serialize→parse roundtrip (independent of encode/decode).
    #[cfg(feature = "decode")]
    #[test]
    fn gain_map_bundle_serialize_parse_roundtrip() {
        use crate::GainMapBundle;

        // Alternate ICC from native 33a8f828, tests/testdata/gain-map/want_icc.jhgm.
        // Field SHA-256: 7b8b9dfd46781cad1d4200bfae5908e398c8622faef0d14102c4e5be43cabd4c.
        const ALT_ICC: [u8; 228] = [
            0x07, 0x06, 0x09, 0x07, 0xc8, 0xe4, 0x86, 0x7b, 0x15, 0xf3, 0x58, 0x35, 0x2c, 0xb4,
            0x88, 0x2b, 0x42, 0x89, 0x65, 0x5e, 0x2b, 0x52, 0x14, 0x7e, 0xf5, 0xb1, 0xac, 0x81,
            0xe1, 0x5d, 0x61, 0xf1, 0xf7, 0x02, 0x7f, 0xae, 0xd5, 0xe7, 0xfa, 0x73, 0x7d, 0x3d,
            0xd7, 0xe8, 0xdb, 0x59, 0x38, 0x1a, 0x8d, 0x3e, 0x9d, 0x8f, 0x10, 0x35, 0x78, 0xd8,
            0x05, 0x02, 0x00, 0x00, 0xef, 0x8e, 0x0d, 0x1d, 0x00, 0x12, 0x00, 0x00, 0x00, 0x70,
            0x00, 0x00, 0x02, 0x56, 0xdb, 0x75, 0xf2, 0x79, 0x98, 0x59, 0xad, 0xe5, 0xa7, 0x68,
            0xac, 0xf5, 0xaa, 0x1a, 0xc8, 0x5e, 0x20, 0x00, 0x00, 0x00, 0x64, 0x4c, 0x9a, 0x31,
            0x30, 0xa4, 0x4c, 0x05, 0x00, 0x00, 0x70, 0x0c, 0xe3, 0x66, 0xb2, 0xc6, 0xe7, 0x48,
            0x39, 0x22, 0xe4, 0x0b, 0xb1, 0x76, 0x6b, 0xbe, 0x4c, 0x91, 0x72, 0xe4, 0x8b, 0x94,
            0x32, 0x6c, 0xbe, 0x4c, 0x91, 0x72, 0x00, 0x29, 0x53, 0x01, 0x1c, 0xc3, 0xb8, 0x99,
            0x3c, 0x7d, 0xce, 0x90, 0x61, 0x21, 0xd4, 0x5e, 0xab, 0x03, 0x9d, 0x6e, 0x73, 0x86,
            0x01, 0x78, 0xb5, 0xdb, 0x7f, 0xff, 0x9d, 0x6f, 0xe2, 0x5d, 0x09, 0xed, 0x17, 0xd2,
            0x7f, 0xff, 0xdd, 0x57, 0xd4, 0x7f, 0xff, 0xed, 0x57, 0xc4, 0xdd, 0x2d, 0x05, 0x36,
            0x90, 0x31, 0x69, 0xc6, 0xc0, 0x70, 0xa6, 0x0e, 0x79, 0xfb, 0x61, 0x71, 0xeb, 0xdc,
            0x85, 0x10, 0xb1, 0x16, 0x7a, 0xeb, 0x81, 0x8f, 0xdd, 0xb2, 0xa4, 0x22, 0xe6, 0x2d,
            0x50, 0x5b, 0xad, 0x6e, 0x5c, 0x31, 0x63, 0x52, 0x79, 0x4f, 0x4c, 0x93, 0xf1, 0xa7,
            0x50, 0x46, 0xd9, 0x00,
        ];

        let bundle = GainMapBundle {
            metadata: vec![0x10, 0x20, 0x30],
            color_encoding: Some(vec![0x02]),
            alt_icc_compressed: Some(ALT_ICC.to_vec()),
            gain_map_codestream: vec![0xFF, 0x0A, 0x00, 0x01],
        };

        let serialized = bundle.serialize();
        let parsed = GainMapBundle::parse(&serialized).unwrap();
        assert_eq!(bundle, parsed);

        let mut malformed = GainMapBundle {
            color_encoding: Some(vec![0xAA, 0xBB]),
            alt_icc_compressed: Some(vec![0xCC; 64]),
            ..bundle
        };
        let error = GainMapBundle::parse(&malformed.serialize()).unwrap_err();
        assert!(matches!(
            error.error(),
            jxl::api::Error::InvalidEnum(12, field) if field == "ColorSpace"
        ));

        malformed.color_encoding = Some(vec![0x02]);
        let error = GainMapBundle::parse(&malformed.serialize()).unwrap_err();
        assert!(
            matches!(error.error(), jxl::api::Error::Lz77Disallowed),
            "{error:?}"
        );
    }

    // ── EXIF / XMP metadata roundtrip tests ────────────────────────────

    /// Encode with EXIF → decode → verify EXIF bytes roundtrip through JxlInfo.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn exif_roundtrip() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 8u32;
        let height = 8u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 64];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        // Minimal EXIF blob (starts with byte order marker, just enough to be recognizable)
        let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x00";
        let meta = zencodec::Metadata::none().with_exif(exif_data);

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .encoder()
            .unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        // Output must be container format (EXIF is stored in a container box).
        assert!(
            jxl_encoder::is_container(output.data()),
            "output with EXIF should be in container format"
        );

        // Decode and verify EXIF roundtripped.
        let result = crate::decode::decode(output.data(), None, &[]).unwrap();
        let decoded_exif = result
            .info
            .exif
            .expect("decoded output should contain EXIF");
        assert_eq!(
            decoded_exif, exif_data,
            "EXIF data should roundtrip exactly"
        );
    }

    /// Encode with XMP → decode → verify XMP bytes roundtrip through JxlInfo.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn xmp_roundtrip() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 8u32;
        let height = 8u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 64];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let xmp_data: &[u8] = b"<?xml version=\"1.0\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>";
        let meta = zencodec::Metadata::none().with_xmp(xmp_data);

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .encoder()
            .unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        assert!(
            jxl_encoder::is_container(output.data()),
            "output with XMP should be in container format"
        );

        let result = crate::decode::decode(output.data(), None, &[]).unwrap();
        let decoded_xmp = result.info.xmp.expect("decoded output should contain XMP");
        assert_eq!(
            decoded_xmp.as_slice(),
            xmp_data,
            "XMP data should roundtrip exactly"
        );
    }

    /// Encode with both EXIF and XMP → decode → verify both roundtrip.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn exif_and_xmp_roundtrip() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 4u32;
        let height = 4u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x01";
        let xmp_data: &[u8] = b"<xmp>test</xmp>";
        let meta = zencodec::Metadata::none()
            .with_exif(exif_data)
            .with_xmp(xmp_data);

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .encoder()
            .unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        let result = crate::decode::decode(output.data(), None, &[]).unwrap();
        assert_eq!(
            result.info.exif.as_deref(),
            Some(exif_data),
            "EXIF should roundtrip"
        );
        assert_eq!(
            result.info.xmp.as_deref(),
            Some(xmp_data),
            "XMP should roundtrip"
        );
    }

    /// Bare codestream (no container) should return None for EXIF/XMP.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn bare_codestream_no_metadata() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 4u32;
        let height = 4u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        // No metadata → bare codestream.
        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        // Confirm it's a bare codestream.
        assert!(!jxl_encoder::is_container(output.data()));

        let result = crate::decode::decode(output.data(), None, &[]).unwrap();
        assert!(
            result.info.exif.is_none(),
            "bare codestream should have no EXIF"
        );
        assert!(
            result.info.xmp.is_none(),
            "bare codestream should have no XMP"
        );
    }

    /// ICC profile roundtrip (encode with structured sRGB → decode → verify ICC present).
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn icc_from_structured_color() {
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 4u32;
        let height = 4u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 16];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        let result = crate::decode::decode(output.data(), None, &[]).unwrap();
        // JXL with structured sRGB color should synthesize an ICC profile.
        assert!(
            result.info.icc_profile.is_some(),
            "sRGB image should have a synthesized ICC profile"
        );
    }

    /// EXIF/XMP wired through zencodec ImageInfo in the trait-based decode path.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn exif_xmp_in_image_info() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};

        let width = 8u32;
        let height = 8u32;
        let pixels: Vec<rgb::Rgb<u8>> = vec![rgb::Rgb { r: 0, g: 0, b: 0 }; 64];
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();

        let exif_data: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\x00\x00";
        let xmp_data: &[u8] = b"<xmp>hi</xmp>";
        let meta = zencodec::Metadata::none()
            .with_exif(exif_data)
            .with_xmp(xmp_data);

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config
            .job()
            .with_unfiltered_metadata(zenmeta::metadata::filter(
                &meta,
                &zencodec::MetadataPolicy::PreserveExact,
            ))
            .encoder()
            .unwrap();
        let output = encoder.encode(buf.as_view()).unwrap();

        // Decode via zencodec trait path.
        let dec_config = JxlDecoderConfig::new();
        let decoder = dec_config
            .job()
            .decoder(Cow::Borrowed(output.data()), &[])
            .unwrap();
        let decoded = decoder.decode().unwrap();
        let info = decoded.info();
        assert_eq!(
            info.embedded_metadata.exif.as_deref(),
            Some(exif_data),
            "EXIF should be accessible via ImageInfo"
        );
        assert_eq!(
            info.embedded_metadata.xmp.as_deref(),
            Some(xmp_data),
            "XMP should be accessible via ImageInfo"
        );
    }

    /// The `AllocPreference` override must not change decoded bytes: `Fallible`,
    /// `Infallible`, and the default (`CodecDefault`) decode of the same JXL
    /// produce byte-identical output. Only the allocation *strategy* differs.
    #[cfg(all(feature = "encode", feature = "decode"))]
    #[test]
    fn fallible_alloc_decode_matches_default() {
        use zencodec::decode::{Decode, DecodeJob, DecoderConfig};
        use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
        use zencodec::resources::{AllocPreference, ResourceLimits};

        // Lossless RGBA8 so the decoded bytes are deterministic.
        let width = 48u32;
        let height = 40u32;
        let pixels: Vec<rgb::Rgba<u8>> = (0..width * height)
            .map(|i| rgb::Rgba {
                r: (i % 256) as u8,
                g: ((i / 3) % 256) as u8,
                b: ((i / 7) % 256) as u8,
                a: 255,
            })
            .collect();
        let buf = zenpixels::PixelBuf::from_typed::<rgb::Rgba<u8>>(
            pixels,
            width,
            height,
            zenpixels::PixelFormat::RGBA8_SRGB,
        )
        .unwrap();

        let config = JxlEncoderConfig::new().with_fidelity(zencodec::encode::Fidelity::Lossless);
        let encoder = config.job().encoder().unwrap();
        let encoded = encoder.encode(buf.as_view()).unwrap();

        let decode_with = |pref: Option<AllocPreference>| -> Vec<u8> {
            let dec_config = JxlDecoderConfig::new();
            let mut job = dec_config.job();
            if let Some(p) = pref {
                job = job.with_limits(ResourceLimits::none().with_prefer_fallible_allocations(p));
            }
            let decoder = job.decoder(Cow::Borrowed(encoded.data()), &[]).unwrap();
            let decoded = decoder.decode().unwrap();
            decoded.pixels().to_contiguous_bytes().unwrap().into_owned()
        };

        let default_bytes = decode_with(None);
        let codec_default_bytes = decode_with(Some(AllocPreference::CodecDefault));
        let fallible_bytes = decode_with(Some(AllocPreference::Fallible));
        let infallible_bytes = decode_with(Some(AllocPreference::Infallible));

        assert!(!default_bytes.is_empty());
        assert_eq!(
            default_bytes, codec_default_bytes,
            "CodecDefault must match no-limits default"
        );
        assert_eq!(
            default_bytes, fallible_bytes,
            "Fallible must match default bytes"
        );
        assert_eq!(
            default_bytes, infallible_bytes,
            "Infallible must match default bytes"
        );
    }

    /// `estimate_decode_resources` reports a non-trivial peak (output buffer +
    /// working set + overhead), a serial threading model, and a peak that
    /// grows with image area.
    #[cfg(feature = "decode")]
    #[test]
    fn estimate_decode_resources_is_sane() {
        use zencodec::decode::DecoderConfig;
        use zencodec::estimate::{ComputeEnvironment, ImageCharacteristics};

        let cfg = JxlDecoderConfig::new();
        let compute = ComputeEnvironment::conservative();
        let small = ImageCharacteristics::new(256, 256, zenpixels::PixelFormat::RGBA8_SRGB);
        let large = ImageCharacteristics::new(2048, 2048, zenpixels::PixelFormat::RGBA8_SRGB);

        let es = cfg.estimate_decode_resources(&small, &compute);
        let el = cfg.estimate_decode_resources(&large, &compute);

        // Peak must exceed the bare output buffer (W*H*4) — there is a working
        // set + fixed overhead on top.
        let small_output = 256u64 * 256 * 4;
        assert!(
            es.peak_memory_bytes_est().unwrap() > small_output,
            "peak must exceed the bare output buffer"
        );
        // Larger image → larger peak and at-least-as-large wall time.
        assert!(
            el.peak_memory_bytes_est().unwrap() > es.peak_memory_bytes_est().unwrap(),
            "peak must grow with area"
        );
        assert!(el.wall_ms().unwrap() >= es.wall_ms().unwrap());
    }

    #[cfg(feature = "reconstruct-hdr")]
    #[test]
    fn exp2_f32_matches_exact_and_fractional_stops() {
        for (stops, expected) in [
            (0.0f32, 1.0f32),
            (1.0, 2.0),
            (2.0, 4.0),
            (3.0, 8.0),
            (-1.0, 0.5),
            (-2.0, 0.25),
        ] {
            assert_eq!(decoding::exp2_f32(stops), expected, "integer stop {stops}");
        }
        for stops in [-3.25f32, -0.5, 0.25, 0.5, 1.5, 2.32, 4.75] {
            let got = decoding::exp2_f32(stops);
            let want = 2.0f32.powf(stops);
            let rel = (got - want).abs() / want.max(1e-30);
            assert!(
                rel < 1e-6,
                "stops={stops}: got={got}, want={want}, rel={rel}"
            );
        }
        assert_eq!(decoding::exp2_f32(f32::INFINITY), f32::INFINITY);
        assert_eq!(decoding::exp2_f32(f32::NEG_INFINITY), 0.0);
    }
}
